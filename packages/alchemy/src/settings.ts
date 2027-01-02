// Organism settings on a Worker: the optional `organism` key this package
// adds to Alchemy's `WorkerProps`, and so to every Website's props, which
// derive from them. Alchemy's own Cloudflare providers never read it. Its
// App-wide settings configure the App a Worker is a member of, and may be
// set on any member, as may its `tailscale.appTags`, the tags of the App's
// own machine on the tailnet; its `tailscale.tags` configure the Worker's own
// Tailscale Service.
import type * as Cloudflare from "@alchemy.run/cloudflare";
import { UNRESOLVED } from "./bindings.ts";
import type * as Client from "./client.ts";
import { inKeyOrder } from "./env.ts";
import type { OutboundDestination } from "./outbound.ts";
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
   * Whether deleting the App is refused, so a destroy can't take its data.
   * It guards against accidents: a deploy without it turns it off. App-wide,
   * as `memoryMb` is. Turned on only after the App's first Commit.
   */
  protect?: boolean | undefined;
  /**
   * Above this many MB of storage, status and the console warn; nothing is
   * blocked. App-wide, as `memoryMb` is.
   */
  storageWarnAtMb?: number | undefined;
  /**
   * The tailnet destinations the App's Workers may call; every other one is
   * refused. App-wide, as `memoryMb` is. Needs an Organism with
   * `tailscale.appMachines` on.
   */
  outbound?: OutboundDestination[] | undefined;
  /**
   * The Worker's own Tailscale Service, which it has unless `workersDev` is
   * off, and its App's machine. Refused on an Organism without Tailscale.
   */
  tailscale?:
    | {
        /**
         * The tags the Service carries, each `tag:name`, in place of the
         * daemon's default `serviceTags`.
         */
        tags?: string[] | undefined;
        /**
         * The tags of the App's own machine on the tailnet, each `tag:name`.
         * App-wide, as `memoryMb` is, in any order. Unset, the machine takes
         * its primary Worker's `tags`, else the daemon's default `appTags`.
         * Refused for an App without a machine.
         */
        appTags?: string[] | undefined;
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
export const OPTION_KEYS = [
  "memoryMb",
  "nodeEnv",
  "outbound",
  "protect",
  "recordRequests",
  "storageWarnAtMb",
  "tailscale",
] as const;

/**
 * The App-wide settings of an App, as its members set them.
 */
export type AppSettings = {
  memoryMb: number | undefined;
  nodeEnv: Record<string, string>;
  recordRequests: boolean | undefined;
  /** Part of every Commit, unlike the others. */
  outbound?: OutboundDestination[] | undefined;
  /** Never part of a create or Commit: sent on its own after the Commit. */
  protect?: boolean | undefined;
  /** Sent on its own too, as `protect` is. */
  storageWarnAtMb?: number | undefined;
};

const APP_WIDE = [
  "memoryMb",
  "nodeEnv",
  "outbound",
  "protect",
  "recordRequests",
  "storageWarnAtMb",
] as const;

/**
 * One member of an App with the settings it declares.
 */
export type Declaring = { id: string; options: OrganismWorkerOptions | undefined };

/**
 * Settings as they are compared, whatever the order of their keys, which
 * State doesn't keep.
 */
export const keyOf = (value: unknown) => JSON.stringify(inKeyOrder(value));

/**
 * A setting of `organism.tailscale`, which may itself not be resolved yet.
 */
const tailscaleSetting = (
  options: OrganismWorkerOptions | undefined,
  setting: "tags" | "appTags",
): unknown => {
  const tailscale = options?.tailscale as unknown;
  return typeof tailscale === "object" && tailscale !== null
    ? (tailscale as Record<string, unknown>)[setting]
    : undefined;
};

/**
 * Tags as they are compared: a set, whatever their order or, as Tailscale
 * ignores it, their case.
 */
const tagSet = (tags: unknown) =>
  Array.isArray(tags) && tags.every((tag) => typeof tag === "string")
    ? [...new Set(tags.map((tag) => tag.toLowerCase()))].sort()
    : tags;

/**
 * What the members of an App may set only to one value, and what of the
 * App it configures.
 */
const SHARED: readonly {
  setting: string;
  of: (options: OrganismWorkerOptions | undefined) => unknown;
  shares: string;
}[] = [
  ...APP_WIDE.map((setting) => ({
    setting,
    of: (options: OrganismWorkerOptions | undefined) => options?.[setting],
    shares: "Node",
  })),
  {
    setting: "tailscale.appTags",
    of: (options) => tagSet(tailscaleSetting(options, "appTags")),
    shares: "machine on the tailnet",
  },
];

/**
 * Whether `skip` says a value, or one of a list, is unknown yet.
 */
const skipped = (value: unknown, skip: (value: unknown) => boolean) =>
  skip(value) || (Array.isArray(value) && value.some(skip));

/**
 * Why the members can't share one App's settings, or `undefined` when they
 * can: two members may set one App-wide setting only to one value, and a
 * storage warning limit organismd would refuse is refused here, since its
 * PATCH comes only after the new code is live. A value `skip` says is unknown
 * yet is left out.
 */
export const appSettingsRefusal = (
  members: readonly Declaring[],
  skip: (value: unknown) => boolean = () => false,
): string | undefined => {
  for (const { id, options } of members) {
    const limit: unknown = options?.storageWarnAtMb;
    if (limit === undefined || skip(limit)) {
      continue;
    }
    if (!Number.isSafeInteger(limit) || (limit as number) <= 0) {
      return `Worker ${id}: \`organism.storageWarnAtMb\` must be a whole number of MB greater than 0`;
    }
  }
  for (const { setting, of, shares } of SHARED) {
    let first: { id: string; value: unknown } | undefined;
    for (const { id, options } of members) {
      const value = of(options);
      if (value === undefined || skipped(value, skip)) {
        continue;
      }
      if (first === undefined) {
        first = { id, value };
      } else if (keyOf(first.value) !== keyOf(value)) {
        return `Workers ${first.id} and ${id} set \`organism.${setting}\` to ${keyOf(first.value)} and ${keyOf(value)}, but the Workers of one App share its ${shares}; set it on one of them, or give both one value`;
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
    outbound: of("outbound"),
    protect: of("protect"),
    storageWarnAtMb: of("storageWarnAtMb"),
  };
};

/**
 * The tags the members set for their App's machine, if any.
 * {@link appSettingsRefusal} refuses members that disagree.
 */
export const appTagsOf = (members: readonly Declaring[]): string[] | undefined =>
  members.find(({ options }) => options?.tailscale?.appTags !== undefined)?.options?.tailscale
    ?.appTags;

/**
 * Why the App's machine can't take both the App's `tailscale.appTags` and
 * its primary Worker's own `tailscale.tags`, or `undefined` when it can: the
 * machine is that Worker's address, so they must be the same tags. A value
 * `skip` says is unknown yet is left out.
 *
 * @param members - The App's members.
 * @param primary - The logical ID of its primary Worker.
 */
export const primaryTagsRefusal = (
  members: readonly Declaring[],
  primary: string | undefined,
  skip: (value: unknown) => boolean = () => false,
): string | undefined => {
  const own = tagSet(tailscaleSetting(members.find(({ id }) => id === primary)?.options, "tags"));
  if (own === undefined || skipped(own, skip)) {
    return undefined;
  }
  for (const { id, options } of members) {
    const app = tagSet(tailscaleSetting(options, "appTags"));
    if (app !== undefined && !skipped(app, skip) && keyOf(app) !== keyOf(own)) {
      return `Worker ${id} sets \`organism.tailscale.appTags\` to ${keyOf(app)}, but ${primary}, the App's primary Worker, sets \`organism.tailscale.tags\` to ${keyOf(own)}, and the App's machine serves that Worker; set one of them, or give both the same tags`;
    }
  }
  return undefined;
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
 * Why `tags`, which `setting` holds, aren't a non-empty list of tags
 * organismd accepts. A value not resolved yet is skipped.
 */
const tagListRefusal = (setting: string, tags: unknown): string | undefined => {
  if (tags === undefined || tags === UNRESOLVED) {
    return undefined;
  }
  if (!Array.isArray(tags)) {
    return `\`${setting}\` must be a list of tags`;
  }
  if (tags.length === 0) {
    return `\`${setting}\` must name at least one tag`;
  }
  const bad = tags.find((tag) => tag !== UNRESOLVED && (typeof tag !== "string" || !TAG.test(tag)));
  return bad === undefined
    ? undefined
    : `\`${setting}\`: ${JSON.stringify(bad)} is not a tag; use the form tag:name`;
};

/**
 * Why a plan refuses the Worker's `organism.tailscale.tags` or `appTags`, or
 * `undefined` when it doesn't: each must be a non-empty list of tags
 * organismd accepts, and `tags` those of a Service the Worker has. A value
 * not resolved yet is skipped; whether the Organism runs Tailscale only
 * `GET /status` tells ({@link tagsRefusal}).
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
  const tags = tailscaleSetting(options, "tags");
  const refusal =
    tagListRefusal("organism.tailscale.tags", tags) ??
    tagListRefusal("organism.tailscale.appTags", tailscaleSetting(options, "appTags"));
  if (refusal !== undefined || tags === undefined || tags === UNRESOLVED) {
    return refusal;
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

/**
 * Why the Organism `status` describes can't apply the Worker's
 * `organism.tailscale.appTags`, or `undefined` when it may: whether the App
 * has a machine to carry them only organismd knows, which refuses the Commit
 * otherwise.
 */
export const appTagsRefusal = (
  tags: readonly string[] | undefined,
  status: Pick<Client.Status, "tailscale">,
): string | undefined => {
  if (tags === undefined) {
    return undefined;
  }
  if (status.tailscale?.enabled !== true) {
    return "`organism.tailscale.appTags` tags the App's own machine on the tailnet, and this Organism runs no Tailscale; remove them";
  }
  return status.tailscale.appMachines === undefined
    ? "`organism.tailscale.appTags` tags the App's own machine on the tailnet, which this organismd doesn't know; upgrade it, or remove them"
    : undefined;
};
