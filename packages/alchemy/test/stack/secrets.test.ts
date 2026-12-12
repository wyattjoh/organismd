import { afterAll, describe, expect, test } from "bun:test";
import {
  allKeys,
  api,
  commits,
  countingProxy,
  DEPLOY_TIMEOUT,
  fixture,
  appFor,
  expectSuccess,
  holdingProxy,
  leaseRequests,
  lossyProxy,
  ORGANISM,
  read,
  serve,
  stack,
  stackSource,
  unique,
} from "./harness.ts";

const secretsWorker = fixture("secrets-worker.ts");

/**
 * A stack whose ordinary Worker has the native secret `apiKey`, a json
 * value, a plain var, and two Durable Object classes.
 */
const source = (apiKey: string, stateOptions: string | undefined = undefined) =>
  stackSource({
    stateOptions,
    workerProps: `env: {
      API_KEY: Redacted.make(${JSON.stringify(apiKey)}),
      FLAGS: { beta: true, limit: 3 },
      GREETING: "hello",
      VAULT: Cloudflare.DurableObject("Vault"),
      EAGER: Cloudflare.DurableObject("Eager"),
    },`,
  });

/**
 * Every object key in the Organism's whole bucket that holds one of
 * `secrets`: every App's Prefix, the sealed Commit sets, every staged
 * Artifact, and the Alchemy State organismd keeps under `_organism/state*`.
 */
const holding = async (...secrets: string[]) => {
  const found: string[] = [];
  for (const key of await allKeys()) {
    const content = await read(key);
    if (secrets.some((secret) => content.includes(secret))) {
      found.push(key);
    }
  }
  return found;
};

/**
 * Where, and in which shape, `value` holds a Redacted value or a secret
 * binding item, as `path: shape` lines.
 */
const redactedShapes = (value: unknown, path = "$"): string[] => {
  if (Array.isArray(value)) {
    return value.flatMap((item, index) => redactedShapes(item, `${path}[${index}]`));
  }
  if (typeof value !== "object" || value === null) {
    return [];
  }
  const object = value as Record<string, unknown>;
  if (Object.keys(object).length === 1 && "__redacted__" in object) {
    return [`${path}: __redacted__`];
  }
  if (object._tag === "Redacted") {
    return [`${path}: _tag Redacted`];
  }
  const own =
    object.type === "secret_text" || object.type === "secret_key"
      ? [`${path}: ${object.type}`]
      : [];
  return [
    ...own,
    ...Object.entries(object).flatMap(([key, inner]) => redactedShapes(inner, `${path}.${key}`)),
  ];
};

describe("a Worker with native secrets and json env values", () => {
  const first = `sk-live-${unique("first")}`;
  const rotated = `sk-live-${unique("rotated")}`;
  const shop = stack({
    "alchemy.run.ts": source(first),
    "worker.ts": secretsWorker,
  });
  afterAll(() => shop.dispose(), DEPLOY_TIMEOUT);

  let name = "";

  test(
    "sees the secret in its handler and in Durable Object methods",
    async () => {
      expectSuccess("alchemy deploy", await shop.deploy());
      const app = await appFor(shop.stage);
      expect(app).toBeDefined();
      name = app!.name;
      expect(await serve(shop.stage, "/secret")).toEqual({ status: 200, body: first });
      expect(await serve(shop.stage, "/do")).toEqual({ status: 200, body: `vault ${first} 3` });
      expect(await serve(shop.stage, "/do-rpc")).toEqual({ status: 200, body: first });
      expect(await holding(first)).toEqual([]);
    },
    DEPLOY_TIMEOUT,
  );

  test("reads its Worker's State row back with every Redacted value intact", async () => {
    // organismd seals these in the bucket and opens them for the State API.
    const { body: row } = await api(
      "GET",
      `/state/stacks/OrganismTest/stages/${shop.stage}/resources/Api`,
    );
    const shapes = redactedShapes(row);
    console.log(`Redacted shapes in the Worker's State row:\n${shapes.join("\n")}`);
    expect(shapes).toContain("$.props.env.API_KEY: __redacted__");
    expect(shapes).toContain("$.attr.secrets: __redacted__");
    expect(row.props.env.API_KEY).toEqual({ __redacted__: first });
    expect(row.attr.secrets).toEqual({
      __redacted__: {
        API_KEY: { type: "secret_text", text: first },
        FLAGS: { type: "json", json: { beta: true, limit: 3 } },
      },
    });
  });

  test("sees the json value parsed in its handler", async () => {
    const response = await serve(shop.stage, "/json");
    expect(response.status).toBe(200);
    expect(JSON.parse(response.body)).toEqual({
      flags: { beta: true, limit: 3 },
      greeting: "hello",
    });
  });

  test("a Durable Object constructor sees the native binding", async () => {
    expect(await serve(shop.stage, "/eager")).toEqual({ status: 200, body: `eager ${first}` });
  });

  test(
    "serves a rotated secret after redeploying",
    async () => {
      shop.write("alchemy.run.ts", source(rotated));
      expectSuccess("alchemy deploy", await shop.deploy());
      expect(await serve(shop.stage, "/secret")).toEqual({ status: 200, body: rotated });
      expect(await serve(shop.stage, "/do-rpc")).toEqual({ status: 200, body: rotated });
    },
    DEPLOY_TIMEOUT,
  );

  test("writes no secret in plaintext to the bucket", async () => {
    const objects = await allKeys();
    expect(
      objects.some(
        (key) =>
          key.startsWith(`_organism/secrets/${name}/`) && /\/sets\/[0-9a-f]{32}\.age$/.test(key),
      ),
    ).toBe(true);
    expect(
      objects.some((key) => key.startsWith(`_organism/state-journal/OrganismTest/${shop.stage}/`)),
    ).toBe(true);
    expect(await holding(first, rotated)).toEqual([]);
  });
});

