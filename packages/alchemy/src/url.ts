// A Worker's own URL, as Cloudflare's URL props give it on an Organism:
// `domain` names its public hostnames and `workersDev` its own Service. The
// URL is known before the build, so `Worker.URL` (Alchemy's `self_url`
// binding) is lowered into a plain var holding it, which a `VITE_`-prefixed
// key inlines into a client bundle as on Cloudflare.
import * as Cloudflare from "alchemy/Cloudflare";
import * as Effect from "effect/Effect";
import { type BindingRow, itemsOf } from "./bindings.ts";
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

const named = (names: readonly string[]) => `\`Worker.URL\` (${names.join(", ")})`;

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
    : `${named(names)} needs a URL of the Worker's own; leave \`workersDev\` on or set a \`domain\``;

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
    ? `${named(names)} needs the Worker's Tailscale Service URL, but the Organism's tailnet node hasn't reported its MagicDNS suffix yet; retry once it has joined, or set a \`domain\``
    : `${named(names)} needs a URL of the Worker's own, and this Organism runs no Tailscale to give it a Service URL; set a \`domain\``;
};
