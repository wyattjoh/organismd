import { describe, expect, test } from "bun:test";
import { BunServices } from "@effect/platform-bun";
import * as Output from "alchemy/Output";
import { Stack } from "alchemy/Stack";
import { inMemoryState } from "alchemy/State";
import * as Effect from "effect/Effect";
import * as Exit from "effect/Exit";
import * as Logger from "effect/Logger";
import { type BindingRow, bindingAliases, bindingConfig, refusalOf } from "../../src/bindings.ts";
import { refuseUnsupported } from "../../src/checks.ts";
import { envConfig, needsWrapper } from "../../src/env.ts";

type Declared = { Type: string; id: string; Props: Record<string, unknown> };

const resource = ({ Type, id, Props }: Declared) => ({ Type, FQN: id, LogicalId: id, Props });

const worker = (id: string, Props: Record<string, unknown> = {}): Declared => ({
  Type: "Cloudflare.Worker",
  id,
  Props: { main: "./worker.ts", ...Props },
});

const workflow = (id: string, Props: Record<string, unknown> = {}): Declared => ({
  Type: "Cloudflare.Workflow",
  id,
  Props: { className: id, scriptName: "api", ...Props },
});

/**
 * A Workflow binding as Alchemy's Workflow layers record it on a Worker.
 */
const workflowRow = (name: string, extra: Record<string, unknown> = {}): BindingRow => ({
  sid: name,
  data: {
    bindings: [
      {
        type: "workflow",
        name,
        workflowName: `api-${name.toLowerCase()}-1234abcd`,
        className: name,
        ...extra,
      },
    ],
  },
});

/**
 * Runs the stack sweep over `declared` with `recorded` state rows, giving its
 * refusal, if any, and the plan warnings it logged.
 */
const sweep = async (
  declared: Declared[],
  bindings: Record<string, unknown[]> = {},
  recorded: Record<string, unknown> = {},
) => {
  const warnings: string[] = [];
  const capture = Logger.make(({ logLevel, message }) => {
    if (logLevel === "Warn") {
      warnings.push(([] as unknown[]).concat(message).map(String).join(" "));
    }
  });
  const exit = await Effect.runPromiseExit(
    refuseUnsupported().pipe(
      Effect.provide(Logger.layer([capture])),
      Effect.provide(BunServices.layer),
      Effect.provide(inMemoryState({ Test: { unit: recorded as any } })),
      Effect.provideService(Stack, {
        name: "Test",
        stage: "unit",
        resources: Object.fromEntries(declared.map(resource).map((r) => [r.FQN, r])),
        bindings,
        actions: {},
        output: undefined,
      } as any),
    ),
  );
  return {
    refusal: Exit.isSuccess(exit) ? undefined : String(Exit.isFailure(exit) && exit.cause),
    warnings,
  };
};

describe("Workflow bindings", () => {
  test("deploy as celld workflows hosted by the declaring Worker", () => {
    const rows = [workflowRow("Orders")];
    expect(refusalOf(rows, { script: "api", previousClasses: [] })).toBeUndefined();
    expect(bindingConfig(rows, "api")).toEqual({
      workflows: [
        {
          name: "api-orders-1234abcd",
          binding: "Orders",
          class_name: "Orders",
          script_name: "api",
        },
      ],
    });
  });

  test("deploy a dotted binding under a reserved alias the env view resolves", () => {
    const rows = [workflowRow("Model.DomainBackfill", { workflowName: "api-model-1234abcd" })];
    expect(refusalOf(rows, { script: "api", previousClasses: [] })).toBeUndefined();
    const [entry] = bindingConfig(rows, "api").workflows as Record<string, string>[];
    expect(entry).toMatchObject({
      name: "api-model-1234abcd",
      class_name: "Model.DomainBackfill",
      script_name: "api",
    });
    expect(entry!.binding).toMatch(/^__ORGANISM_WF_[0-9a-f]{12,}$/);
    // Deterministic, so an unchanged Worker keeps its Artifact.
    expect(bindingConfig(rows, "api")).toEqual(bindingConfig(rows, "api"));
    const aliases = bindingAliases(rows);
    expect(aliases).toEqual({ "Model.DomainBackfill": entry!.binding });
    const env = { plain: { GREETING: "hi" }, json: {}, secrets: {} };
    expect(envConfig(env, aliases)).toEqual({
      vars: {
        GREETING: "hi",
        __ORGANISM_ALIASES: JSON.stringify({ "Model.DomainBackfill": entry!.binding }),
      },
    });
    expect(needsWrapper(env, aliases)).toBe(true);
    expect(needsWrapper(env, bindingAliases([workflowRow("Orders")]))).toBe(false);
    expect(bindingAliases([workflowRow("Orders")])).toEqual({});
  });

  test("refuse a binding name in organism's reserved prefix", () => {
    expect(
      refusalOf([workflowRow("__ORGANISM_WF_mine")], { script: "api", previousClasses: [] }),
    ).toContain("starts with __ORGANISM_");
  });

  test("refuse one hosted by another Worker, pointing at RPC", () => {
    const refusal = refusalOf([workflowRow("Orders", { scriptName: "billing" })], {
      script: "api",
      previousClasses: [],
    });
    expect(refusal).toContain("Workflow binding Orders");
    expect(refusal).toContain("billing");
    expect(refusal).toContain("bindWorker");
  });
});

