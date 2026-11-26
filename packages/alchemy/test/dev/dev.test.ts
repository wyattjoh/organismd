// `alchemy dev` over the stack fixtures, with no organismd and no Organism
// credentials: each stack runs on the stock local providers, serves its
// response on the URL `alchemy dev` reports, and is killed with its whole
// process tree. Run with `bun run test:dev`; CI runs it in the `stacks-1` shard.
import { describe, expect, test } from "bun:test";
import {
  type Running,
  ORGANISM,
  fixture,
  fixtureFiles,
  pollUntil,
  stack,
  workerSource,
} from "../stack/harness.ts";

/**
 * How long a case may take: its local servers start and it is killed.
 */
const CASE_TIMEOUT = 180_000;

/**
 * How long `alchemy dev` may take to report its Worker's or Website's URL.
 */
const READY_TIMEOUT = 90_000;

/**
 * How long a killed `alchemy dev` may take to close its output.
 */
const EXIT_TIMEOUT = 30_000;

/**
 * The source of an `alchemy.run.ts` that runs `declarations`, yields `body`
 * (the Workers `root` binds, which `alchemy dev` only starts when the stack
 * yields them too), then yields `root` and returns its `url`.
 */
const stackOf = (declarations: string, root: string, body = "") => `
import * as Alchemy from "alchemy";
import * as Cloudflare from "@alchemy.run/cloudflare";
import * as Effect from "effect/Effect";
import * as Organism from ${JSON.stringify(ORGANISM)};

${declarations}

export default Alchemy.Stack(
  "OrganismTest",
  { providers: Organism.providers(), state: Organism.state() },
  Effect.gen(function* () {
    ${body}
    const target = yield* ${root};
    return { url: target.url.as<string>() };
  }),
);
`;

/**
 * The URL `alchemy dev` reports for the resource `id`, once it reports it.
 */
const readyUrl = async (dev: Running, id: string): Promise<string> => {
  const pattern = new RegExp(`\\[${id}\\] ready at (\\S+)`);
  const ready = pollUntil(
    async () => dev.output().match(pattern)?.[1],
    (url) => url !== undefined,
    { timeoutMs: READY_TIMEOUT, intervalMs: 250 },
  );
  const url = await Promise.race([
    ready,
    dev.done.then(({ output }) => {
      throw new Error(`alchemy dev exited before serving \`${id}\`:\n${output}`);
    }),
  ]);
  if (url === undefined) {
    throw new Error(
      `alchemy dev did not report \`${id}\` within ${READY_TIMEOUT} ms:\n${dev.output()}`,
    );
  }
  return url;
};

/**
 * The status and body of `url`, or undefined while nothing listens there.
 */
const fetchText = async (url: string) => {
  try {
    const response = await fetch(url);
    return { status: response.status, body: await response.text() };
  } catch {
    return undefined;
  }
};

/**
 * Declares a case: the stack in `files` runs under `alchemy dev` as the
 * resource `id`, and each `[route, body]` in `responses` is served with 200
 * and a body containing `body`.
 */
const devCase = (
  name: string,
  files: Record<string, string>,
  id: string,
  responses: [route: string, body: string][],
) =>
  test(
    name,
    async () => {
      const site = stack(files);
      const dev = site.startDev();
      try {
        const base = await readyUrl(dev, id);
        for (const [route, body] of responses) {
          const response = await pollUntil(
            () => fetchText(`${base}${route}`),
            // A Worker's service binding can answer before its callee is
            // registered with the dev server, so wait for the body too.
            (value) => value?.status === 200 && value.body.includes(body),
            { timeoutMs: READY_TIMEOUT, intervalMs: 500 },
          );
          if (response?.status !== 200 || !response.body.includes(body)) {
            throw new Error(
              `GET ${route} answered ${response?.status} ${response?.body}, expected 200 containing ${body}:\n${dev.output()}`,
            );
          }
        }
      } finally {
        dev.kill();
        site.remove();
      }
      const exited = await Promise.race([
        dev.done.then(() => true),
        Bun.sleep(EXIT_TIMEOUT).then(() => false),
      ]);
      expect(exited).toBe(true);
    },
    CASE_TIMEOUT,
  );

