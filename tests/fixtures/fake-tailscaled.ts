// A stand-in for tailscaled that serves the parts of its LocalAPI organismd
// drives, for tests/tailscale.rs. It never reaches a tailnet.
//
// `--version` prints FAKE_TAILSCALED_VERSION. Otherwise it serves on
// `--socket`, persists its node in `--statedir`, and appends every spawn and
// LocalAPI call as one JSON line to FAKE_TAILSCALED_LOG. A node without
// state is NeedsLogin until `start` gives it a `tskey-auth-` key and
// `login-interactive` logs in with it, as the real daemon does; a raw
// `tskey-client-` secret is refused the way the real daemon refuses it.
// The serve config (guarded by its `Etag`) and the advertised services
// persist in `--statedir` too; each write is logged with a wall-clock time
// in milliseconds, `at`, to order it against the fake Tailscale API.
// Approval works as the real node's does: only an `AdvertiseServices` PATCH
// checks the policy, read then from `--statedir`'s `fake-policy.json`
// (`{"approve": [...]}`; without it every service is approved), and the
// approved services are listed in `Self.CapMap["service-host"]`. While
// `--statedir` holds `fake-prefs-outage`, every prefs PATCH fails with 500.

import { appendFileSync, existsSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { join } from "node:path";

/**
 * The node identity the fake persists in its state directory.
 */
type Node = {
  hostname: string;
  tags: string[];
  authKey: string;
};

const SUFFIX = "fake-tailnet.ts.net";
const args = process.argv.slice(2);

if (args.includes("--version")) {
  console.log(`${process.env.FAKE_TAILSCALED_VERSION ?? "1.102.4"}\n  tailscale commit: fake`);
  process.exit(0);
}

const flag = (name: string): string => {
  const prefix = `--${name}=`;
  const value = args.find((arg) => arg.startsWith(prefix))?.slice(prefix.length);
  if (value === undefined) {
    throw new Error(`fake tailscaled needs ${prefix}`);
  }
  return value;
};

const socket = flag("socket");
const stateFile = join(flag("statedir"), "fake-node.json");
const logFile = process.env.FAKE_TAILSCALED_LOG ?? "";

const log = (event: Record<string, unknown>): void => {
  if (logFile !== "") {
    appendFileSync(logFile, `${JSON.stringify({ ...event, pid: process.pid })}\n`);
  }
};

let node: Node | undefined = existsSync(stateFile)
  ? (JSON.parse(readFileSync(stateFile, "utf8")) as Node)
  : undefined;
let pending: { authKey: string; hostname: string; tags: string[] } | undefined;

/**
 * What the fake persists of the node's serving: its serve config and the
 * services it advertises.
 */
type Serving = {
  config: Record<string, unknown>;
  advertise: string[];
};

const servingFile = join(flag("statedir"), "fake-serving.json");
let serving: Serving = existsSync(servingFile)
  ? (JSON.parse(readFileSync(servingFile, "utf8")) as Serving)
  : { config: {}, advertise: [] };
const saveServing = (): void => writeFileSync(servingFile, JSON.stringify(serving));

const policyFile = join(flag("statedir"), "fake-policy.json");
let approved: string[] = [];
/**
 * Approves each advertised service the policy approves, as the real node
 * re-checks only when its advertised services are set.
 */
const approve = (): void => {
  const policy = existsSync(policyFile)
    ? (JSON.parse(readFileSync(policyFile, "utf8")) as { approve: string[] })
    : undefined;
  approved = serving.advertise.filter(
    (service) => policy === undefined || policy.approve.includes(service),
  );
};
approve();
const etag = (): string =>
  `"${new Bun.CryptoHasher("sha256").update(JSON.stringify(serving.config)).digest("hex")}"`;
const now = (): number => performance.timeOrigin + performance.now();

log({ event: "spawn", args, home: process.env.HOME, env: Object.keys(process.env) });

const status = (): Record<string, unknown> => ({
  BackendState: node === undefined ? "NeedsLogin" : "Running",
  MagicDNSSuffix: node === undefined ? "" : SUFFIX,
  Self:
    node === undefined
      ? { DNSName: "", HostName: "" }
      : {
          DNSName: `${node.hostname}.${SUFFIX}.`,
          HostName: node.hostname,
          Tags: node.tags,
          CapMap:
            approved.length === 0
              ? {}
              : {
                  "service-host": [
                    Object.fromEntries(approved.map((service) => [service, ["100.100.1.1"]])),
                  ],
                },
        },
});

rmSync(socket, { force: true });
Bun.serve({
  unix: socket,
  async fetch(request) {
    if (request.headers.get("host") !== "local-tailscaled.sock") {
      return new Response("invalid localapi request", { status: 403 });
    }
    const path = new URL(request.url).pathname;
    if (request.method === "GET" && path === "/localapi/v0/status") {
      return Response.json(status());
    }
    if (request.method === "POST" && path === "/localapi/v0/start") {
      const body = (await request.json()) as {
        AuthKey: string | undefined;
        UpdatePrefs: { WantRunning: boolean; Hostname: string; AdvertiseTags: string[] };
      };
      log({ event: "start", authKey: body.AuthKey, prefs: body.UpdatePrefs });
      const authKey = body.AuthKey ?? "";
      if (authKey.startsWith("tskey-client-")) {
        return new Response("unable to validate API key", { status: 500 });
      }
      pending = {
        authKey,
        hostname: body.UpdatePrefs.Hostname,
        tags: body.UpdatePrefs.AdvertiseTags,
      };
      return new Response(null, { status: 204 });
    }
    if (request.method === "POST" && path === "/localapi/v0/login-interactive") {
      log({ event: "login-interactive" });
      if (pending?.authKey.startsWith("tskey-auth-")) {
        node = pending;
        writeFileSync(stateFile, JSON.stringify(node));
      }
      return new Response(null, { status: 204 });
    }
    if (request.method === "POST" && path === "/localapi/v0/logout") {
      log({ event: "logout" });
      node = undefined;
      rmSync(stateFile, { force: true });
      return new Response(null, { status: 204 });
    }
    if (request.method === "GET" && path === "/localapi/v0/serve-config") {
      return Response.json(serving.config, { headers: { Etag: etag() } });
    }
    if (request.method === "POST" && path === "/localapi/v0/serve-config") {
      if (request.headers.get("if-match") !== etag()) {
        return new Response("etag mismatch", { status: 412 });
      }
      serving.config = (await request.json()) as Record<string, unknown>;
      saveServing();
      log({ event: "serve-config", config: serving.config, at: now() });
      return new Response(null, { status: 200 });
    }
    if (request.method === "GET" && path === "/localapi/v0/prefs") {
      return Response.json({ WantRunning: node !== undefined, AdvertiseServices: serving.advertise });
    }
    if (request.method === "PATCH" && path === "/localapi/v0/prefs") {
      if (existsSync(join(flag("statedir"), "fake-prefs-outage"))) {
        return new Response("fake prefs outage", { status: 500 });
      }
      const body = (await request.json()) as {
        AdvertiseServices: string[] | null;
        AdvertiseServicesSet: boolean;
      };
      if (body.AdvertiseServicesSet) {
        serving.advertise = body.AdvertiseServices ?? [];
        saveServing();
        approve();
      }
      log({ event: "advertise", services: serving.advertise, at: now() });
      return Response.json({ AdvertiseServices: serving.advertise });
    }
    return new Response("not found", { status: 404 });
  },
});