describe("the sweep over Workflows", () => {
  test("lets an Effect-native Worker export a Workflow", async () => {
    const { refusal } = await sweep(
      [
        worker("Api", { exports: { Orders: { kind: "workflow", make: () => undefined } } }),
        workflow("Orders"),
      ],
      { Api: [workflowRow("Orders")] },
    );
    expect(refusal).toBeUndefined();
  });

  for (const [prop, value] of [
    ["limits", { steps: 10 }],
    ["schedules", ["0 * * * *"]],
    ["jurisdiction", "eu"],
  ] as const) {
    test(`refuses \`${prop}\`, naming it`, async () => {
      const { refusal } = await sweep([worker("Api"), workflow("Orders", { [prop]: value })], {
        Api: [workflowRow("Orders")],
      });
      expect(refusal).toContain(`Workflow Orders: \`${prop}\` is not supported by an Organism`);
    });
  }

  test("ignores an empty schedule list", async () => {
    const { refusal } = await sweep([worker("Api"), workflow("Orders", { schedules: [] })], {
      Api: [workflowRow("Orders")],
    });
    expect(refusal).toBeUndefined();
  });

  test("refuses a binding whose scriptName names another Worker of the stack", async () => {
    const { refusal } = await sweep([worker("Api"), worker("Billing", { name: "billing" })], {
      Api: [workflowRow("Orders", { scriptName: "billing" })],
    });
    expect(refusal).toContain("Workflow binding Orders");
    expect(refusal).toContain("Billing");
  });

  test("warns when a deploy removes a Workflow its App's Worker hosted", async () => {
    const { refusal, warnings } = await sweep(
      [worker("Api")],
      {},
      {
        Api: {
          resourceType: "Cloudflare.Worker",
          fqn: "Api",
          logicalId: "Api",
          instanceId: "Api-instance",
          providerVersion: 0,
          status: "created",
          downstream: [],
          bindings: [],
          props: {},
          attr: { workerName: "api", organism: { app: "api", anchor: true } },
        },
        Orders: {
          resourceType: "Cloudflare.Workflow",
          fqn: "Orders",
          logicalId: "Orders",
          instanceId: "Orders-instance",
          providerVersion: 0,
          status: "created",
          downstream: [],
          bindings: [],
          props: {},
          attr: { workflowName: "api-orders-1234abcd", className: "Orders", scriptName: "api" },
        },
      },
    );
    expect(refusal).toBeUndefined();
    expect(warnings).toEqual([
      "Organism: Workflow Orders (api-orders-1234abcd) is removed from Worker Api: its instances error on their next activation, and their data stays in the App's Prefix",
    ]);
  });

  test("refuses a Workflow no Worker hosts", async () => {
    const { refusal } = await sweep([worker("Api"), workflow("Orders", { scriptName: undefined })]);
    expect(refusal).toContain("Workflow Orders: no Worker hosts it");
  });

  test("refuses a Workflow two Workers host, naming both", async () => {
    const { refusal } = await sweep(
      [worker("Api", { name: "api" }), worker("Billing", { name: "billing" }), workflow("Orders")],
      { Orders: [{ sid: "Billing", data: { scriptName: "billing" } }] },
    );
    expect(refusal).toContain("Workflow Orders is hosted by Workers Api and Billing");
  });

  test("refuses one Workflow bound twice in a Worker, naming both bindings", async () => {
    const { refusal } = await sweep([worker("Api"), workflow("Orders")], {
      Api: [
        workflowRow("Orders"),
        {
          sid: "Again",
          data: {
            bindings: [
              {
                type: "workflow",
                name: "Again",
                workflowName: "api-orders-1234abcd",
                className: "Orders",
              },
            ],
          },
        },
      ],
    });
    expect(refusal).toContain("Workflow api-orders-1234abcd is bound twice, as Orders and Again");
  });

  test("words the refusal of a Workflow found with Workflow.lookup", async () => {
    const found = resource({ Type: "Cloudflare.Workflow", id: "Found", Props: {} });
    const { refusal } = await sweep([worker("Api")], {
      Api: [
        workflowRow("Orders", {
          scriptName: new Output.PropExpr(Output.of(found as any), "scriptName"),
        }),
      ],
    });
    expect(refusal).toContain(
      "Workflow binding Orders binds a Workflow found with `Workflow.lookup`",
    );
    expect(refusal).toContain("`bindWorker`");
  });
});
