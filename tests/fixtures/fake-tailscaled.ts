// A stand-in for tailscaled that serves the parts of its LocalAPI organismd
// drives, for tests/tailscale.rs. It never reaches a tailnet.
//
// `--version` prints FAKE_TAILSCALED_VERSION. Otherwise it serves on
// `--socket`, persists its node in `--statedir`, and appends every spawn and
// LocalAPI call as one JSON line to FAKE_TAILSCALED_LOG. A node without
// state, or whose device the tailnet dropped, is NeedsLogin until `start` gives it a `tskey-auth-` key and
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
// It reports tags in lowercase, since Tailscale ignores their case.
// Every fake of one FakeTailscaled shares a tailnet: FAKE_TAILNET_DEVICES
// maps each device's name to its id, and a node that joins under a name
// another holds gets it with a `-1` suffix, as the real one does. Each login
// with a key is another device, also of a node that has one, whose old device
// keeps its name. `start` with other tags alone leaves a node NeedsLogin, with
// its key. Logging out removes a device that joined with an ephemeral key (one
// ending in `-ephemeral`) at once, and no other.
// What its machines see of the tailnet beside themselves is in `tailnet.json`
// next to that file: `peers` (status's `Peer`), `dns` (the addresses
// `dns-query` gives a name) and `listeners`, the loopback port a `dial` to
// `<address> <port>` reaches. Any other `dial` is answered with `Dial-Self`, and
// each is logged.
// While `--statedir` holds `fake-logout-outage`, a logout fails with 500, and
// so does each later one of that process, as the real daemon's do.
// While it holds `fake-logout-delay-ms`, a logout waits that many milliseconds
// before it applies and answers.
// While a file named as FAKE_TAILNET_DEVICES plus `-login-delay` exists, a
// login holds its name at once but reads `NeedsLogin` for that many
// milliseconds more, as while the real one waits for the tailnet's answer.
// A file named as FAKE_TAILNET_DEVICES plus `-services` lists the names that
// the fake Tailscale API's services hold, which no device gets either.
// Every logged event names its `statedir`, which tells the nodes apart.
// It also stands in for Serve: a plain HTTP listener on a loopback port,
// written to `--statedir`'s `fake-proxy.json` (`{"port": ...}`), proxies a
// request to the `Proxy` target of the service, or of the node itself, whose `<host>:443` matches
// its Host, read from the current serve config, so a target swaps before the
// write's answer. It names the target it used in `Fake-Serve-Proxy` and
// answers 502 when no service matches or the target fails, and 503 to
// everything while the node's `ShieldsUp` pref is set.

