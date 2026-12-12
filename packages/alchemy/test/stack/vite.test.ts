// `Cloudflare.Website.Vite` deploys as on Cloudflare: Alchemy's Vite source
// builds it, organism collapses its server output into one module beside its
// client assets, and the stack differs from Alchemy's documented one only in
// its providers and state.
import { afterAll, describe, expect, test } from "bun:test";
import {
  DEPLOY_TIMEOUT,
  ORGANISM,
  attributes,
  expectSuccess,
  read,
  fetchApp,
  fixtureFiles,
  nodeAddress,
  stack,
  tailscaleEnabled,
  unique,
} from "./harness.ts";

// The fake tailscaled's MagicDNS suffix.
const SUFFIX = "fake-tailnet.ts.net";

// The domain the runner's first pass serves public hostnames under.
const DOMAIN = "example.test";

/**
 * The source of an `alchemy.run.ts` declaring `declarations` (among them a
 * Vite Website `Website`) that yields only the Website and returns its
 * `url`.
 */
const websiteSource = (declarations: string) => `
import * as Alchemy from "alchemy";
import * as Cloudflare from "@alchemy.run/cloudflare";
import * as Effect from "effect/Effect";
import * as Redacted from "effect/Redacted";
import * as Organism from ${JSON.stringify(ORGANISM)};

${declarations}

export default Alchemy.Stack(
  "OrganismTest",
  { providers: Organism.providers(), state: Organism.state() },
  Effect.gen(function* () {
    const website = yield* Website;
    return { url: website.url.as<string>() };
  }),
);
`;

/**
 * The client script the page at `route` of App `app` loads, read from the
 * App: its path and its source.
 */
const clientScript = async (app: string, route = "/") => {
  const page = await fetchApp(app, route);
  const src = page.body.match(/(?:src|href)="(\/assets\/[^"]+\.js)"/)?.[1];
  if (src === undefined) {
    throw new Error(`no client script in ${JSON.stringify(page)}`);
  }
  return { src, ...(await fetchApp(app, src)) };
};

for (const server of [true, false]) {
  test(
    `Vite leaves Redacted values out of the Artifact and assets ${server ? "with a Worker" : "without a Worker"}`,
    async () => {
      const privateValue = "synthetic-website-secret-never-in-bundle";
      const files = fixtureFiles(server ? "vite-self-url" : "vite-spa");
      const site = stack({
        ...files,
        "src/client.ts": `document.body.textContent = import.meta.env.VITE_PUBLIC + String(import.meta.env.VITE_PRIVATE);`,
        "alchemy.run.ts": websiteSource(`
export const Website = Cloudflare.Website.Vite("Website", {
  ${server ? 'main: "./src/worker.ts",' : ""}
  env: {
    VITE_PUBLIC: "synthetic-public-build-input",
    VITE_PRIVATE: Redacted.make(${JSON.stringify(privateValue)}),
    FLAGS: { example: true },
  },
});`),
      });
      try {
        expectSuccess("alchemy deploy", await site.deploy());
        const attr = await attributes(site.stage, "Website");
        const serialized = await read(`_organism/artifacts/${attr.hash.bundle}.json`);
        const artifact = JSON.parse(serialized);
        expect(artifact.module !== undefined && artifact.module !== null).toBe(server);
        expect(serialized).not.toContain(privateValue);
        const scripts = await Promise.all(
          (artifact.assets as { path: string; sha256: string }[])
            .filter(({ path }) => path.endsWith(".js"))
            .map(({ sha256 }) => read(`_organism/artifacts/assets/${sha256}`)),
        );
        expect(scripts.join("\n")).toContain("synthetic-public-build-input");
        expect(scripts.join("\n")).not.toContain(privateValue);
        const record = JSON.parse(await read(`_organism/apps/${attr.organism.app}.json`));
        expect(typeof record.secretSet === "string").toBe(server);
      } finally {
        await site.dispose();
      }
    },
    DEPLOY_TIMEOUT,
  );
}

