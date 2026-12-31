// Organism settings on a Worker: the optional `organism` key this package
// adds to Alchemy's `WorkerProps`, and so to every Website's props, which
// derive from them. Alchemy's own Cloudflare providers never read it. Its
// App-wide settings configure the App a Worker is a member of, and may be
// set on any member; its `tailscale.tags` configure the Worker's own
// Tailscale Service.
import type * as Cloudflare from "@alchemy.run/cloudflare";
import { UNRESOLVED } from "./bindings.ts";
import type * as Client from "./client.ts";
import { sortedByKey } from "./env.ts";
import { workersDevOf } from "./url.ts";

/**
 * The settings a Worker gives an Organism, ignored on Cloudflare.
 */
export type OrganismWorkerOptions = {
  /**
   * The memory limit of the App's Node, in MB. App-wide: any member may set
   * it, and two members setting different values is refused. Unset leaves
   * it to organismd.
   */
  memoryMb?: number | undefined;
  /**
   * Environment variables of the App's Node's workerd process, not the
   * Worker's bindings. App-wide, as `memoryMb` is.
   */
  nodeEnv?: Record<string, string> | undefined;
  /**
   * Whether organismd records the App's requests, on unless `false`.
   * Recording costs an App some memory and throughput. App-wide, as
   * `memoryMb` is.
   */
  recordRequests?: boolean | undefined;
  /**
   * The Worker's own Tailscale Service, which it has unless `workersDev` is
   * off. Refused on an Organism without Tailscale.
   */
  tailscale?:
    | {
        /**
         * The tags the Service carries, each `tag:name`, in place of the
         * daemon's default `serviceTags`.
         */
        tags?: string[] | undefined;
      }
    | undefined;
};

declare module "@alchemy.run/cloudflare" {
  interface WorkerProps {
    /**
     * Settings for an Organism (`@wyattjoh/organism-alchemy`), ignored on
     * Cloudflare.
     */
    organism?: OrganismWorkerOptions | undefined;
  }
}

/**
 * The keys of {@link OrganismWorkerOptions}.
 */
export const OPTION_KEYS = ["memoryMb", "nodeEnv", "recordRequests", "tailscale"] as const;

/**
 * The App-wide settings of an App, as its members set them.
 */
export type AppSettings = {
  memoryMb: number | undefined;
  nodeEnv: Record<string, string>;
  recordRequests: boolean | undefined;
};

const APP_WIDE = ["memoryMb", "nodeEnv", "recordRequests"] as const;

/**
 * One member of an App with the settings it declares.
 */
export type Declaring = { id: string; options: OrganismWorkerOptions | undefined };

/**
 * A setting's value as two members are compared on it: `nodeEnv` whatever
 * its keys' order.
 */
const keyOf = (value: unknown) =>
  JSON.stringify(
    typeof value === "object" && value !== null && !Array.isArray(value)
      ? sortedByKey(value as Record<string, unknown>)
      : value,
  );

/**
 * Why the members can't share one App's settings, or `undefined` when they
 * can: two members may set one App-wide setting only to one value. A value
 * `skip` says is unknown yet is left out.
 */
export const appSettingsRefusal = (
  members: readonly Declaring[],
  skip: (value: unknown) => boolean = () => false,
): string | undefined => {
  for (const setting of APP_WIDE) {
    let first: { id: string; value: unknown } | undefined;
    for (const { id, options } of members) {
      const value = options?.[setting];
      if (value === undefined || skip(value)) {
        continue;
      }
      if (first === undefined) {
        first = { id, value };
      } else if (keyOf(first.value) !== keyOf(value)) {
        return `Workers ${first.id} and ${id} set \`organism.${setting}\` to ${keyOf(first.value)} and ${keyOf(value)}, but the Workers of one App share its Node; set it on one of them, or give both one value`;
      }
    }
  }
  return undefined;
};

/**
 * The App's settings: each App-wide setting from whichever member sets it,
 * else left to organismd. {@link appSettingsRefusal} refuses members that
 * disagree.
 */
