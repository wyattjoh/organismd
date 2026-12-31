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
// in milliseconds, `at`, to order it against the fake Tailscale API. As the
// real daemon does, it refuses to change what a node port serves in one write.
// Its log and state keep `closed`, whether every TCP port of the node answers
// with an empty HTTP handler, in place of those 65,535 entries.
// Approval works as the real node's does: only an `AdvertiseServices` PATCH
// checks the policy, read then from `--statedir`'s `fake-policy.json`
// (`{"approve": [...]}`; without it every service is approved), and the
// approved services are listed in `Self.CapMap["service-host"]`. While
// `--statedir` holds `fake-prefs-outage`, every prefs PATCH fails with 500,
// and while it holds `fake-serve-config-delay-ms`, every serve-config write
// waits that many milliseconds before it applies and answers. While it holds
// `fake-serve-config-outage`, every serve-config write fails with 500.
// It also stands in for Serve: a plain HTTP listener on a loopback port,
// written to `--statedir`'s `fake-proxy.json` (`{"port": ...}`), proxies a
// request to the `Proxy` target of the service whose `<host>:443` matches
// its Host, read from the current serve config, so a target swaps before the
// write's answer. It names the target it used in `Fake-Serve-Proxy` and
// answers 502 when no service matches or the target fails.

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
  closed?: boolean;
  shieldsUp?: boolean;
  advertise: string[];
};

type Ports = Record<string, Record<string, unknown>>;

const CLOSED: Ports = Object.fromEntries(
  Array.from({ length: 65535 }, (_, index) => [String(index + 1), { HTTP: true }]),
);
const CLOSED_JSON = JSON.stringify(CLOSED);

/**
 * Splits the closed node ports off a serve config, as `closed`.
 */
const compact = (
  full: Record<string, unknown>,
): { config: Record<string, unknown>; closed: boolean } => {
  const { TCP, ...config } = full;
  const ports = (TCP ?? {}) as Ports;
  // Integer keys always stringify in ascending order.
  return JSON.stringify(ports) === CLOSED_JSON
    ? { config, closed: true }
    : { config: full, closed: false };
};

/**
 * The node ports the current serve config serves.
 */
const nodePorts = (): Ports =>
  serving.closed === true ? CLOSED : ((serving.config.TCP ?? {}) as Ports);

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
  `"${new Bun.CryptoHasher("sha256").update(JSON.stringify([serving.config, serving.closed ?? false])).digest("hex")}"`;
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
        UpdatePrefs: {
          WantRunning: boolean;
          Hostname: string;
          AdvertiseTags: string[];
          ShieldsUp?: boolean;
        };
      };
      log({ event: "start", authKey: body.AuthKey, prefs: body.UpdatePrefs });
      const authKey = body.AuthKey ?? "";
      if (authKey.startsWith("tskey-client-")) {
        return new Response("unable to validate API key", { status: 500 });
      }
      serving.shieldsUp = body.UpdatePrefs.ShieldsUp ?? false;
      saveServing();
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
      const full = serving.closed === true ? { ...serving.config, TCP: CLOSED } : serving.config;
      return Response.json(full, { headers: { Etag: etag() } });
    }
    if (request.method === "POST" && path === "/localapi/v0/serve-config") {
      if (request.headers.get("if-match") !== etag()) {
        return new Response("etag mismatch", { status: 412 });
      }
      const delay = join(flag("statedir"), "fake-serve-config-delay-ms");
      if (existsSync(join(flag("statedir"), "fake-serve-config-outage"))) {
        return new Response("fake serve-config outage", { status: 500 });
      }
      const { config, closed } = compact((await request.json()) as Record<string, unknown>);
      const incoming = closed ? CLOSED : ((config.TCP ?? {}) as Ports);
      const changed = Object.entries(nodePorts()).find(
        ([port, handler]) =>
          incoming[port] !== undefined &&
          JSON.stringify(Object.keys(incoming[port])) !== JSON.stringify(Object.keys(handler)),
      );
      if (changed !== undefined) {
        return new Response(`port ${changed[0]} is already serving something else`, { status: 500 });
      }
      if (existsSync(delay)) {
        const ms = Number(readFileSync(delay, "utf8"));
        log({ event: "serve-config-pending", config, at: now() });
        await Bun.sleep(ms);
      }
      serving.config = config;
      serving.closed = closed;
      saveServing();
      log({ event: "serve-config", config, closed, at: now() });
      return new Response(null, { status: 200 });
    }
    if (request.method === "GET" && path === "/localapi/v0/prefs") {
      return Response.json({
        WantRunning: node !== undefined,
        AdvertiseServices: serving.advertise,
        ShieldsUp: serving.shieldsUp ?? false,
      });
    }
    if (request.method === "PATCH" && path === "/localapi/v0/prefs") {
      if (existsSync(join(flag("statedir"), "fake-prefs-outage"))) {
        return new Response("fake prefs outage", { status: 500 });
      }
      const body = (await request.json()) as {
        AdvertiseServices: string[] | null;
        AdvertiseServicesSet?: boolean;
        ShieldsUp?: boolean;
        ShieldsUpSet?: boolean;
      };
      if (body.ShieldsUpSet) {
        serving.shieldsUp = body.ShieldsUp ?? false;
        saveServing();
        log({ event: "shields", up: serving.shieldsUp, closed: serving.closed ?? false });
      }
      if (body.AdvertiseServicesSet) {
        serving.advertise = body.AdvertiseServices ?? [];
        saveServing();
        approve();
        log({ event: "advertise", services: serving.advertise, at: now() });
      }
      return Response.json({ AdvertiseServices: serving.advertise });
    }
    return new Response("not found", { status: 404 });
  },
});

/**
 * The `Proxy` target of the service the serve config serves on `host`'s
 * port 443.
 */
const target = (host: string): string | undefined => {
  const services = (serving.config.Services ?? {}) as Record<
    string,
    { Web?: Record<string, { Handlers?: Record<string, { Proxy?: string }> }> }
  >;
  return Object.values(services)
    .map((service) => service.Web?.[`${host}:443`]?.Handlers?.["/"]?.Proxy)
    .find((proxy) => proxy !== undefined);
};

const proxy = Bun.serve({
  hostname: "127.0.0.1",
  port: 0,
  async fetch(request) {
    const proxied = target(request.headers.get("host") ?? "");
    if (proxied === undefined) {
      return new Response("no service serves this host", { status: 502 });
    }
    const url = new URL(request.url);
    try {
      const answer = await fetch(`${proxied}${url.pathname}${url.search}`, {
        method: request.method,
        headers: request.headers,
        body: request.body,
        redirect: "manual",
        keepalive: false,
      });
      // fetch has already decoded the body.
      const headers = new Headers(answer.headers);
      headers.delete("content-encoding");
      headers.delete("content-length");
      headers.set("Fake-Serve-Proxy", proxied);
      return new Response(answer.body, { status: answer.status, headers });
    } catch (error) {
      return new Response(`proxy to ${proxied} failed: ${error}`, {
        status: 502,
        headers: { "Fake-Serve-Proxy": proxied },
      });
    }
  },
});
writeFileSync(join(flag("statedir"), "fake-proxy.json"), JSON.stringify({ port: proxy.port }));
