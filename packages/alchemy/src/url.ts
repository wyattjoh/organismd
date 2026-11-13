// A Worker's own URL, as Cloudflare's URL props give it on an Organism:
// `domain` names its public hostnames and `workersDev` its own Service. The
// URL is known before the build, so `Worker.URL` (Alchemy's `self_url`
// binding) is lowered into a plain var holding it, which a `VITE_`-prefixed
// key inlines into a client bundle as on Cloudflare.
import * as Cloudflare from "@alchemy.run/cloudflare";
import * as Effect from "effect/Effect";
import { type BindingRow, isSet, itemsOf, UNRESOLVED } from "./bindings.ts";
import type * as Client from "./client.ts";

/**
 * Whether the Worker has its own Service: Cloudflare's `workersDev`, on
 * unless set to `false` or `{ enabled: false }`.
 */
export const workersDevOf = (props: Pick<Cloudflare.WorkerProps, "workersDev">) =>
  typeof props.workersDev === "object"
    ? props.workersDev.enabled !== false
    : props.workersDev !== false;

/**
 * The Worker's public hostnames: Cloudflare's `domain` name, then its
 * aliases, each normalized as organismd normalizes it (lowercased, without a
 * trailing dot) and listed once.
 */
export const hostnamesOf = (domain: Cloudflare.WorkerProps["domain"]): string[] => {
  if (domain === undefined || domain === null) {
    return [];
  }
  const named = typeof domain === "string" ? [domain] : [domain.name, ...(domain.aliases ?? [])];
  return [...new Set(named.map((hostname) => hostname.toLowerCase().replace(/\.$/, "")))];
};

/**
 * A DNS name as organismd checks it: dot-separated labels of 1 to 63
 * letters, digits and inner hyphens, at most 253 characters in all, with an
 * optional trailing dot.
 */
const DNS_LABEL = /^[A-Za-z0-9](?:[A-Za-z0-9-]{0,61}[A-Za-z0-9])?$/;
const MAX_DNS_NAME = 253;

const isDnsName = (name: string) => {
  const bare = name.endsWith(".") ? name.slice(0, -1) : name;
  return bare.length <= MAX_DNS_NAME && bare.split(".").every((label) => DNS_LABEL.test(label));
};

/**
 * The keys of a Worker's `domain` an Organism can't honor: it serves each
 * hostname from its own Public endpoint, so there are no zones, redirect
 * rules or previews.
 */
const UNSUPPORTED_DOMAIN_KEYS = ["redirects", "zone", "zoneId", "zoneName"] as const;

/**
 * Why `hostname`, from the Worker prop `prop`, isn't a DNS name, or
 * `undefined` when it is or isn't known yet.
 */
const hostnameRefusal = (prop: string, hostname: unknown) =>
  hostname === UNRESOLVED || (typeof hostname === "string" && isDnsName(hostname))
    ? undefined
    : `\`${prop}\`: ${JSON.stringify(hostname)} is not a valid DNS name`;

/**
 * Why an Organism can't serve the Worker's `domain` as given, or `undefined`
 * when it can. Whether each hostname is one label under one of the
 * Organism's `public.domains` only `GET /status` tells
 * ({@link hostnamesRefusal}).
 *
 * @param domain - The Worker's `domain`, resolved as far as a plan allows.
 * @returns The refusal, naming the key or hostname.
 */
export const domainRefusal = (domain: unknown): string | undefined => {
  if (domain === UNRESOLVED || domain === undefined || domain === null) {
    return undefined;
  }
  if (typeof domain !== "object") {
    return hostnameRefusal("domain", domain);
  }
  const config = domain as Record<string, unknown>;
  const key =
    UNSUPPORTED_DOMAIN_KEYS.find((key) => isSet(config[key])) ??
    (config.previews === true ? "previews" : undefined);
  if (key !== undefined) {
    return `\`domain.${key}\` is not supported by an Organism`;
  }
  const aliases = config.aliases;
  return (
    hostnameRefusal("domain.name", config.name) ??
    (Array.isArray(aliases)
      ? aliases.map((alias) => hostnameRefusal("domain.aliases", alias)).find(Boolean)
      : undefined)
  );
};

/**
 * Why the Organism `status` describes can't serve `hostnames`, or
 * `undefined` when it can: each must be exactly one label under one of its
 * public domains, which their wildcard DNS records and certificates cover.
 */
export const hostnamesRefusal = (
  hostnames: readonly string[],
  status: Pick<Client.Status, "public">,
): string | undefined => {
  if (hostnames.length === 0) {
    return undefined;
  }
  const domains = status.public?.enabled === true ? status.public.domains : [];
  if (domains.length === 0) {
    return "`domain` needs the Organism's public endpoint, which it doesn't run; remove `domain` or configure organismd's `public` section";
  }
  // organismd's domains have at least two labels, so a hostname without a
  // dot, which this reads as its own parent, is under none of them.
  const outside = hostnames.find(
    (hostname) => !domains.includes(hostname.slice(hostname.indexOf(".") + 1)),
  );
  return outside === undefined
    ? undefined
    : `\`domain\`: ${outside} is not one label under a public domain of this Organism (${domains.join(", ")})`;
};

/**
 * The binding type Alchemy records for `Cloudflare.Worker.URL`, in `env` or
 * yielded by an Effect-native Worker.
 */