describe("alchemy dev without organismd", () => {
  devCase(
    "serves a plain Worker",
    {
      "alchemy.run.ts": stackOf(
        `export const Api = Cloudflare.Worker("Api", { main: "./worker.ts", compatibility: { date: "2026-09-01" } });`,
        "Api",
      ),
      "worker.ts": workerSource("hello"),
    },
    "Api",
    [["/", "hello"]],
  );

  devCase(
    "serves two Workers joined by a service binding",
    {
      "alchemy.run.ts": stackOf(
        `import Api from "./api.ts";\nimport Greeter from "./greeter.ts";`,
        "Api",
        "yield* Greeter;",
      ),
      "api.ts": fixture("member-api.ts"),
      "greeter.ts": fixture("member-greeter.ts"),
    },
    "Api",
    [
      ["/rpc", "hello, api"],
      ["/fetch", "hello over fetch"],
    ],
  );

  devCase(
    "runs an ordinary Worker's Workflow on the stock local provider",
    {
      "alchemy.run.ts": stackOf(
        `export const Api = Effect.gen(function* () {
  const marks = yield* Cloudflare.KV.Namespace("Marks");
  return yield* Cloudflare.Worker("Api", {
    main: "./worker.ts",
    compatibility: { date: "2026-09-01" },
    env: { FLOW: Cloudflare.Workflow("Flow", { className: "Flow" }), MARKS: marks },
  });
});`,
        "Api",
      ),
      "worker.ts": fixture("workflow-worker.ts"),
    },
    "Api",
    [
      ["/start?id=local", "local"],
      // Set by a step after a sleep, so the run got that far without erroring.
      ["/marked?id=local", "marked 1"],
    ],
  );

  devCase(
    "runs a Domain model with Domain's own local backfill provider",
    {
      "alchemy.run.ts": stackOf(`import Api from "./worker.ts";`, "Api"),
      "worker.ts": fixture("domain-worker.ts"),
    },
    "Api",
    [
      ["/add", '"stream":"Counter/a"'],
      ["/total?stream=Counter%2Fa&version=1", '"sum":1'],
    ],
  );

  devCase(
    "serves a Vite SPA",
    {
      ...fixtureFiles("vite-spa"),
      "alchemy.run.ts": stackOf(
        `export const Website = Cloudflare.Website.Vite("Website", {
  assets: { notFoundHandling: "single-page-application" },
  env: { VITE_GREETING: "inlined at build time" },
});`,
        "Website",
      ),
    },
    "Website",
    [["/", "/src/client.ts"]],
  );

  devCase(
    "serves an Astro Website",
    {
      ...fixtureFiles("astro-static"),
      "alchemy.run.ts": stackOf(
        `export const Website = Cloudflare.Website.Astro("Website");`,
        "Website",
      ),
    },
    "Website",
    [["/", "A static page"]],
  );

  devCase(
    "serves a StaticSite, an assets-only Worker",
    {
      ".gitignore": "dist\nhome\n",
      "build.sh": "mkdir -p dist && cp pages/*.html dist/\n",
      "pages/index.html": "<h1>built by its command</h1>",
      "pages/about.html": "<h1>about</h1>",
      "pages/404.html": "<h1>no such page</h1>",
      "alchemy.run.ts": stackOf(
        `export const Website = Cloudflare.Website.StaticSite("Website", {
  command: "sh build.sh",
  outdir: "dist",
  assets: { notFoundHandling: "404-page" },
});`,
        "Website",
      ),
    },
    "Website",
    [
      ["/", "<h1>built by its command</h1>"],
      ["/about", "<h1>about</h1>"],
    ],
  );
});
