// Organism settings on a Worker: the optional `organism` key this package
// adds to Alchemy's `WorkerProps`, and so to every Website's props, which
// derive from them. Alchemy's own Cloudflare providers never read it. Its
// App-wide settings configure the App a Worker is a member of, and may be
// set on any member; its `tailscale.tags` configure the Worker's own
// Tailscale Service.
import type * as Client from "./client.ts";

/**
 * The settings a Worker gives an Organism, ignored on Cloudflare.
 */
export type OrganismWorkerOptions = {
  /**
   * The memory limit of the App's Node, in MB. App-wide: any member may set
   * it, and two members setting different values is refused. Unset leaves
   * it to organismd.
   */
  memoryMb?: number;
  /**
   * The placement weight of the App's Node. App-wide, as `memoryMb` is.
   */
  placementWeight?: number;
  /**
   * Environment variables of the App's Node's celld process, not the
   * Worker's bindings. App-wide, as `memoryMb` is.
   */
  nodeEnv?: Record<string, string>;
  /**
   * The Worker's own Tailscale Service, which it has unless `workersDev` is
   * off. Refused on an Organism without Tailscale.
   */
  tailscale?: {
    /**
     * The tags the Service carries, each `tag:name`, in place of the
     * daemon's default `serviceTags`.
     */
    tags?: string[];
  };
};

declare module "alchemy/Cloudflare" {
  interface WorkerProps {
    /**
     * Settings for an Organism (`@wyattjoh/organism-alchemy`), ignored on
     * Cloudflare.
     */
    organism?: OrganismWorkerOptions;
  }
}

/**
 * The keys of {@link OrganismWorkerOptions}.
 */
export const OPTION_KEYS = ["memoryMb", "placementWeight", "nodeEnv", "tailscale"] as const;

/**
 * The App-wide settings of an App, as its members set them.
 */
export type AppSettings = {
  memoryMb: number | undefined;
  placementWeight: number | undefined;
  nodeEnv: Record<string, string>;
};

const APP_WIDE = ["memoryMb", "placementWeight", "nodeEnv"] as const;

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
      ? Object.fromEntries(Object.entries(value).sort(([a], [b]) => a.localeCompare(b)))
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
    placementWeight: of("placementWeight"),
    nodeEnv: of("nodeEnv") ?? {},
  };
};

/**
 * Whether the App's settings as organismd reports them in `view` differ from
 * `settings`.
 */
export const settingsChanged = (settings: AppSettings, view: Client.AppView) =>
  (view.memoryMb ?? undefined) !== settings.memoryMb ||
  (view.placementWeight ?? undefined) !== settings.placementWeight ||
  keyOf(view.env ?? {}) !== keyOf(settings.nodeEnv);

/**
 * The `PATCH /apps/{name}` body that applies `settings`, `null` clearing a
 * limit an earlier deploy set.
 */
export const settingsBody = (settings: AppSettings) => ({
  memoryMb: settings.memoryMb ?? null,
  placementWeight: settings.placementWeight ?? null,
  env: settings.nodeEnv,
});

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