test(
  "a secret rotation presents the Stack lease and stops when it loses authority",
  async () => {
    const shop = stack({
      "alchemy.run.ts": source("original", "{ ttlSeconds: 10 }"),
      "worker.ts": secretsWorker,
    });
    const commitRequests = (method: string, pathname: string) =>
      method === "POST" && pathname.endsWith("/commit");
    try {
      expectSuccess("initial deploy", await shop.deploy());
      const app = (await appFor(shop.stage))!;
      shop.write("alchemy.run.ts", source("abandoned", "{ ttlSeconds: 10 }"));
      const proxy = holdingProxy({ hold: commitRequests, stall: leaseRequests("PUT") });
      try {
        const running = shop.startDeploy(proxy.env);
        await proxy.held;
        const headers = proxy.headers()!;
        expect(headers.get("Organism-Stack-Lease")).toBeTruthy();
        expect(headers.get("Organism-Stack")).toBe("OrganismTest");
        expect(headers.get("Organism-Stage")).toBe(shop.stage);
        const stopped = await running.done;
        expect(stopped.exitCode).not.toBe(0);
        expect(stopped.output).toContain("lost the Stack lease");
        proxy.release();
      } finally {
        proxy.stop();
      }
      expect((await appFor(shop.stage))!.name).toBe(app.name);
      expect(await serve(shop.stage, "/secret")).toEqual({ status: 200, body: "original" });
      shop.write("alchemy.run.ts", source("successor", "{ ttlSeconds: 10 }"));
      expectSuccess("successor deploy", await shop.deploy());
      expect(await serve(shop.stage, "/secret")).toEqual({ status: 200, body: "successor" });
    } finally {
      await shop.dispose();
    }
  },
  DEPLOY_TIMEOUT,
);

test(
  "stock raw and JWK SecretKeys deploy, stay out of the Bucket, and require explicit State CLI reveal",
  async () => {
    const raw = Buffer.from(unique("synthetic-raw")).toString("base64");
    const jwk = Buffer.from(unique("synthetic-jwk")).toString("base64url");
    const includesAny = (text: string) => text.includes(raw) || text.includes(jwk);
    const includesBoth = (text: string) => text.includes(raw) && text.includes(jwk);
    const shop = stack({
      "alchemy.run.ts": stackSource({
        workerProps: `env: {
          RAW: Cloudflare.Workers.SecretKey("RAW", {
            format: "raw", keyBase64: Redacted.make(${JSON.stringify(raw)}),
            algorithm: { name: "HMAC", hash: "SHA-256" }, usages: ["sign"],
          }),
          JWK: Cloudflare.Workers.SecretKey("JWK", {
            format: "jwk", keyJwk: Redacted.make({ kty: "oct", k: ${JSON.stringify(jwk)} }),
            algorithm: { name: "HMAC", hash: "SHA-256" }, usages: ["sign"],
          }),
        },`,
      }),
      "worker.ts": `export default { async fetch(_request, env) {
        const lengths = await Promise.all([env.RAW, env.JWK].map(async key =>
          (await crypto.subtle.sign("HMAC", key, new TextEncoder().encode("message"))).byteLength));
        return new Response(lengths.join(","));
      } };`,
    });
    const stage = (method: string, path: string) => method === "POST" && path === "/artifacts";
    const state = (method: string, path: string) =>
      method === "PUT" && path.endsWith("/resources/Api");
    let stageLeaked = false;
    let commitHadKeys = false;
    let stateHadKeys = false;
    const proxy = countingProxy((method, path, body) => {
      if (stage(method, path)) stageLeaked ||= includesAny(body);
      if (commits(method, path)) commitHadKeys ||= includesBoth(body);
      if (state(method, path)) stateHadKeys ||= includesBoth(body);
      return false;
    });
    try {
      const deploy = await shop.deploy(proxy.env);
      expect(includesAny(deploy.output)).toBe(false);
      expect(deploy.exitCode).toBe(0);
      expect(proxy.count(stage)).toBeGreaterThan(0);
      expect(stageLeaked).toBe(false);
      expect(commitHadKeys).toBe(true);
      expect(stateHadKeys).toBe(true);
      expect(await serve(shop.stage, "/")).toEqual({ status: 200, body: "32,32" });
      const keys = await allKeys();
      for (const prefix of [
        "_organism/artifacts/",
        `_organism/state/OrganismTest/${shop.stage}/`,
        `_organism/state-journal/OrganismTest/${shop.stage}/`,
      ]) {
        expect(keys.some((key) => key.startsWith(prefix))).toBe(true);
      }
      expect((await holding(raw, jwk)).length).toBe(0);

      const masked = await shop.readState("Api");
      expect(masked.exitCode).toBe(0);
      expect(includesAny(masked.output)).toBe(false);
      expect(masked.output.includes('"keyBase64": {')).toBe(true);
      expect(masked.output.includes('"keyJwk": {')).toBe(true);
      expect(masked.output.includes('"__redacted__": "<redacted>"')).toBe(true);
      const revealed = await shop.readState("Api", "--reveal");
      expect(revealed.exitCode).toBe(0);
      expect(includesBoth(revealed.output)).toBe(true);

      // Beta.88 may compare the masked old props to the plain desired ones.
      // An unchanged deployment must still not Commit another Version.
      const committed = proxy.count(commits);
      const unchanged = await shop.deploy(proxy.env);
      expect(unchanged.exitCode).toBe(0);
      expect(includesAny(unchanged.output)).toBe(false);
      expect(proxy.count(commits)).toBe(committed);

      // Force a property diff that formats the old props after both keys are removed.
      shop.write("alchemy.run.ts", stackSource({}));
      const plan = await shop.plan(undefined, "--detailed");
      expect(plan.exitCode).toBe(0);
      expect(plan.output.includes("properties:")).toBe(true);
      expect(includesAny(plan.output)).toBe(false);
    } finally {
      proxy.stop();
      await shop.dispose();
    }
  },
  DEPLOY_TIMEOUT,
);

