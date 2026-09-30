// Stack-test harness: deploys real Alchemy stacks against the organismd that
// `cargo test --test alchemy_stacks` starts, and observes the results the way
// a developer or an end user would: the Alchemy CLI's outcome, the API, HTTP
// through Ingress, and the bucket.

import { mkdirSync, rmSync, writeFileSync } from "node:fs";
import http from "node:http";
import path from "node:path";
import { S3Client } from "bun";

const PACKAGE_DIR = path.resolve(import.meta.dirname, "../..");
const STACKS_DIR = path.join(PACKAGE_DIR, ".stacks");
const ALCHEMY_CLI = path.join(PACKAGE_DIR, "node_modules/alchemy/bin/cli.js");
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

const env = {
  url: required("ORGANISM_URL"),
  token: required("ORGANISM_API_TOKEN"),
  ingress: required("ORGANISM_TEST_INGRESS"),
  bucket: required("ORGANISM_TEST_BUCKET"),
  endpoint: required("ORGANISM_TEST_S3_ENDPOINT"),
  region: required("ORGANISM_TEST_S3_REGION"),
  accessKeyId: required("ORGANISM_TEST_S3_ACCESS_KEY_ID"),
  secretAccessKey: required("ORGANISM_TEST_S3_SECRET_ACCESS_KEY"),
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
): Promise<{ status: number; body: any }> => {
  const response = await fetch(`${env.url}${route}`, {
    method,
    headers: {
      authorization: `Bearer ${env.token}`,
      "content-type": "application/json",
    },
    body: body === undefined ? undefined : JSON.stringify(body),
  });
  const text = await response.text();
  return { status: response.status, body: text ? JSON.parse(text) : null };
};

/**
 * The App that claims `host`, if any.
 */
export const appFor = async (host: string) => {
  const { body } = await api("GET", "/status");
  return (body.apps as { name: string; hosts: string[]; version: string | null }[]).find((app) =>
    app.hosts.includes(host),
  );
};

/**
 * Sends `GET route` with `Host: host` through Ingress.
 */
export const ingress = (host: string, route = "/") =>
  new Promise<{ status: number; body: string }>((resolve, reject) => {
    const [hostname, port] = env.ingress.split(":");
    const request = http.request(
      { hostname, port: Number(port), path: route, headers: { host } },
      (response) => {
        let body = "";
        response.setEncoding("utf8");
        response.on("data", (chunk) => {
          body += chunk;
        });
        response.on("end", () => resolve({ status: response.statusCode ?? 0, body }));
      },
    );
    request.on("error", reject);
    request.end();
  });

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
 * The outcome of one Alchemy CLI run.
 */
export type Run = { exitCode: number; output: string };

/**
 * A stack in its own directory and stage, with its own local state.
 */
export type Stack = {
  dir: string;
  stage: string;
  /**
   * Writes `content` to `file` in the stack's directory.
   */
  write: (file: string, content: string) => void;
  /**
   * Each command takes environment overrides, such as another `ORGANISM_URL`.
   */
  plan: (env?: Record<string, string>) => Promise<Run>;
  deploy: (env?: Record<string, string>) => Promise<Run>;
  destroy: (env?: Record<string, string>) => Promise<Run>;
  /**
   * Destroys the stack and removes its directory.
   */
  dispose: () => Promise<void>;
};

/**
 * The source of an `alchemy.run.ts` that deploys `./worker.ts` as the App
 * `appId` (default `Shop`), with `workerProps` and `appProps` spliced into the
 * declarations, `preamble` run before the Worker's, `statements` run after
 * it, and `appPipe` applied to the App's declaration.
 */
export const stackSource = (options: {
  preamble?: string;
  workerProps?: string;
  appProps: string;
  appId?: string;
  appPipe?: string;
  statements?: string;
}) => `
import * as Alchemy from "alchemy";
import * as Cloudflare from "alchemy/Cloudflare";
import * as Output from "alchemy/Output";
import * as Effect from "effect/Effect";
import * as Organism from ${JSON.stringify(ORGANISM)};

export default Alchemy.Stack(
  "OrganismTest",
  { providers: Organism.providers(), state: Alchemy.localState() },
  Effect.gen(function* () {
    ${options.preamble ?? ""}
    const worker = yield* Cloudflare.Worker("Api", {
      main: "./worker.ts",
      compatibility: { date: "2026-09-01" },
      ${options.workerProps ?? ""}
    });
    ${options.statements ?? ""}
    const app = yield* Organism.App(${JSON.stringify(options.appId ?? "Shop")}, {
      worker,
      ${options.appProps}
    })${options.appPipe ? `.pipe(${options.appPipe})` : ""};
    return { name: app.name, url: app.url };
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
 * Creates a stack directory with `files` and a fresh stage.
 */
export const stack = (files: Record<string, string>): Stack => {
  const stage = unique("t");
  const dir = path.join(STACKS_DIR, stage);
  mkdirSync(path.join(dir, "home"), { recursive: true });
  const write = (file: string, content: string) => writeFileSync(path.join(dir, file), content);
  for (const [file, content] of Object.entries(files)) {
    write(file, content);
  }
  const run = async (
    command: string,
    overrides: Record<string, string> = {},
    ...args: string[]
  ): Promise<Run> => {
    const childEnv: Record<string, string | undefined> = {
      ...process.env,
      ...overrides,
      // No Cloudflare profile and no Cloudflare credentials: an Organism
      // stack never needs them.
      HOME: path.join(dir, "home"),
      CI: "1",
      NO_COLOR: "1",
    };
    for (const key of Object.keys(childEnv)) {
      if (key.startsWith("CLOUDFLARE_")) delete childEnv[key];
    }
    const child = Bun.spawn([process.execPath, ALCHEMY_CLI, command, "--stage", stage, ...args], {
      cwd: dir,
      env: childEnv,
      stdout: "pipe",
      stderr: "pipe",
    });
    const [stdout, stderr, exitCode] = await Promise.all([
      new Response(child.stdout).text(),
      new Response(child.stderr).text(),
      child.exited,
    ]);
    return { exitCode, output: `${stdout}\n${stderr}` };
  };
  const destroy = (env?: Record<string, string>) => run("destroy", env, "--yes");
  return {
    dir,
    stage,
    write,
    plan: (env) => run("plan", env),
    deploy: (env) => run("deploy", env, "--yes"),
    destroy,
    dispose: async () => {
      await destroy();
      rmSync(dir, { recursive: true, force: true });
    },
  };
};

/**
 * A proxy in front of organismd's API that forwards everything, except that
 * the response to the first `POST /apps` is lost after organismd acted on it.
 */
export const lossyProxy = () => {
  let lost = false;
  const server = Bun.serve({
    port: 0,
    hostname: "127.0.0.1",
    fetch: async (request) => {
      const url = new URL(request.url);
      const response = await fetch(`${env.url}${url.pathname}${url.search}`, {
        method: request.method,
        headers: request.headers,
        body: request.method === "GET" ? undefined : await request.arrayBuffer(),
      });
      if (!lost && request.method === "POST" && url.pathname === "/apps") {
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
 * Every App that claims `host`.
 */
export const appsFor = async (host: string) => {
  const { body } = await api("GET", "/status");
  return (body.apps as { name: string; hosts: string[] }[]).filter((app) =>
    app.hosts.includes(host),
  );
};

/**
 * Fails with the CLI output unless the run succeeded.
 */
export const expectSuccess = (what: string, run: Run) => {
  if (run.exitCode !== 0) {
    throw new Error(`${what} failed (exit ${run.exitCode}):\n${run.output}`);
  }
};