export const appSettingsOf = (members: readonly Declaring[]): AppSettings => {
  const of = <K extends (typeof APP_WIDE)[number]>(setting: K) =>
    members.find(({ options }) => options?.[setting] !== undefined)?.options?.[setting];
  return {
    memoryMb: of("memoryMb"),
    nodeEnv: of("nodeEnv") ?? {},
    recordRequests: of("recordRequests"),
  };
};

/**
 * The App settings changed by this deploy.
 */
export type SettingsChange = Client.CommitSettings;

/**
 * Returns the changed fields to send, or undefined when no settings changed.
 * A missing desired limit clears a previously set one; a missing env clears
 * a previously nonempty map, and a missing `recordRequests` turns recording
 * back on. Do not send fields already at their desired value, so an organismd
 * without `recordRequests` is never sent it unless a deploy turns it off.
 */
export const settingsChange = (
  settings: AppSettings,
  view: Client.AppView,
): SettingsChange | undefined => {
  const changed: SettingsChange = {};
  if ((view.memoryMb ?? undefined) !== settings.memoryMb) {
    changed.memoryMb = settings.memoryMb ?? null;
  }
  const recordRequests = settings.recordRequests ?? true;
  if ((view.recordRequests ?? true) !== recordRequests) {
    changed.recordRequests = recordRequests;
  }
  if (keyOf(view.env ?? {}) !== keyOf(settings.nodeEnv)) {
    changed.env = settings.nodeEnv;
  }
  return Object.keys(changed).length === 0 ? undefined : changed;
};

/**
 * Tailscale's tag form, as organismd checks it: `tag:`, a letter, then
 * letters, digits and hyphens.
 */
const TAG = /^tag:[A-Za-z][A-Za-z0-9-]*$/;

/**
 * Why a plan refuses the Worker's `organism.tailscale.tags`, or `undefined`
 * when it doesn't: they must be a non-empty list of tags organismd accepts,
 * of a Service the Worker has. A value not resolved yet is skipped; whether
 * the Organism runs Tailscale only `GET /status` tells ({@link tagsRefusal}).
 *
 * @param options - The Worker's `organism` settings, resolved as far as a
 *   plan allows.
 * @param props - The Worker's `workersDev`.
 * @returns The refusal, naming the tag or the prop.
 */
export const tagsPropsRefusal = (
  options: OrganismWorkerOptions,
  props: Pick<Cloudflare.WorkerProps, "workersDev">,
): string | undefined => {
  const tailscale = options.tailscale as unknown;
  const tags =
    typeof tailscale === "object" && tailscale !== null
      ? (tailscale as { tags?: unknown }).tags
      : undefined;
  if (tags === undefined || tags === UNRESOLVED) {
    return undefined;
  }
  if (!Array.isArray(tags)) {
    return `\`organism.tailscale.tags\` must be a list of tags`;
  }
  if (tags.length === 0) {
    return `\`organism.tailscale.tags\` must name at least one tag`;
  }
  const bad = tags.find((tag) => tag !== UNRESOLVED && (typeof tag !== "string" || !TAG.test(tag)));
  if (bad !== undefined) {
    return `\`organism.tailscale.tags\`: ${JSON.stringify(bad)} is not a tag; use the form tag:name`;
  }
  return (props.workersDev as unknown) !== UNRESOLVED && !workersDevOf(props)
    ? "`organism.tailscale.tags` tags the Worker's own Tailscale Service, which `workersDev: false` leaves it without"
    : undefined;
};

/**
 * Why the Organism `status` describes can't apply the Worker's
 * `organism.tailscale.tags`, or `undefined` when it can.
 */
export const tagsRefusal = (
  tags: readonly string[] | undefined,
  status: Pick<Client.Status, "tailscale">,
): string | undefined =>
  tags === undefined || status.tailscale?.enabled === true
    ? undefined
    : "`organism.tailscale.tags` tags the Worker's own Tailscale Service, and this Organism runs no Tailscale; remove them";
