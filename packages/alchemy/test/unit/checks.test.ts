import { describe, expect, test } from "bun:test";
import * as Output from "alchemy/Output";
import { Stack } from "alchemy/Stack";
import * as Effect from "effect/Effect";
import * as Exit from "effect/Exit";
import { refuseUnsupported } from "../../src/checks.ts";

type Declared = { Type: string; id: string; Props: Record<string, unknown> };

const resource = ({ Type, id, Props }: Declared) => ({ Type, FQN: id, LogicalId: id, Props });

// A value that waits on another resource's output, like `cache.namespaceId`
// for a KV namespace the plan creates.
const cache = resource({ Type: "Cloudflare.KV.Namespace", id: "Cache", Props: {} });
const pending = new Output.PropExpr(Output.of(cache as any), "namespaceId");

/**
 * The sweep's refusal for a stack of `declared` resources, or `undefined`.
 */
const sweep = async (declared: Declared[], bindings: Record<string, unknown[]> = {}) => {
  const resources = Object.fromEntries([cache, ...declared.map(resource)].map((r) => [r.FQN, r]));
  const exit = await Effect.runPromiseExit(
    refuseUnsupported().pipe(
      Effect.provideService(Stack, {
        name: "Test",
        stage: "unit",
        resources,
        bindings,
        actions: {},
        output: undefined,
      } as any),
    ),
  );
  return Exit.isSuccess(exit) ? undefined : String(Exit.isFailure(exit) && exit.cause);
};

const bucket = (Props: Record<string, unknown>): Declared => ({
  Type: "Cloudflare.R2.Bucket",
  id: "Files",
  Props,
});

const worker = (Props: Record<string, unknown>): Declared => ({
  Type: "Cloudflare.Worker",
  id: "Api",
  Props: { main: "./worker.ts", ...Props },
});

describe("refuseUnsupported", () => {
  test("allows expression-backed props that resolve to allowed values", async () => {
    expect(
      await sweep([
        worker({ routes: Output.literal([]), env: Output.literal({}), tags: [pending] }),
        bucket({
          name: pending,
          jurisdiction: Output.literal("default"),
          cors: Output.literal([]).pipe(Output.map((rules) => rules)),
        }),
      ]),
    ).toBeUndefined();
  });

  for (const [what, jurisdiction] of [
    ["a literal", Output.literal("eu")],
    [
      "an expression over a literal",
      Output.literal("EU").pipe(Output.map((j: string) => j.toLowerCase())),
    ],
    ["a raw Effect, which reaches the provider unevaluated", Effect.succeed("eu")],
  ] as const) {
    test(`refuses a jurisdiction from ${what} next to an unresolved name`, async () => {
      expect(await sweep([bucket({ name: pending, jurisdiction })])).toContain(
        "R2 bucket Files: jurisdiction",
      );
    });
  }

  test("refuses expression-backed unsupported Worker props", async () => {
    expect(await sweep([worker({ routes: Output.literal([{ pattern: "a/*" }]) })])).toContain(
      "Worker Api: `routes` is not supported",
    );
    expect(await sweep([worker({ env: { GREETING: pending } })])).toContain(
      "Worker Api: `env` bindings are not supported yet",
    );
  });

  test("skips only the values that wait on another resource", async () => {
    expect(
      await sweep([worker({ main: pending, name: pending, domain: pending })]),
    ).toBeUndefined();
    expect(
      await sweep([worker({ tags: [pending] })], {
        Api: [{ sid: "Ai", data: { bindings: [{ type: "ai", name: "Ai" }] } }],
      }),
    ).toContain("binding Ai has type `ai`");
    expect(
      await sweep([worker({})], {
        Api: [
          {
            sid: "Files",
            data: {
              bindings: [
                { type: "r2_bucket", name: "Files", bucketName: pending, jurisdiction: pending },
              ],
            },
          },
        ],
      }),
    ).toBeUndefined();
  });
});
