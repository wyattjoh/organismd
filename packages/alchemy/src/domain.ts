// Domain's backfill on an Organism. `@alchemy.run/domain` declares a
// `Cloudflare.Domain.Backfill` resource on every deploy of a model hosted on
// Durable Objects, which on Cloudflare starts the runs of new views and
// projections through the model's backfill Workflow and waits for them. An
// Organism has no Workflows API to drive that from the deploy, so its
// provider reports the backfill complete at once and the plan says so: the
// model's first call in each isolate starts the runs instead, and `atLeast`
// reads wait for them (ADR 0021). The resource and Domain's provider
// collection tag are declared here by their keys, so this package needs
// `@alchemy.run/domain` only when a stack uses it.
import * as Provider from "alchemy/Provider";
import { Resource } from "alchemy/Resource";
import * as Effect from "effect/Effect";
import { type Declared, recordedRowsOf } from "./graph.ts";

/**
 * The resource type of Domain's backfill.
 */
export const BACKFILL_TYPE = "Cloudflare.Domain.Backfill";

/**
 * Domain's backfill props, as `@alchemy.run/domain/Cloudflare` declares them.
 */
export type BackfillProps = {
  scriptName: string;
  workflowName: string;
  targets: string[];
  plans?: Record<string, { sources?: string[]; singleSource: boolean }>;
  timeoutSeconds?: number;
};

/**
 * Domain's backfill attributes.
 */
export type BackfillAttrs = {
  accountId: string;
  workflowName: string;
  instanceId: string;
  targets: string[];
  status: string;
};

/**
 * Domain's `Cloudflare.Domain.Backfill` resource, declared by its type.
 */
export interface Backfill extends Resource<typeof BACKFILL_TYPE, BackfillProps, BackfillAttrs> {}

export const Backfill = Resource<Backfill>(BACKFILL_TYPE);

/**
 * Domain's provider collection tag (`DomainCloudflare.Providers`), declared
 * by its key, which a Worker built with `DomainCloudflare.layerDurableObjects()`
 * requires of its stack.
 */
export class DomainProviders extends Provider.ProviderCollection<DomainProviders>()(
  "Domain.Cloudflare",
) {}

/**
 * Where Domain's own backfill provider lives, imported only in local mode,
 * where a stack using Domain has it installed. A variable, so type-checking
 * this package never needs it.
 */
export const DOMAIN_BACKFILL_MODULE: string = "@alchemy.run/domain/Cloudflare/Backfill";

/**
 * The plan warning for the Domain backfill `label`.
 */
export const backfillWarning = (label: string) =>
  `Domain backfill ${label} does not wait on an Organism: the views and projections it adds catch up on their first call, so plain reads right after this deploy may miss history; \`atLeast\` reads wait for it`;

/**
 * The plan warnings for the stack's Domain backfills that this deploy gives
 * new targets (every one, on a first deploy): an Organism doesn't wait for
 * them. A backfill whose targets the state records unchanged has nothing to
 * catch up.
 *
 * @param stack - The stack, with the name and stage its state is kept under.
 * @returns The warnings, in declaration order.
 */
export const backfillWarnings = Effect.fn(function* (
  stack: Declared & { name: string; stage: string },
) {
  const backfills = Object.values(stack.resources).filter(
    (resource) => resource.Type === BACKFILL_TYPE,
  );
  if (backfills.length === 0) {
    return [];
  }
  const recorded = new Map(
    (yield* recordedRowsOf(stack))
      .filter((row) => row.resourceType === BACKFILL_TYPE && row.status !== "deleting")
      .map((row) => [row.fqn, (row.attr as Partial<BackfillAttrs> | undefined)?.targets] as const),
  );
  return backfills.flatMap((resource) => {
    const targets = (resource.Props as Partial<BackfillProps> | undefined)?.targets;
    const before = recorded.get(resource.FQN);
    return Array.isArray(targets) && Array.isArray(before) && sameTargets(targets, before)
      ? []
      : [backfillWarning(resource.LogicalId)];
  });
});

/**
 * Whether two target lists hold the same targets, in any order.
 */
export const sameTargets = (a: readonly unknown[], b: readonly unknown[]) =>
  [...a].map(String).sort().join("|") === [...b].map(String).sort().join("|");