const effectWorker = fixture("secrets-effect-worker.ts");

describe("an Effect-native Worker reading a native secret through Config", () => {
  const secret = `sk-live-${unique("config")}`;
  const shop = stack({
    "alchemy.run.ts": `
import * as Alchemy from "alchemy";
import * as Effect from "effect/Effect";
import * as Organism from ${JSON.stringify(ORGANISM)};
import Api from "./worker.ts";

export default Alchemy.Stack(
  "OrganismTest",
  { providers: Organism.providers(), state: Alchemy.localState() },
  Effect.gen(function* () {
    yield* Api;
  }),
);
`,
    "worker.ts": effectWorker,
  });
  afterAll(() => shop.dispose(), DEPLOY_TIMEOUT);

  test(
    "sees it in its handler and in a Durable Object method",
    async () => {
      expectSuccess("alchemy deploy", await shop.deploy({ ORGANISM_TEST_API_KEY: secret }));
      expect(await serve(shop.stage, "/")).toEqual({ status: 200, body: secret });
      expect(await serve(shop.stage, "/do")).toEqual({ status: 200, body: `keeper ${secret}` });
      expect(await appFor(shop.stage)).toBeDefined();
      expect(await holding(secret)).toEqual([]);
    },
    DEPLOY_TIMEOUT,
  );
});

describe("native bindings across a lost Commit response", () => {
  const shop = stack({
    "alchemy.run.ts": source("one"),
    "worker.ts": secretsWorker,
  });
  afterAll(() => shop.dispose(), DEPLOY_TIMEOUT);

  test(
    "the accepted binding survives a lost response and a successor Commit",
    async () => {
      expectSuccess("alchemy deploy", await shop.deploy());
      const name = (await appFor(shop.stage))!.name;
      const sets = async () =>
        (await allKeys()).filter(
          (key) =>
            key.startsWith(`_organism/secrets/${name}/`) && /\/sets\/[0-9a-f]{32}\.age$/.test(key),
        );
      const predecessor = await sets();
      expect(predecessor).toHaveLength(1);

      shop.write("alchemy.run.ts", source("two"));
      const proxy = lossyProxy((method, path) => method === "POST" && path.endsWith("/commit"));
      try {
        expect((await shop.deploy(proxy.env)).exitCode).not.toBe(0);
        expect(proxy.lost()).toBe(true);
      } finally {
        proxy.stop();
      }
      expect(await serve(shop.stage, "/secret")).toEqual({ status: 200, body: "two" });
      const accepted = await sets();
      expect(accepted).toHaveLength(1);
      expect(accepted).not.toEqual(predecessor);

      shop.write("alchemy.run.ts", source("three"));
      expectSuccess("alchemy deploy", await shop.deploy());
      expect(await serve(shop.stage, "/secret")).toEqual({ status: 200, body: "three" });
      const successor = await sets();
      expect(successor).toHaveLength(1);
      expect(successor).not.toEqual(accepted);
    },
    DEPLOY_TIMEOUT,
  );
});