export const SELF_URL = "self_url";

/**
 * The names the Worker binds its own URL under (`Worker.URL`), in order.
 *
 * @param rows - The Worker's binding data.
 * @returns The binding names, empty when it binds none.
 */
export const selfUrlNames = (rows: readonly BindingRow[]) => [
  ...new Set(itemsOf(rows).flatMap((item) => (item.type === SELF_URL ? [item.name] : []))),
];

/**
 * The Worker's props without the Effects in its `env`: `Worker.URL` values
 * and resources (a bucket, another Worker), which its binding data carries
 * as bindings. Alchemy reads an Effect as a value the plan hasn't resolved.
 *
 * @param props - The Worker's props.
 * @returns The props, unchanged when their `env` holds no Effect.
 */
export const withoutEnvEffects = <P extends Pick<Cloudflare.WorkerProps, "env">>(props: P): P => {
  const env = props.env as Record<string, unknown> | undefined;
  if (env === undefined || !Object.values(env).some(Effect.isEffect)) {
    return props;
  }
  return {
    ...props,
    env: Object.fromEntries(Object.entries(env).filter(([, value]) => !Effect.isEffect(value))),
  };
};

/**
 * How a refusal names the Worker's `Worker.URL` bindings.
 *
 * @param names - The names it binds its own URL under ({@link selfUrlNames}).
 * @returns `` `Worker.URL` `` and the names, such as `` `Worker.URL` (PUBLIC_URL) ``.
 */
export const selfUrlLabel = (names: readonly string[]) => `\`Worker.URL\` (${names.join(", ")})`;

/**
 * Why the Worker's props give `Worker.URL` no URL of the Worker's own, or
 * `undefined` when they may: it needs a `domain` or its own Service.
 *
 * @param names - The names it binds its own URL under ({@link selfUrlNames}).
 * @param props - The Worker's `workersDev` and `domain`.
 * @returns The refusal, naming the bindings and the props to set.
 */
export const selfUrlPropsRefusal = (
  names: readonly string[],
  props: Pick<Cloudflare.WorkerProps, "workersDev" | "domain">,
): string | undefined =>
  // A `domain` still waiting on the plan counts as set.
  names.length === 0 || (props.domain !== undefined && props.domain !== null) || workersDevOf(props)
    ? undefined
    : `${selfUrlLabel(names)} needs a URL of the Worker's own; leave \`workersDev\` on or set a \`domain\``;

/**
 * The URL of the Worker's own Tailscale Service, as the Organism `status`
 * describes it: `https://<script>.<MagicDNS suffix>` when `workersDev` is on
 * and the Organism's tailnet node has reported its suffix, else none.
 *
 * @param props - The Worker's `workersDev`.
 * @param script - The Worker's script name, which names its Service.
 * @param status - The Organism's status.
 * @returns The URL, or `undefined` when the Worker has no Service URL.
 */
export const serviceUrlOf = (
  props: Pick<Cloudflare.WorkerProps, "workersDev">,
  script: string,
  status: Pick<Client.Status, "tailscale">,
): string | undefined => {
  const suffix = status.tailscale?.enabled === true ? status.tailscale.magicDnsSuffix : undefined;
  return workersDevOf(props) && typeof suffix === "string" && suffix !== ""
    ? `https://${script}.${suffix}`
    : undefined;
};

/**
 * The URL the Worker will be served at, as the Organism `status` describes
 * it: `https://<domain.name>`, else its own Tailscale Service's URL
 * ({@link serviceUrlOf}), else none.
 *
 * @param props - The Worker's `workersDev` and `domain`.
 * @param script - The Worker's script name, which names its Service.
 * @param status - The Organism's status.
 * @returns The URL, or `undefined` when the Worker has none of its own.
 */
export const selfUrlOf = (
  props: Pick<Cloudflare.WorkerProps, "workersDev" | "domain">,
  script: string,
  status: Pick<Client.Status, "tailscale">,
): string | undefined => {
  const [hostname] = hostnamesOf(props.domain);
  return hostname === undefined ? serviceUrlOf(props, script, status) : `https://${hostname}`;
};

/**
 * Why the Organism `status` describes can't give the Worker a URL of its
 * own for `Worker.URL`, or `undefined` when it can.
 *
 * @param names - The names it binds its own URL under ({@link selfUrlNames}).
 * @param props - The Worker's `workersDev` and `domain`.
 * @param status - The Organism's status.
 * @returns The refusal, naming the bindings and the props to set.
 */
export const selfUrlRefusal = (
  names: readonly string[],
  props: Pick<Cloudflare.WorkerProps, "workersDev" | "domain">,
  status: Pick<Client.Status, "tailscale">,
): string | undefined => {
  const refusal = selfUrlPropsRefusal(names, props);
  if (names.length === 0 || refusal !== undefined) {
    return refusal;
  }
  if (selfUrlOf(props, "", status) !== undefined) {
    return undefined;
  }
  return status.tailscale?.enabled === true
    ? `${selfUrlLabel(names)} needs the Worker's Tailscale Service URL, but the Organism's tailnet node hasn't reported its MagicDNS suffix yet; retry once it has joined, or set a \`domain\``
    : `${selfUrlLabel(names)} needs a URL of the Worker's own, and this Organism runs no Tailscale to give it a Service URL; set a \`domain\``;
};
