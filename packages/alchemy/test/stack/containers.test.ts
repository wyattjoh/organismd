import { expect, test } from "bun:test";
import { appFor, keys, stack, stackSource } from "./harness.ts";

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