describe("a TanStack Start Website with a bucket and a private backend", () => {
  const site = stack({
    ...fixtureFiles("vite-tanstack"),
    "alchemy.run.ts": websiteSource(`
export const Bucket = Cloudflare.R2.Bucket("Bucket");

export const Backend = Cloudflare.Worker("Backend", {
  main: "./backend.ts",
  workersDev: false,
  env: { BUCKET: Bucket },
});

export const Website = Cloudflare.Website.Vite("Website", {
  env: { BUCKET: Bucket, BACKEND: Backend, SECRET: Redacted.make("s3cret-value") },
});
`),
  });
  afterAll(() => site.dispose(), DEPLOY_TIMEOUT);

  let app = "";

  test(
    "serves SSR pages that read the bucket and a Brokered secret",
    async () => {
      expectSuccess("alchemy deploy", await site.deploy());
      app = (await attributes(site.stage, "Website")).organism.app;
      const empty = await fetchApp(app);
      expect(empty.status).toBe(200);
      expect(empty.body).toContain("no greeting yet");
      expect(empty.body).toContain("secret matches");

      const put = await fetch(`http://${await nodeAddress(app)}/api/greeting`, {
        method: "PUT",
        body: "Hello from the bucket",
      });
      expect(put.status).toBe(204);
      const page = await fetchApp(app);
      expect(page.status).toBe(200);
      expect(page.body).toContain("Hello from the bucket");

      const script = await clientScript(app);
      expect(script.status).toBe(200);
    },
    DEPLOY_TIMEOUT,
  );

  test(
    "plans no change when nothing changed",
    async () => {
      const plan = await site.plan();
      expectSuccess("alchemy plan", plan);
      expect(plan.output).toContain("Plan: no changes");
    },
    DEPLOY_TIMEOUT,
  );

  test(
    "rebuilds when its source changes",
    async () => {
      const index = fixtureFiles("vite-tanstack")["src/routes/index.tsx"]!;
      site.write(
        "src/routes/index.tsx",
        index.replace('"secret matches"', '"secret still matches"'),
      );
      expectSuccess("alchemy deploy", await site.deploy());
      const page = await fetchApp(app);
      expect(page.body).toContain("secret still matches");
      expect(page.body).toContain("Hello from the bucket");
    },
    DEPLOY_TIMEOUT,
  );
});

describe("a React Router Website with RSC environments", () => {
  const site = stack({
    ...fixtureFiles("vite-react-router"),
    "alchemy.run.ts": websiteSource(`
export const Website = Cloudflare.Website.Vite("Website", {
  compatibility: { date: "2026-08-31" },
  env: { GREETING: "Hello from React Router", SECRET: Redacted.make("s3cret-value") },
  viteEnvironments: { entry: "rsc", children: ["ssr"] },
});
`),
  });
  afterAll(() => site.dispose(), DEPLOY_TIMEOUT);

  test(
    "serves its RSC pages, its client assets and the ssr environment it loads",
    async () => {
      expectSuccess("alchemy deploy", await site.deploy());
      const app = (await attributes(site.stage, "Website")).organism.app;
      const page = await fetchApp(app);
      expect(page.status).toBe(200);
      expect(page.body).toContain("Hello from React Router");
      expect(page.body).toContain("secret matches");
      expect((await clientScript(app)).status).toBe(200);
      const rendered = await fetchApp(app, "/worker-render");
      expect(rendered.status).toBe(200);
      expect(JSON.parse(rendered.body).ok).toBe(true);

      const plan = await site.plan();
      expectSuccess("alchemy plan", plan);
      expect(plan.output).toContain("Plan: no changes");
    },
    DEPLOY_TIMEOUT,
  );
});

describe("a Vite Website inlining Worker.URL into its client bundle", () => {
  const source = (props = "") =>
    websiteSource(`
export const Website = Cloudflare.Website.Vite("Website", {
  main: "./src/worker.ts",
  env: { VITE_PUBLIC_URL: Cloudflare.Worker.URL },
  ${props}
});
`);
  const site = stack({ ...fixtureFiles("vite-self-url"), "alchemy.run.ts": source() });
  afterAll(() => site.dispose(), DEPLOY_TIMEOUT);

  let app = "";

  test.skipIf(!tailscaleEnabled)(
    "renders its own Service URL client-side",
    async () => {
      expectSuccess("alchemy deploy", await site.deploy());
      app = (await attributes(site.stage, "Website")).workerName;
      const script = await clientScript(app);
      expect(script.status).toBe(200);
      expect(script.body).toContain(`https://${app}.${SUFFIX}`);
    },
    DEPLOY_TIMEOUT,
  );

  test.skipIf(!tailscaleEnabled)(
    "renders its public hostname once it has a domain",
    async () => {
      const hostname = `${unique("vite")}.${DOMAIN}`;
      site.write("alchemy.run.ts", source(`domain: ${JSON.stringify(hostname)},`));
      expectSuccess("alchemy deploy", await site.deploy());
      const script = await clientScript(app);
      expect(script.body).toContain(`https://${hostname}`);
      expect(script.body).not.toContain(`https://${app}.${SUFFIX}`);
    },
    DEPLOY_TIMEOUT,
  );
});
