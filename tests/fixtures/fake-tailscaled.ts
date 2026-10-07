// A stand-in for tailscaled that serves the parts of its LocalAPI organismd
// drives, for tests/tailscale.rs. It never reaches a tailnet.
//
// `--version` prints FAKE_TAILSCALED_VERSION. Otherwise it serves on
// `--socket`, persists its node in `--statedir`, and appends every spawn and
// LocalAPI call as one JSON line to FAKE_TAILSCALED_LOG. A node without
// state is NeedsLogin until `start` gives it a `tskey-auth-` key and
// `login-interactive` logs in with it, as the real daemon does; a raw
// `tskey-client-` secret is refused the way the real daemon refuses it.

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

log({ event: "spawn", args, home: process.env.HOME, env: Object.keys(process.env) });

const status = (): Record<string, unknown> => ({
  BackendState: node === undefined ? "NeedsLogin" : "Running",
  MagicDNSSuffix: node === undefined ? "" : SUFFIX,
  Self:
    node === undefined
      ? { DNSName: "", HostName: "" }
      : { DNSName: `${node.hostname}.${SUFFIX}.`, HostName: node.hostname, Tags: node.tags },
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
    return new Response("not found", { status: 404 });
  },
});
