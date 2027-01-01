// Stack-test harness: deploys real Alchemy stacks against the organismd that
// `cargo test --test alchemy_stacks` starts, and observes the results the way
// a developer or an end user would: the Alchemy CLI's outcome, the API, HTTP
// to an App's Node on the public port organismd reports, and the bucket.

import { mkdirSync, readdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import http from "node:http";
import path from "node:path";
import { S3Client } from "bun";

const PACKAGE_DIR = path.resolve(import.meta.dirname, "../..");
const STACKS_DIR = path.join(PACKAGE_DIR, ".stacks");
const ALCHEMY_CLI = path.join(PACKAGE_DIR, "../node_modules/alchemy/bin/cli.js");
/**
 * The Organism package's entry, for stacks to import.
 */
export const ORGANISM = path.join(PACKAGE_DIR, "src/index.ts");

const required = (key: string): string => {
  const value = process.env[key];
  if (!value) {
    throw new Error(
      `${key} is unset; run the stack tests through \`cargo test --test alchemy_stacks\` inside devenv`,
    );
  }
  return value;
};

// Read on use, so a file that never reaches organismd (`test/dev`) can import
// this module without its environment.
const env = {
  get url() {
    return required("ORGANISM_URL");
  },
  get token() {
    return required("ORGANISM_API_TOKEN");
  },
  get bucket() {
    return required("ORGANISM_TEST_BUCKET");
  },
  get endpoint() {
    return required("ORGANISM_TEST_S3_ENDPOINT");
  },
  get region() {
    return required("ORGANISM_TEST_S3_REGION");
  },
  get accessKeyId() {
    return required("ORGANISM_TEST_S3_ACCESS_KEY_ID");
  },
  get secretAccessKey() {
    return required("ORGANISM_TEST_S3_SECRET_ACCESS_KEY");
  },
};

/**
 * The host memory budget (MB) the Organism under test splits between Apps,
 * as `Harness::memory_budget_mb` sets it: 2048 locally, more in CI, where
 * the daemon measures the whole job cgroup against a Node's share.
 */
export const memoryBudgetMb = Number(process.env.ORGANISM_TEST_MEMORY_MB ?? 2048);

/**
 * Whether the Organism under test runs a (fake) tailnet node. The runner
 * runs some files a second time against an Organism without Tailscale, with
 * `ORGANISM_TEST_TAILSCALE=off` and no fake Tailscale API.
 */
export const tailscaleEnabled = process.env.ORGANISM_TEST_TAILSCALE !== "off";

/**
 * The first port of the one block in the Organism's `portRange`, when
 * the runner's third pass gives it only one (`ORGANISM_TEST_ONE_BLOCK`),
 * so holding its slot B once an App has it makes every Roll fail.
 */
export const oneBlock = process.env.ORGANISM_TEST_ONE_BLOCK;

/**
 * Whether the Organism gives each new App a machine of its own on the
 * tailnet, as in the runner's fourth pass (`ORGANISM_TEST_APP_MACHINES`).
 */
export const appMachines = process.env.ORGANISM_TEST_APP_MACHINES === "on";

const tailscaleEnv = () => ({
  tailscaleApi: required("ORGANISM_TEST_TAILSCALE_API"),
  tailscaleToken: required("ORGANISM_TEST_TAILSCALE_TOKEN"),
});

/**
 * How long a test that deploys may take: a deploy starts Nodes and waits for
 * every one to serve the new Version.
 */
export const DEPLOY_TIMEOUT = 240_000;

/**
 * The source of the stack-test fixture `file`.
 */
export const fixture = (file: string) =>
  readFileSync(path.join(import.meta.dirname, "fixtures", file), "utf8");

/**
 * Every file of the stack-test fixture directory `dir`, by its path in it,
 * for a stack whose project spans several files, such as a Vite Website.
 */
export const fixtureFiles = (dir: string): Record<string, string> => {
  const root = path.join(import.meta.dirname, "fixtures", dir);
  return Object.fromEntries(
    readdirSync(root, { recursive: true, withFileTypes: true })
      .filter((entry) => entry.isFile())
      .map((entry) => {
        const file = path.join(entry.parentPath, entry.name);
        return [path.relative(root, file), readFileSync(file, "utf8")];
      }),
  );
};

/**
 * Runs an assertion known to fail on the pinned workerd (a tracked limitation).
 * It passes while `body` fails an `expect` and fails loudly, naming the
 * ticket, once `body` passes, so the assertion stays live instead of being
 * skipped. Any other error (a missing file, a bug in the body) propagates. Pin
 * the limitation's current behavior with ordinary assertions outside `body`, so
 * a different regression still fails.
 */
export const expectKnownFailure = async (ticket: string, body: () => unknown): Promise<void> => {
  try {
    await body();
  } catch (error) {
    // Bun's assertion errors are plain `Error`s whose message starts `expect(`.
    if (error instanceof Error && error.message.startsWith("expect(")) {
      return;
    }
    throw error;
  }
  throw new Error(
    `${ticket}: this assertion now passes; remove expectKnownFailure and close the ticket`,
  );
};

/**
 * Calls `probe` every `intervalMs` until `done` accepts what it returns or
 * `timeoutMs` passes, and returns the last value it returned.
 */
export const pollUntil = async <T>(
  probe: () => Promise<T>,
  done: (value: T) => boolean,
  { timeoutMs, intervalMs }: { timeoutMs: number; intervalMs: number },
): Promise<T> => {
  const deadline = Date.now() + timeoutMs;
  for (;;) {
    const value = await probe();
    if (done(value)) {
      return value;
    }
    await Bun.sleep(intervalMs);
    if (Date.now() >= deadline) {
      return value;
    }
  }
};

/**
 * A name no other test shares.
 */
export const unique = (prefix: string) =>
  `${prefix}-${process.pid}-${Math.random().toString(36).slice(2, 8)}`;

/**
 * Sends one request to organismd's TCP API.
 */
export const api = async (
  method: string,
  route: string,
  body?: unknown,
  headers: Record<string, string> = {},
  signal: AbortSignal | undefined = undefined,
): Promise<{ status: number; body: any }> => {
  const response = await fetch(`${env.url}${route}`, {
    method,
    signal,
    headers: {
      authorization: `Bearer ${env.token}`,
      "content-type": "application/json",
      ...headers,
    },
    body: body === undefined ? undefined : JSON.stringify(body),
  });
  const text = await response.text();
  return { status: response.status, body: text ? JSON.parse(text) : null };
};

/**
 * The Tailscale Service named `name` as the fake Tailscale API last had it
 * defined, or `undefined` when it isn't.
 */
export const tailscaleService = async (name: string): Promise<any> => {
  const tailnet = tailscaleEnv();
  const response = await fetch(`${tailnet.tailscaleApi}/api/v2/tailnet/-/services/${name}`, {
    headers: { authorization: `Bearer ${tailnet.tailscaleToken}` },
  });
  return response.status === 404 ? undefined : response.json();
};

/**
 * Defines, or with no `definition` deletes, the Tailscale Service `name` in
 * the fake Tailscale API, as someone other than organismd would.
 */
export const putTailscaleService = async (name: string, definition?: Record<string, unknown>) => {
  const tailnet = tailscaleEnv();
  await fetch(`${tailnet.tailscaleApi}/api/v2/tailnet/-/services/${name}`, {
    method: definition === undefined ? "DELETE" : "PUT",
    headers: { authorization: `Bearer ${tailnet.tailscaleToken}` },
    body: definition === undefined ? undefined : JSON.stringify({ name, ...definition }),
  });
};

/**
 * The attributes Alchemy recorded for `fqn` in `stage` of the test stack.
 */
export const attributes = async (stage: string, fqn: string): Promise<any> =>
  (
    await api(
      "GET",
      `/state/stacks/OrganismTest/stages/${stage}/resources/${encodeURIComponent(fqn)}`,
    )
  ).body?.attr;

/**
 * An App as `GET /status` lists it.
 */
export type AppStatus = {
  name: string;
  owner?: string;
  version: string | null;
  port: number;
  managedBy?: { stack: string; stage: string };
};

/**
 * Every App the test stack's Worker `id` (default `Api`) created in `stage`
 * as its primary Worker, oldest name first, found by the owner tag the provider
 * records.
 */
export const appsFor = async (stage: string, id = "Api") => {
  const { body } = await api("GET", "/status");
  const owner = `alchemy:OrganismTest/${stage}/${id}/`;
  return (body.apps as AppStatus[]).filter((app) => app.owner?.startsWith(owner));
};

/**
 * The App the test stack's Worker `id` (default `Api`) created in `stage`,
 * if any.
 */
export const appFor = async (stage: string, id = "Api") => (await appsFor(stage, id))[0];

/**
 * The loopback address of App `name`'s Node, from the public port
 * `GET /apps/{name}` reports: what an external ingress, or the App's
 * Tailscale Service, proxies to.
 */
export const nodeAddress = async (name: string) => {
  const { status, body } = await api("GET", `/apps/${name}`);
  if (status !== 200) {
    throw new Error(`GET /apps/${name} answered ${status}: ${JSON.stringify(body)}`);
  }
  return `127.0.0.1:${body.port}`;
};

/**
 * Sends `GET route` to App `name`'s Node on its reported port.
 */
export const fetchApp = async (name: string, route = "/") => {
  const response = await fetch(`http://${await nodeAddress(name)}${route}`);
  return { status: response.status, body: await response.text() };
};

/**
 * Sends `GET /` to App `name`'s Node with `Host: hostname`, as Pingap
 * forwards a request for one of its public hostnames.
 */
export const fetchHost = async (name: string, hostname: string) => {
  const response = await fetch(`http://${await nodeAddress(name)}/`, {
    headers: { host: hostname },
  });
  return { status: response.status, body: await response.text() };
};

/**
 * The routes the (fake) Pingap's config holds, public hostname to upstream
 * address, as `pingap_routes` in the Rust harness reads them; empty on an
 * Organism without the public endpoint.
 */
export const pingapRoutes = (): Record<string, string> => {
  const dir = process.env.ORGANISM_TEST_PINGAP_DIR;
  if (!dir) {
    return {};
  }
  const read = (file: string) => {
    try {
      return readFileSync(path.join(dir, file), "utf8");
    } catch {
      return "";
    }
  };
  const field = (text: string, key: string) =>
    text
      .split("\n")
      .find((line) => line.startsWith(`${key} = `))
      ?.split(" = ")[1]
      ?.replace(/^[["]+|[\]"]+$/g, "");
  const listed = field(read("servers/public.toml"), "locations");
  const routes: Record<string, string> = {};
  for (const name of listed?.split(", ").map((name) => name.replaceAll('"', "")) ?? []) {
    const host = field(read(`locations/${name}.toml`), "host");
    const addrs = field(read(`upstreams/${name}.toml`), "addrs");
    if (name !== "" && host !== undefined && addrs !== undefined) {
      routes[host] = addrs;
    }
  }
  return routes;
};

/**
 * Sends `GET route` to the one App the test stack's Worker `id` (default
 * `Api`) created in `stage`.
 */
export const serve = async (stage: string, route = "/", id = "Api") => {
  const apps = await appsFor(stage, id);
  if (apps.length !== 1) {
    throw new Error(`expected one App for ${id} in ${stage}, found ${JSON.stringify(apps)}`);
  }
  return fetchApp(apps[0].name, route);
};

/**
 * Opens a WebSocket to `route` on App `name`'s Node, sends each of
 * `messages` as a text frame, and answers each reply's text, then closes
 * with 1000 and waits for the peer's Close. Frames are small, so this speaks
 * only unfragmented frames under 64 KiB.
 */
export const websocketExchange = async (
  name: string,
  route: string,
  messages: string[],
  headers: Record<string, string> = {},
) => {
  const [hostname, port] = (await nodeAddress(name)).split(":");
  return new Promise<string[]>((resolve, reject) => {
    const request = http.request({
      hostname,
      port: Number(port),
      path: route,
      headers: {
        ...headers,
        connection: "Upgrade",
        upgrade: "websocket",
        "sec-websocket-version": "13",
        "sec-websocket-key": Buffer.from(crypto.getRandomValues(new Uint8Array(16))).toString(
          "base64",
        ),
      },
    });
    request.on("error", reject);
    request.setTimeout(5_000, () => request.destroy(new Error("WebSocket handshake timed out")));
    request.on("response", (response) => {
      response.resume();
      reject(
        new Error(
          response.statusCode === 101
            ? "received status 101 without a WebSocket upgrade"
            : `expected 101, got ${response.statusCode}`,
        ),
      );
    });
    request.on("upgrade", (_response, socket, head) => {
      socket.setTimeout(5_000, () => socket.destroy(new Error("WebSocket exchange timed out")));
      const frame = (opcode: number, payload: Buffer) => {
        const mask = Buffer.from(crypto.getRandomValues(new Uint8Array(4)));
        const length =
          payload.length < 126
            ? Buffer.from([0x80 | payload.length])
            : Buffer.from([0x80 | 126, payload.length >> 8, payload.length & 0xff]);
        const masked = payload.map((byte, index) => byte ^ mask[index % 4]);
        return Buffer.concat([Buffer.from([0x80 | opcode]), length, mask, masked]);
      };
      const replies: string[] = [];
      let buffered = head;
      socket.on("data", (chunk: Buffer) => {
        buffered = Buffer.concat([buffered, chunk]);
        while (buffered.length >= 2) {
          const opcode = buffered[0] & 0x0f;
          let length = buffered[1] & 0x7f;
          let offset = 2;
          if (length === 126) {
            if (buffered.length < 4) return;
            length = buffered.readUInt16BE(2);
            offset = 4;
          }
          if (buffered.length < offset + length) return;
          const payload = buffered.subarray(offset, offset + length);
          buffered = buffered.subarray(offset + length);
          if (opcode === 0x1) {
            replies.push(payload.toString("utf8"));
            const next = messages[replies.length];
            socket.write(
              next === undefined
                ? frame(0x8, Buffer.from([0x03, 0xe8]))
                : frame(0x1, Buffer.from(next)),
            );
          } else if (opcode === 0x8) {
            socket.end();
            resolve(replies);
          }
        }
      });
      socket.on("error", reject);
      socket.on("close", () => reject(new Error(`closed after ${JSON.stringify(replies)}`)));
      socket.write(frame(0x1, Buffer.from(messages[0])));
    });
    request.end();
  });
};

const bucket = () =>
  new S3Client({
    bucket: env.bucket,
    endpoint: env.endpoint,
    region: env.region,
    accessKeyId: env.accessKeyId,
    secretAccessKey: env.secretAccessKey,
  });

/**
 * Every object key under `prefix/` in the Organism's bucket.
 */
export const keys = async (prefix: string): Promise<string[]> => {
  const listed = await bucket().list({ prefix: `${prefix}/` });
  return (listed.contents ?? []).map((object) => object.key);
};

/**
 * Every object key in the Organism's bucket, `_organism/` included.
 */
export const allKeys = async (): Promise<string[]> => {
  const found: string[] = [];
  let continuationToken: string | undefined;
  do {
    const listed = await bucket().list({ continuationToken });
    found.push(...(listed.contents ?? []).map((object) => object.key));
    continuationToken = listed.isTruncated ? listed.nextContinuationToken : undefined;
  } while (continuationToken !== undefined);
  return found;
};

/**
 * The object at `key` in the Organism's bucket as JSON, or `undefined` when
 * there is none.
 */
export const object = async (key: string): Promise<any> => {
  const file = bucket().file(key);
  return (await file.exists()) ? JSON.parse(await file.text()) : undefined;
};

/**
 * The object at `key` in the Organism's bucket, as text.
 */
export const read = (key: string): Promise<string> => bucket().file(key).text();

/**
 * The outcome of one Alchemy CLI run.
 */
export type Run = { exitCode: number; output: string };

/**
 * A deploy still running, which a test can kill as a crash would, or
 * interrupt as Ctrl-C would.
 */
export type Running = {
  kill: () => void;
  interrupt: () => void;
  done: Promise<Run>;
  /**
   * The output so far, for a command that stays up, such as `alchemy dev`.
   */
  output: () => string;
};

/**
 * A stack in its own directory and stage.
 */
export type Stack = {
  dir: string;
  stage: string;
  /**
   * Writes `content` to `file` in the stack's directory.
   */
  write: (file: string, content: string) => void;
  /**
   * Each command takes environment overrides, such as another `ORGANISM_URL`,
   * and a deploy extra CLI arguments, such as `--adopt`.
   */
  plan: (env?: Record<string, string>, ...args: string[]) => Promise<Run>;
  /** Reads a resource through the stock Alchemy State CLI. */
  readState: (fqn: string, ...args: string[]) => Promise<Run>;
  deploy: (env?: Record<string, string>, ...args: string[]) => Promise<Run>;
  /**
   * Starts a deploy without waiting for it.
   */
  startDeploy: (env?: Record<string, string>) => Running;
  /**
   * Starts `alchemy dev` in the stack's directory, without an Organism.
   */
  startDev: (env?: Record<string, string>) => Running;
  destroy: (env?: Record<string, string>) => Promise<Run>;
  /**
   * Removes the stack's directory and its CLI home, without destroying it.
   */
  remove: () => void;
  /**
   * Destroys the stack and removes its directory.
   */
  dispose: () => Promise<void>;
};

/**
 * The source of an `alchemy.run.ts` that deploys `./worker.ts` as the Worker
 * `Api`, its own App, with `workerProps` spliced into its declaration,
 * `preamble` run before it and `statements` after it, and `workerPipe`
 * applied to it. Its state lives in the Organism, through
 * `Organism.state(stateOptions)`.
 */
export const stackSource = (options: {
  stateOptions?: string;
  preamble?: string;
  workerProps?: string;
  workerPipe?: string;
  statements?: string;
}) => `
import * as Alchemy from "alchemy";
import * as Cloudflare from "@alchemy.run/cloudflare";
import * as Output from "alchemy/Output";
import * as Effect from "effect/Effect";
import * as Redacted from "effect/Redacted";
import * as Organism from ${JSON.stringify(ORGANISM)};

export default Alchemy.Stack(
  "OrganismTest",
  { providers: Organism.providers(), state: Organism.state(${options.stateOptions ?? ""}) },
  Effect.gen(function* () {
    ${options.preamble ?? ""}
    const worker = yield* Cloudflare.Worker("Api", {
      main: "./worker.ts",
      compatibility: { date: "2026-09-01" },
      ${options.workerProps ?? ""}
    })${options.workerPipe ? `.pipe(${options.workerPipe})` : ""};
    ${options.statements ?? ""}
    return { name: Organism.attributesOf(worker).app, url: worker.url };
  }),
);
`;

/**
 * A Worker module that answers every request with `body`.
 */
export const workerSource = (body: string) => `
export default {
  fetch() {
    return new Response(${JSON.stringify(body)});
  },
};
`;

/**
 * SIGKILLs `pid` and every process under it, as a crash would: Alchemy's CLI
 * launcher runs the CLI itself as a child process.
 */
const killTree = (pid: number) => {
  let children: string[] = [];
  try {
    children =
      process.platform === "linux"
        ? readFileSync(`/proc/${pid}/task/${pid}/children`, "utf8").split(" ")
        : Bun.spawnSync(["pgrep", "-P", String(pid)])
            .stdout.toString()
            .split("\n");
  } catch {}
  // A process may exit between listing its children and signalling it.
  try {
    process.kill(pid, "SIGKILL");
  } catch {}
  for (const child of children.filter(Boolean)) {
    killTree(Number(child));
  }
};

/**
 * Creates a stack directory with `files` and a fresh stage, or `stage` to
 * deploy an existing stack's stage from another directory, as another
 * machine would.
 */
export const stack = (files: Record<string, string>, stage = unique("t")): Stack => {
  const dir = path.join(STACKS_DIR, unique(stage));
  // The CLI's home (and Bun's cache) sits beside the stack, not in it, so a
  // Website's input hash, which reads its project, never sees it grow.
  const home = `${dir}-home`;
  mkdirSync(dir, { recursive: true });
  mkdirSync(home, { recursive: true });
  const write = (file: string, content: string) => {
    mkdirSync(path.dirname(path.join(dir, file)), { recursive: true });
    writeFileSync(path.join(dir, file), content);
  };
  for (const [file, content] of Object.entries(files)) {
    write(file, content);
  }
  const start = (
    command: string,
    overrides: Record<string, string> = {},
    ...args: string[]
  ): Running => {
    const childEnv: Record<string, string | undefined> = {
      ...process.env,
      ...overrides,
      // No Cloudflare profile and no Cloudflare credentials: an Organism
      // stack never needs them.
      HOME: home,
      CI: "1",
      NO_COLOR: "1",
    };
    for (const key of Object.keys(childEnv)) {
      if (key.startsWith("CLOUDFLARE_")) delete childEnv[key];
    }
    // `alchemy dev` runs on the local state store and needs no Organism, so
    // it must not see one, even when the test process has one.
    if (command === "dev") {
      delete childEnv.ORGANISM_URL;
      delete childEnv.ORGANISM_API_TOKEN;
    }
    // Tests match the CLI's plain output, and FORCE_COLOR overrides NO_COLOR.
    delete childEnv.FORCE_COLOR;
    const target = command === "state" ? [command] : [command, "--stage", stage];
    const child = Bun.spawn([process.execPath, ALCHEMY_CLI, ...target, ...args], {
      cwd: dir,
      env: childEnv,
      stdout: "pipe",
      stderr: "pipe",
    });
    let stdout = "";
    let stderr = "";
    const collect = async (stream: ReadableStream<Uint8Array>, add: (text: string) => void) => {
      const decoder = new TextDecoder();
      for await (const chunk of stream) {
        add(decoder.decode(chunk, { stream: true }));
      }
    };
    const done = Promise.all([
      collect(child.stdout, (text) => (stdout += text)),
      collect(child.stderr, (text) => (stderr += text)),
      child.exited,
    ]).then(([, , exitCode]) => ({ exitCode, output: `${stdout}\n${stderr}` }));
    return {
      // The launcher forwards SIGINT to the CLI.
      kill: () => killTree(child.pid),
      interrupt: () => child.kill("SIGINT"),
      done,
      output: () => `${stdout}\n${stderr}`,
    };
  };
  const run = (command: string, overrides?: Record<string, string>, ...args: string[]) =>
    start(command, overrides, ...args).done;
  const destroy = (env?: Record<string, string>) => run("destroy", env, "--yes");
  const remove = () => {
    rmSync(dir, { recursive: true, force: true });
    rmSync(home, { recursive: true, force: true });
  };
  return {
    dir,
    stage,
    write,
    plan: (env, ...args) => run("plan", env, ...args),
    readState: (fqn, ...args) => run("state", {}, "read", `OrganismTest/${stage}/${fqn}`, ...args),
    deploy: (env, ...args) => run("deploy", env, "--yes", ...args),
    startDeploy: (env) => start("deploy", env, "--yes"),
    startDev: (env) => start("dev", env),
    destroy,
    remove,
    dispose: async () => {
      await destroy();
      remove();
    },
  };
};

/**
 * Forwards `request` to organismd's API.
 */
const forward = async (request: Request) => {
  const url = new URL(request.url);
  return fetch(`${env.url}${url.pathname}${url.search}`, {
    method: request.method,
    headers: request.headers,
    body: request.method === "GET" ? undefined : await request.arrayBuffer(),
  });
};

/**
 * A proxy in front of organismd's API that forwards everything, except the
 * first request `matches` picks: by default its response is lost after
 * organismd acted on it; with `refuse`, it fails without reaching organismd.
 * The default picks the first `POST /apps`.
 */
export const lossyProxy = (
  matches: (method: string, path: string) => boolean = (method, path) =>
    method === "POST" && path === "/apps",
  { refuse = false }: { refuse?: boolean } = {},
) => {
  let lost = false;
  const server = Bun.serve({
    port: 0,
    hostname: "127.0.0.1",
    // A Commit waits for every Node to serve its Version.
    idleTimeout: 0,
    fetch: async (request) => {
      const url = new URL(request.url);
      const picked = !lost && matches(request.method, url.pathname);
      if (picked && refuse) {
        lost = true;
        return new Response("organismd is unavailable", { status: 503 });
      }
      const response = await forward(request);
      if (picked) {
        lost = true;
        return new Response("the connection dropped", { status: 502 });
      }
      return response;
    },
  });
  return {
    env: { ORGANISM_URL: `http://127.0.0.1:${server.port}` },
    lost: () => lost,
    stop: () => server.stop(true),
  };
};

/**
 * Picks requests by method and path.
 */
export type Route = (method: string, pathname: string) => boolean;

/**
 * A proxy in front of organismd's API that forwards everything, except that
 * the requests `refuse` picks by method, path and body fail with a 503
 * without reaching organismd, and counts the requests it forwarded.
 */
export const countingProxy = (
  refuse?: (method: string, pathname: string, body: string) => boolean,
) => {
  const forwarded: { method: string; pathname: string }[] = [];
  const server = Bun.serve({
    port: 0,
    hostname: "127.0.0.1",
    // A Commit waits for every Node to serve its Version.
    idleTimeout: 0,
    fetch: async (request) => {
      const { pathname, search } = new URL(request.url);
      const body = request.method === "GET" ? undefined : await request.text();
      if (refuse?.(request.method, pathname, body ?? "")) {
        return new Response("refused by the test", { status: 503 });
      }
      forwarded.push({ method: request.method, pathname });
      return fetch(`${env.url}${pathname}${search}`, {
        method: request.method,
        headers: request.headers,
        body,
      });
    },
  });
  return {
    env: { ORGANISM_URL: `http://127.0.0.1:${server.port}` },
    /**
     * How many forwarded requests `route` picks.
     */
    count: (route: Route) =>
      forwarded.filter(({ method, pathname }) => route(method, pathname)).length,
    stop: () => server.stop(true),
  };
};

export const commits: Route = (method, pathname) =>
  method === "POST" && pathname.endsWith("/commit");

/**
 * Stack lease requests: POST acquires, PUT renews, DELETE releases.
 */
export const leaseRequests =
  (leaseMethod: string): Route =>
  (method, pathname) =>
    method === leaseMethod && pathname.endsWith("/lease");

/**
 * A proxy in front of organismd's API that forwards everything until
 * `release` is called, except that it holds requests on `hold` (by default
 * every Commit) back from organismd, and drops them if their client gave up
 * meanwhile, holds the responses to `holdResponse` after organismd acted,
 * and never answers `stall` at all.
 */
export const holdingProxy = (
  routes: { hold?: Route; holdResponse?: Route; stall?: Route } = { hold: commits },
) => {
  const { promise: held, resolve: hold } = Promise.withResolvers<void>();
  const { promise: released, resolve: release } = Promise.withResolvers<void>();
  let heldHeaders: Headers | undefined;
  const matches = (route: Route | undefined, request: Request) =>
    route?.(request.method, new URL(request.url).pathname) ?? false;
  const server = Bun.serve({
    port: 0,
    hostname: "127.0.0.1",
    idleTimeout: 0,
    fetch: async (request) => {
      if (matches(routes.stall, request)) {
        await released;
        return new Response("stalled", { status: 504 });
      }
      if (matches(routes.hold, request)) {
        heldHeaders = new Headers(request.headers);
        hold();
        await released;
        if (request.signal.aborted) {
          return new Response("the client gave up", { status: 499 });
        }
      }
      const response = await forward(request);
      if (matches(routes.holdResponse, request)) {
        hold();
        await released;
      }
      return response;
    },
  });
  return {
    env: { ORGANISM_URL: `http://127.0.0.1:${server.port}` },
    /**
     * Resolves once a request or response is being held.
     */
    held,
    headers: () => heldHeaders,
    release: () => release(),
    stop: () => {
      release();
      server.stop(true);
    },
  };
};

/**
 * Fails with the CLI output unless the run succeeded.
 */
export const expectSuccess = (what: string, run: Run) => {
  if (run.exitCode !== 0) {
    throw new Error(`${what} failed (exit ${run.exitCode}):\n${run.output}`);
  }
};
