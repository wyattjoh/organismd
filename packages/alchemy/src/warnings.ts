// Plan warnings: what an Organism deploys but doesn't honor, said without
// refusing. Every Organism provider's `read` and `diff` sweeps the whole
// stack (`checks.ts`), so one warning would print once per resource; each is
// logged once per command, which is one process.
import * as Effect from "effect/Effect";

const logged = new Set<string>();

/**
 * Logs `message` as a plan warning, prefixed `Organism: `, the first time
 * this command logs it, and does nothing after that.
 *
 * @param message - The warning, naming the resource it is about.
 */
export const planWarning = (message: string) =>
  Effect.suspend(() => {
    if (logged.has(message)) {
      return Effect.void;
    }
    logged.add(message);
    return Effect.logWarning(`Organism: ${message}`);
  });

/**
 * The warning that `label` sets `props`, which have no effect on an
 * Organism, or `undefined` when `props` is empty.
 *
 * @param label - The resource, as `<kind> <name>`.
 * @param props - The props it sets, in the order to name them.
 */
export const ignoredPropsWarning = (label: string, props: readonly string[]) =>
  props.length === 0
    ? undefined
    : `${label} sets ${props.map((prop) => `\`${prop}\``).join(", ")}, which ${props.length === 1 ? "has" : "have"} no effect on an Organism`;
