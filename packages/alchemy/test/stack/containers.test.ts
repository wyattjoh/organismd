import { expect, test } from "bun:test";
import { appFor, keys, ORGANISM, stack, stackSource } from "./harness.ts";

test("refuses a standalone Container whose only upstream is an Action", async () => {
  const refused = stack({
    "alchemy.run.ts": `
import * as Alchemy from "alchemy";
import * as Cloudflare from "@alchemy.run/cloudflare";
import * as Effect from "effect/Effect";
import * as Organism from ${JSON.stringify(ORGANISM)};

const Image = Alchemy.Action("Image", Effect.fn(function* () {
  return yield* Effect.succeed("docker.io/library/busybox:1.37");
}));
export default Alchemy.Stack("OrganismTest", {
  providers: Organism.providers(), state: Organism.state(),
}, Effect.gen(function* () {
  const image = yield* Image({});
  yield* Cloudflare.Container("Standalone", { image }).Application;
}));`,
  });
  try {
    const run = await refused.plan();
    expect(run.output).toContain("Container Standalone: Containers are not supported");
    expect(run.exitCode).not.toBe(0);
  } finally {
    refused.remove();
  }
}, 60_000);

test("refuses a Container with an unresolved image during plan, before staging any Artifact", async () => {
  const refused = stack({
    "alchemy.run.ts": stackSource({
      preamble: `const cache = yield* Cloudflare.KV.Namespace("Cache");`,
      workerProps: `env: { Web: Cloudflare.Container("Web", { image: cache.title }) },`,
    }),
    "worker.ts": `
export class Web {}
export default { fetch: () => new Response("ok") };
`,
  });
  try {
    const artifacts = await keys("_organism/artifacts");
    const run = await refused.plan();
    expect(run.exitCode).not.toBe(0);
    expect(run.output).toContain("Containers are not supported by the Organism workerd runtime");
    expect(await appFor(refused.stage)).toBeUndefined();
    expect(await keys("_organism/artifacts")).toEqual(artifacts);
  } finally {
    await refused.dispose();
  }
}, 60_000);
