import { afterAll, describe, expect, test } from "bun:test";
import { mkdirSync } from "node:fs";
import path from "node:path";
import {
  DEPLOY_TIMEOUT,
  api,
  appFor,
  expectSuccess,
  keys,
  read,
  serve,
  stack,
  stackSource,
} from "./harness.ts";

/**
 * Sends `GET route` to the App of `stage`, keeping the headers.
 */
const get = async (stage: string, route: string) => {
  const app = await appFor(stage);
  const response = await fetch(`http://127.0.0.1:${app!.port}${route}`, { redirect: "manual" });
  return { status: response.status, body: await response.text(), headers: response.headers };
};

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

const headers = "/style.css\n  X-Organism: static\n";
const redirects = "/former-static /style.css 307\n";
const assetsPrefix = "_organism/artifacts/assets";
const digest = (body: string) => new Bun.CryptoHasher("sha256").update(body).digest("hex");
const staticSite = () => {
  const site = stack({
    "alchemy.run.ts": stackSource({
      workerProps: `assets: { directory: "./public", runWorkerFirst: ["/api/*"] },`,
    }),
    "worker.ts": worker,
  });
  mkdirSync(path.join(site.dir, "public/css"), { recursive: true });
  site.write("public/index.html", page("version one"));
  site.write("public/style.css", "body { color: red; }");
  site.write("public/css/copy.css", "body { color: red; }");
  site.write("public/_headers", headers);
  site.write("public/_redirects", redirects);
  return site;
};

describe("a Worker with static assets", () => {
  const site = staticSite();
  const updating = staticSite();
  afterAll(() => site.dispose(), DEPLOY_TIMEOUT);
  afterAll(() => updating.dispose(), DEPLOY_TIMEOUT);

  test(
    "serves its assets beside the Worker's routes",
    async () => {
      const before = await keys(assetsPrefix);
      expectSuccess("alchemy deploy", await site.deploy());
      const app = await appFor(site.stage);
      expect(app?.version).not.toBeNull();

      expect(await serve(site.stage, "/")).toEqual({ status: 200, body: page("version one") });
      const style = await get(site.stage, "/style.css");
      expect(style.status).toBe(200);
      expect(style.body).toBe("body { color: red; }");
      expect(style.headers.get("content-type")).toStartWith("text/css");
      expect(style.headers.get("x-organism")).toBe("static");
      const redirect = await get(site.stage, "/former-static");
      expect(redirect.status).toBe(307);
      expect(redirect.headers.get("location")).toBe("/style.css");
      for (const name of ["_headers", "_redirects"]) {
        expect(await serve(site.stage, `/${name}`)).toEqual({
          status: 200,
          body: `the Worker answered /${name}`,
        });
      }
      // A path no asset serves reaches the Worker, and so does one
      // `runWorkerFirst` routes to it, which also reaches assets through
      // the binding.
      expect(await serve(site.stage, "/dynamic")).toEqual({
        status: 200,
        body: "the Worker answered /dynamic",
      });
      expect(await serve(site.stage, "/api/hello")).toEqual({
        status: 200,
        body: "the Worker answered /api/hello",
      });
      expect(await serve(site.stage, "/api/style")).toEqual({
        status: 200,
        body: "body { color: red; }",
      });

      // Four distinct bodies are staged: identical CSS files share one.
      const staged = await keys(assetsPrefix);
      expect(staged.filter((key) => !before.includes(key))).toHaveLength(4);
      expect(await read(`${assetsPrefix}/${digest(headers)}`)).toBe(headers);
      expect(await read(`${assetsPrefix}/${digest(redirects)}`)).toBe(redirects);
    },
    DEPLOY_TIMEOUT,
  );

  test(
    "serves a changed asset after a redeploy, staging only its body",
    async () => {
      expectSuccess("alchemy deploy", await updating.deploy());
      const before = await appFor(updating.stage);
      const staged = await keys(assetsPrefix);
      updating.write("public/index.html", page("version two"));
      expectSuccess("alchemy deploy", await updating.deploy());
      expect(await serve(updating.stage, "/")).toEqual({ status: 200, body: page("version two") });
      expect((await get(updating.stage, "/style.css")).body).toBe("body { color: red; }");
      const now = await keys(assetsPrefix);
      expect(now.filter((key) => !staged.includes(key))).toEqual([
        `${assetsPrefix}/${digest(page("version two"))}`,
      ]);
      expect((await appFor(updating.stage))?.version).toBe(before!.version);

      // Alchemy's State records the assets' digest, never their content.
      const resource = `state/stacks/OrganismTest/stages/${updating.stage}/resources/${encodeURIComponent("Api")}`;
      const { status, body: state } = await api("GET", `/${resource}`);
      expect(status).toBe(200);
      expect(state?.attr?.hash?.assets).toMatch(/^[0-9a-f]{64}$/);
      const stored = await read(
        `_organism/state/OrganismTest/${updating.stage}/resources/${encodeURIComponent("Api")}.json`,
      );
      expect(stored).not.toContain("version two");
      const artifact = await read(`_organism/artifacts/${state.attr.organism.artifact}.json`);
      for (const marker of ["X-Organism: static", "/former-static"]) {
        expect(JSON.stringify(state)).not.toContain(marker);
        expect(stored).not.toContain(marker);
        expect(artifact).not.toContain(marker);
      }
      expect(JSON.parse(artifact).assets).toEqual(
        expect.arrayContaining(
          (
            [
              ["_headers", headers],
              ["_redirects", redirects],
            ] as const
          ).map(([path, body]) => ({ path, sha256: digest(body), size: Buffer.byteLength(body) })),
        ),
      );
    },
    DEPLOY_TIMEOUT,
  );

  test(
    "leaves the Deployment alone while the assets stay the same",
    async () => {
      const before = await appFor(site.stage);
      expectSuccess("alchemy deploy", await site.deploy());
      expect((await appFor(site.stage))?.version).toBe(before!.version);
    },
    DEPLOY_TIMEOUT,
  );
});
