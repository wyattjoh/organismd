import { afterAll, describe, expect, test } from "bun:test";
import { mkdirSync } from "node:fs";
import http from "node:http";
import path from "node:path";
import {
  api,
  appFor,
  expectSuccess,
  ingress,
  keys,
  object,
  stack,
  stackSource,
  unique,
} from "./harness.ts";

// A deploy starts Nodes and waits for every one to serve the new Version.
const DEPLOY_TIMEOUT = 240_000;

/**
 * Sends `GET route` with `Host: host` through Ingress, keeping the headers.
 */
const get = (host: string, route: string) =>
  new Promise<{ status: number; body: string; headers: http.IncomingHttpHeaders }>(
    (resolve, reject) => {
      const [hostname, port] = (process.env.ORGANISM_TEST_INGRESS as string).split(":");
      http
        .request({ hostname, port: Number(port), path: route, headers: { host } }, (response) => {
          let body = "";
          response.setEncoding("utf8");
          response.on("data", (chunk) => {
            body += chunk;
          });
          response.on("end", () =>
            resolve({ status: response.statusCode ?? 0, body, headers: response.headers }),
          );
        })
        .on("error", reject)
        .end();
    },
  );

/**
 * A Worker that answers `/api/*` itself, reaching an asset through its
 * `ASSETS` binding on `/api/style`, and every path no asset serves.
 */
const worker = `
export default {
  fetch(request, env) {
    const url = new URL(request.url);
    if (url.pathname === "/api/style") return env.ASSETS.fetch(new URL("/style.css", url));
    return new Response("the Worker answered " + url.pathname);
  },
};
`;

const page = (version: string) => `<h1>${version}</h1>`;

describe("a Worker with static assets", () => {
  const host = `${unique("site")}.test`;
  const site = stack({
    "alchemy.run.ts": stackSource({
      workerProps: `assets: { directory: "./public", runWorkerFirst: ["/api/*"] },`,
      appProps: `hosts: [${JSON.stringify(host)}]`,
    }),
    "worker.ts": worker,
  });
  mkdirSync(path.join(site.dir, "public/css"), { recursive: true });
  site.write("public/index.html", page("version one"));
  site.write("public/style.css", "body { color: red; }");
  site.write("public/css/copy.css", "body { color: red; }");
  site.write("public/_headers", "/style.css\n  X-Organism: static\n");
  afterAll(() => site.dispose(), DEPLOY_TIMEOUT);

  let staged: string[] = [];

  test(
    "serves its assets through Ingress beside the Worker's routes",
    async () => {
      const before = await keys("_organism/artifacts/assets");
      expectSuccess("alchemy deploy", await site.deploy());
      const app = await appFor(host);
      expect(app?.version).not.toBeNull();

      expect(await ingress(host, "/")).toEqual({ status: 200, body: page("version one") });
      const style = await get(host, "/style.css");
      expect(style.status).toBe(200);
      expect(style.body).toBe("body { color: red; }");
      expect(style.headers["content-type"]).toStartWith("text/css");
      expect(style.headers["x-organism"]).toBe("static");
      // A path no asset serves reaches the Worker, and so does one
      // `runWorkerFirst` routes to it, which also reaches assets through
      // the binding.
      expect(await ingress(host, "/dynamic")).toEqual({
        status: 200,
        body: "the Worker answered /dynamic",
      });
      expect(await ingress(host, "/api/hello")).toEqual({
        status: 200,
        body: "the Worker answered /api/hello",
      });
      expect(await ingress(host, "/api/style")).toEqual({
        status: 200,
        body: "body { color: red; }",
      });

      // Three distinct bodies are staged: identical files share one.
      staged = await keys("_organism/artifacts/assets");
      expect(staged.filter((key) => !before.includes(key))).toHaveLength(3);
    },
    DEPLOY_TIMEOUT,
  );

  test(
    "serves a changed asset after a redeploy, staging only its body",
    async () => {
      site.write("public/index.html", page("version two"));
      expectSuccess("alchemy deploy", await site.deploy());
      expect(await ingress(host, "/")).toEqual({ status: 200, body: page("version two") });
      expect((await get(host, "/style.css")).body).toBe("body { color: red; }");
      const now = await keys("_organism/artifacts/assets");
      expect(now.filter((key) => !staged.includes(key))).toHaveLength(1);

      // Alchemy's state records the assets' digest, never their content.
      const resource = `state/stacks/OrganismTest/stages/${site.stage}/resources/${encodeURIComponent("Api")}`;
      const { status, body: state } = await api("GET", `/${resource}`);
      expect(status).toBe(200);
      expect(state?.attr?.hash?.assets).toMatch(/^[0-9a-f]{64}$/);
      const stored = await object(
        `_organism/state/OrganismTest/${site.stage}/resources/${encodeURIComponent("Api")}.json`,
      );
      expect(JSON.stringify(stored)).not.toContain("version two");
    },
    DEPLOY_TIMEOUT,
  );

  test(
    "leaves the Deployment alone while the assets stay the same",
    async () => {
      const before = await appFor(host);
      expectSuccess("alchemy deploy", await site.deploy());
      expect((await appFor(host))?.version).toBe(before!.version);
    },
    DEPLOY_TIMEOUT,
  );
});
