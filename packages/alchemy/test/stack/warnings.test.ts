import { afterAll, describe, expect, test } from "bun:test";
import {
  DEPLOY_TIMEOUT,
  expectSuccess,
  serve,
  stack,
  stackSource,
  workerSource,
} from "./harness.ts";

/**
 * How often `text` occurs in `output`.
 */
const count = (output: string, text: string) => output.split(text).length - 1;

const IGNORED_WORKER =
  "Organism: Worker Api sets `logpush`, `observability`, `cache`, `limits`, `placement`, `codeUpdateStrategy`, which have no effect on an Organism";
const IGNORED_STORAGE =
  "Organism: Durable Object class Counter of Worker Api sets `storage`, which has no effect on an Organism";

/**
 * An ordinary Worker counting in its `Counter` Durable Object.
 */
const counterWorker = `
import { DurableObject } from "cloudflare:workers";

export class Counter extends DurableObject {
  async fetch() {
    const next = ((await this.ctx.storage.get("count")) ?? 0) + 1;
    await this.ctx.storage.put("count", next);
    return new Response(\`count \${next}\`);
  }
}

export default {
  fetch(request, env) {
    return env.COUNTER.getByName("shared").fetch(request);
  },
};
`;

describe("a stack setting props an Organism ignores", () => {
  const tuned = stack({
    "alchemy.run.ts": stackSource({
      workerProps: `
      logpush: true,
      observability: { enabled: true },
      cache: { enabled: true },
      limits: { cpuMs: 50 },
      placement: { mode: "smart" },
      codeUpdateStrategy: { mode: "immediate" },
      env: { COUNTER: Cloudflare.DurableObject("Counter", { storage: "sqlite" }) },`,
    }),
    "worker.ts": counterWorker,
  });
  afterAll(() => tuned.dispose(), DEPLOY_TIMEOUT);

  test(
    "warns once per resource at plan time, naming the props, and deploys",
    async () => {
      const plan = await tuned.plan();
      expectSuccess("alchemy plan", plan);
      expect(count(plan.output, IGNORED_WORKER)).toBe(1);
      expect(count(plan.output, IGNORED_STORAGE)).toBe(1);

      expectSuccess("alchemy deploy", await tuned.deploy());
      expect(await serve(tuned.stage, "/")).toEqual({ status: 200, body: "count 1" });
    },
    DEPLOY_TIMEOUT,
  );
});

test(
  "warns about a Container's scheduling, rollout and affinity settings",
  async () => {
    const scheduled = stack({
      "alchemy.run.ts": stackSource({
        workerProps: `env: {
        Web: Cloudflare.Container("Web", {
          image: "docker.io/library/busybox:1.37",
          schedulingPolicy: "durable_object",
          constraints: { tier: 1 },
          affinities: { colocation: "datacenter" },
          rollout: { kind: "rolling" },
        }),
      },`,
      }),
      "worker.ts": `
import { Container, getContainer } from "@cloudflare/containers";

export class Web extends Container {
  defaultPort = 8080;
}

export default {
  fetch(request, env) {
    return getContainer(env.Web, "web").fetch(request);
  },
};
`,
    });
    try {
      const plan = await scheduled.plan();
      expectSuccess("alchemy plan", plan);
      expect(
        count(
          plan.output,
          "Organism: Container Web sets `schedulingPolicy`, `constraints`, `affinities`, `rollout`, which have no effect on an Organism",
        ),
      ).toBe(1);
    } finally {
      await scheduled.dispose();
    }
  },
  DEPLOY_TIMEOUT,
);

test(
  "a stack setting none of them plans without these warnings",
  async () => {
    const plain = stack({
      "alchemy.run.ts": stackSource({}),
      "worker.ts": workerSource("plain"),
    });
    try {
      const plan = await plain.plan();
      expectSuccess("alchemy plan", plan);
      expect(plan.output).not.toContain("which has no effect on an Organism");
      expect(plan.output).not.toContain("which have no effect on an Organism");
    } finally {
      await plain.dispose();
    }
  },
  DEPLOY_TIMEOUT,
);