import {
  appendFileSync,
  existsSync,
  mkdirSync,
  readFileSync,
  renameSync,
  rmdirSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { connect, createServer, type Socket } from "node:net";
import { dirname, join } from "node:path";

/**
 * The node identity the fake persists in its state directory.
 */
type Node = {
  hostname: string;
  tags: string[];
  authKey: string;
  name: string;
  /**
   * The device on the tailnet, and its node key: each login makes another.
   */
  id: string;
  /**
   * A logout failed, or its tags changed without a login, which leaves it off
   * the tailnet with its key.
   */
  loggedOut?: boolean;
  /**
   * It was taken down, as by `tailscale down`, until the next `start`.
   */
  stopped?: boolean;
};

/**
 * What `tailnet.json` holds.
 */
type Tailnet = {
  peers?: Record<string, unknown>;
  dns?: Record<string, string[]>;
  listeners?: Record<string, number>;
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
const stateFile = join(flag("statedir"), "tailscaled.state");
const logFile = process.env.FAKE_TAILSCALED_LOG ?? "";

const log = (event: Record<string, unknown>): void => {
  if (logFile !== "") {
    appendFileSync(logFile, `${JSON.stringify({ ...event, pid: process.pid, statedir: flag("statedir") })}\n`);
  }
};

const devicesFile = process.env.FAKE_TAILNET_DEVICES ?? "";
const servicesFile = `${devicesFile}-services`;
const loginDelayFile = `${devicesFile}-login-delay`;
const devices = (): Record<string, string> =>
  existsSync(devicesFile)
    ? (JSON.parse(readFileSync(devicesFile, "utf8")) as Record<string, string>)
    : {};
/**
 * Changes the device file, which the tailnet's other fakes change too.
 */
const changeDevices = (change: (held: Record<string, string>) => Record<string, string>): void => {
  const lock = `${devicesFile}-lock`;
  for (let tries = 0; ; tries += 1) {
    try {
      mkdirSync(lock);
      break;
    } catch (error) {
      if (tries === 2000) {
        throw error;
      }
      Bun.sleepSync(1);
    }
  }
  try {
    writeFileSync(`${devicesFile}-next`, JSON.stringify(change(devices())));
    renameSync(`${devicesFile}-next`, devicesFile);
  } finally {
    rmdirSync(lock);
  }
};
const tailnet = (): Tailnet => {
  const path = join(dirname(devicesFile), "tailnet.json");
  return existsSync(path) ? (JSON.parse(readFileSync(path, "utf8")) as Tailnet) : {};
};
/**
 * The address of the device `id`.
 */
const addressOf = (id: string): string => {
  const [a = 0, b = 0] = new Bun.CryptoHasher("sha256").update(id).digest();
  return `100.80.${a}.${b}`;
};
/**
 * A DNS message that answers `name` with the A records `addresses`.
 */
const dnsAnswer = (name: string, addresses: string[]): string => {
  const question = [...name.split("."), ""].flatMap((label) => [label.length, ...Buffer.from(label)]);
  return Buffer.from([
    ...[0, 0, 0x84, 0, 0, 1, 0, addresses.length, 0, 0, 0, 0],
    ...[...question, 0, 1, 0, 1],
    ...addresses.flatMap((address) => [
      ...[0xc0, 12, 0, 1, 0, 1, 0, 0, 0, 60, 0, 4],
      ...address.split(".").map(Number),
    ]),
  ]).toString("base64");
};
/**
 * The name the tailnet gives a node that asks for `hostname`.
 */
const register = (hostname: string, id: string): string => {
  const services = existsSync(servicesFile)
    ? (JSON.parse(readFileSync(servicesFile, "utf8")) as string[])
    : [];
  let name = hostname;
  changeDevices((held) => {
    for (let n = 1; services.includes(name) || held[name] !== undefined; n += 1) {
      name = `${hostname}-${n}`;
    }
    return { ...held, [name]: id };
  });
  return name;
};

/**
 * What `tailscaled.state` holds, decoded: a login's prefs with its key in
 * `Config`, and its serve config apart, each under the login's id.
 */
const stored: Record<string, string> = existsSync(stateFile)
  ? Object.fromEntries(
      Object.entries(JSON.parse(readFileSync(stateFile, "utf8")) as Record<string, string>).map(
        ([key, value]) => [key, Buffer.from(value, "base64").toString()],
      ),
    )
  : {};
const profile = stored["_current-profile"] ?? "profile-fake";
const prefs = JSON.parse(stored[profile] ?? "{}") as {
  Config?: { PrivateNodeKey: string; Node: Node };
  ShieldsUp?: boolean;
};
let node: Node | undefined = prefs.Config?.Node;
// The tailnet has dropped its device, so its key is good for nothing.
if (node !== undefined && !Object.values(devices()).includes(node.id)) {
  node = undefined;
}
/**
 * Writes the state file whole, as the real one does.
 */
const saveState = (): void => {
  const state: Record<string, string> =
    node === undefined
      ? { "_machinekey": "privkey:fake-machine", "_profiles": "{}" }
      : {
          "_machinekey": "privkey:fake-machine",
          "_current-profile": profile,
          "_profiles": JSON.stringify({ [profile]: { Name: node.name } }),
          [profile]: JSON.stringify({
            Config: { PrivateNodeKey: `privkey:${node.id}`, Node: node },
            Hostname: node.hostname,
            AdvertiseTags: node.tags,
            ShieldsUp: serving.shieldsUp ?? false,
          }),
          [`_serve/${profile}`]: JSON.stringify(serving.config),
        };
  const encoded = Object.entries(state).map(([key, value]) => [
    key,
    Buffer.from(value).toString("base64"),
  ]);
  writeFileSync(`${stateFile}.next`, JSON.stringify(Object.fromEntries(encoded)), { mode: 0o600 });
  renameSync(`${stateFile}.next`, stateFile);
};
/**
 * Whether this process dropped its key from memory, as the real one does
 * when a logout fails: it can log out again only once it restarts.
 */
let keyDropped = false;
const loggedIn = (): Node | undefined => (node?.loggedOut ? undefined : node);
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
 * Splits the closed node ports off a serve config, as `closed`. A port 443
 * that serves HTTPS, as an App machine's does, stays in it.
 */
const compact = (
  full: Record<string, unknown>,
): { config: Record<string, unknown>; closed: boolean } => {
  const { TCP, ...config } = full;
  const ports = (TCP ?? {}) as Ports;
  const own = ports["443"]?.HTTPS === true;
  // Integer keys always stringify in ascending order.
  if (JSON.stringify(own ? { ...ports, "443": CLOSED["443"] } : ports) !== CLOSED_JSON) {
    return { config: full, closed: false };
  }
  return { config: own ? { TCP: { "443": ports["443"] }, ...config } : config, closed: true };
};

/**
 * The node ports the current serve config serves.
 */
const nodePorts = (): Ports =>
  serving.closed === true
    ? { ...CLOSED, ...((serving.config.TCP ?? {}) as Ports) }
    : ((serving.config.TCP ?? {}) as Ports);

const servingFile = join(flag("statedir"), "fake-serving.json");
let serving: Serving = existsSync(servingFile)
  ? (JSON.parse(readFileSync(servingFile, "utf8")) as Serving)
  : {
      config: JSON.parse(stored[`_serve/${profile}`] ?? "{}") as Record<string, unknown>,
      shieldsUp: prefs.ShieldsUp ?? false,
      advertise: [],
    };
const saveServing = (): void => {
  writeFileSync(servingFile, JSON.stringify(serving));
  saveState();
};
if (!existsSync(stateFile)) {
  writeFileSync(stateFile, "{}", { mode: 0o600 });
}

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

const status = (node = loggedIn()): Record<string, unknown> => ({
  BackendState: node === undefined ? "NeedsLogin" : node.stopped ? "Stopped" : "Running",
  MagicDNSSuffix: node === undefined ? "" : SUFFIX,
  Self:
    node === undefined
      ? { DNSName: "", HostName: "" }
      : {
          DNSName: `${node.name}.${SUFFIX}.`,
          HostName: node.hostname,
          TailscaleIPs: [addressOf(node.id)],
          Tags: node.tags.map((tag) => tag.toLowerCase()),
          CapMap:
            approved.length === 0
              ? {}
              : {
                  "service-host": [
                    Object.fromEntries(approved.map((service) => [service, ["100.100.1.1"]])),
                  ],
                },
        },
  Peer: node === undefined ? null : (tailnet().peers ?? null),
});

/**
 * Answers a `dial`, whose request head is `head`, as the real node does.
 */
const dial = (caller: Socket, head: string): void => {
  const header = (name: string) =>
    new RegExp(`^${name}: *(.*)$`, "im").exec(head)?.[1]?.trim() ?? "";
  const address = `${header("dial-host")} ${header("dial-port")}`;
  log({ event: "dial", address });
  const port = tailnet().listeners?.[address];
  if (port === undefined) {
    caller.end("HTTP/1.1 200 OK\r\nDial-Self: true\r\nContent-Length: 0\r\n\r\n");
    return;
  }
  const server = connect(port, "127.0.0.1", () => {
    caller.write(
      "HTTP/1.1 101 Switching Protocols\r\nUpgrade: ts-dial\r\nConnection: upgrade\r\n\r\n",
    );
    caller.pipe(server).pipe(caller);
  });
  server.on("error", () => caller.destroy());
  caller.on("error", () => server.destroy());
  caller.on("close", () => server.destroy());
};

// Bun's HTTP server can't switch to another protocol, so a `dial` is answered
// before it.
const http = `${socket}.h`;
rmSync(socket, { force: true });
rmSync(http, { force: true });
createServer((caller) => {
  caller.once("data", (first) => {
    const head = first.toString("latin1");
    if (head.startsWith("POST /localapi/v0/dial ")) {
      dial(caller, head);
      return;
    }
    const server = connect(http);
    server.write(first);
    caller.pipe(server).pipe(caller);
    server.on("error", () => caller.destroy());
    caller.on("error", () => server.destroy());
  });
}).listen(socket);
Bun.serve({
  unix: http,
  async fetch(request) {
    if (request.headers.get("host") !== "local-tailscaled.sock") {
      return new Response("invalid localapi request", { status: 403 });
    }
    const path = new URL(request.url).pathname;
    if (request.method === "GET" && path === "/localapi/v0/status") {
      return Response.json(status());
    }
    if (request.method === "GET" && path === "/localapi/v0/dns-query") {
      const query = new URL(request.url).searchParams;
      const name = query.get("name") ?? "";
      const addresses = query.get("type") === "A" ? (tailnet().dns?.[name] ?? []) : [];
      return Response.json({ Bytes: dnsAnswer(name, addresses), Resolvers: [] });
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
      const tags = [...body.UpdatePrefs.AdvertiseTags].sort().join();
      if (node !== undefined) {
        node.stopped = false;
        node.loggedOut ||= tags !== [...node.tags].sort().join();
        saveState();
      }
      pending = {
        authKey,
        hostname: body.UpdatePrefs.Hostname,
        tags: body.UpdatePrefs.AdvertiseTags,
      };
      return new Response(null, { status: 204 });
    }
    if (request.method === "POST" && path === "/localapi/v0/login-interactive") {
      let joining: Node | undefined;
      if (pending?.authKey.startsWith("tskey-auth-")) {
        const id = crypto.randomUUID();
        const joined = { ...pending, id, name: register(pending.hostname, id) };
        joining = joined;
        const finish = (): void => {
          node = joined;
          keyDropped = false;
          saveState();
        };
        if (existsSync(loginDelayFile)) {
          setTimeout(finish, Number(readFileSync(loginDelayFile, "utf8")));
        } else {
          finish();
        }
      }
      log({ event: "login-interactive", id: joining?.id, tags: joining?.tags });
      return new Response(null, { status: 204 });
    }
    if (request.method === "POST" && path === "/localapi/v0/logout") {
      log({ event: "logout", name: node?.name, tags: node?.tags, at: now() });
      if (node === undefined) {
        return new Response(null, { status: 204 });
      }
      if (keyDropped) {
        return new Response("no nodekey to log out", { status: 500 });
      }
      if (existsSync(join(flag("statedir"), "fake-logout-outage"))) {
        keyDropped = true;
        node.loggedOut = true;
        saveState();
        return new Response("fake logout outage", { status: 500 });
      }
      const delay = join(flag("statedir"), "fake-logout-delay-ms");
      if (existsSync(delay)) {
        await Bun.sleep(Number(readFileSync(delay, "utf8")));
      }
      if (node.authKey.endsWith("-ephemeral")) {
        const { name } = node;
        changeDevices(({ [name]: _, ...rest }) => rest);
      }
      node = undefined;
      // Its serve config and prefs go with its profile.
      serving = { config: {}, advertise: [] };
      saveServing();
      return new Response(null, { status: 204 });
    }
    if (request.method === "GET" && path === "/localapi/v0/serve-config") {
      if (loggedIn() === undefined) {
        // As the real one, which has no serve config without a login.
        return Response.json(null, { headers: { Etag: etag() } });
      }
      const full =
        serving.closed === true ? { ...serving.config, TCP: nodePorts() } : serving.config;
      return Response.json(full, { headers: { Etag: etag() } });
    }
    if (request.method === "POST" && path === "/localapi/v0/serve-config") {
      if (loggedIn() === undefined) {
        return new Response("netMap is nil", { status: 500 });
      }
      if (request.headers.get("if-match") !== etag()) {
        return new Response("etag mismatch", { status: 412 });
      }
      const delay = join(flag("statedir"), "fake-serve-config-delay-ms");
      if (existsSync(join(flag("statedir"), "fake-serve-config-outage"))) {
        return new Response("fake serve-config outage", { status: 500 });
      }
      const full = (await request.json()) as Record<string, unknown>;
      const { config, closed } = compact(full);
      const incoming = (full.TCP ?? {}) as Ports;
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
      const ports = Object.keys(config.TCP ?? {}).length;
      const logged = ports > 100 ? { ...config, TCP: `${ports} ports` } : config;
      log({ event: "serve-config", config: logged, closed, at: now() });
      return new Response(null, { status: 200 });
    }
    if (request.method === "GET" && path === "/localapi/v0/prefs") {
      return Response.json({
        WantRunning: loggedIn() !== undefined,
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
 * What a serve config serves by `<host>:<port>`.
 */
type Web = Record<string, { Handlers?: Record<string, { Proxy?: string }> }>;

/**
 * The `Proxy` target of the service or node the serve config serves on `host`'s
 * port 443.
 */
const target = (host: string): string | undefined => {
  const services = (serving.config.Services ?? {}) as Record<string, { Web?: Web }>;
  return [...Object.values(services), serving.config as { Web?: Web }]
    .map((service) => service.Web?.[`${host}:443`]?.Handlers?.["/"]?.Proxy)
    .find((proxy) => proxy !== undefined);
};

const proxy = Bun.serve({
  hostname: "127.0.0.1",
  port: 0,
  async fetch(request) {
    if (serving.shieldsUp) {
      return new Response("shields up", { status: 503 });
    }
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
