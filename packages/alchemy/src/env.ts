// A Worker's env values (ADR 0005), sorted the way Alchemy's stock Worker
// provider sorts them: `Redacted` values are Brokered secrets, strings are
// plain vars, and anything else is a `json` value. Secrets never reach the
// Artifact; `json` values ride as plain vars under a reserved prefix, which
// the Entry wrapper parses back.
import { createHash, createHmac } from "node:crypto";
import * as Redacted from "effect/Redacted";
import {
  type BindingRow,
  ENV_BINDING_TYPES,
  itemsOf,
  MAX_BINDING_NAME,
  UNRESOLVED,
} from "./bindings.ts";
import type { Built } from "./build.ts";
import { ALIASES_VAR, JSON_VAR_PREFIX, RESERVED_PREFIX, SECRET_NAMES_VAR } from "./runtime.ts";
import { SELF_URL } from "./url.ts";

/**
 * A Worker's env values, by kind.
 */
export type WorkerEnv = {
  /**
   * Plain string vars.
   */
  plain: Record<string, string>;
  /**
   * Structured values, deployed as JSON under {@link JSON_VAR_PREFIX}.
   */
  json: Record<string, unknown>;
  /**
   * Brokered secrets, which organismd stores and the Entry wrapper fetches.
   */
  secrets: Record<string, string>;
};

/**
 * The shape Alchemy's state gives a `Redacted` value it has read back.
 */
const isRedactedMarker = (value: unknown): value is { _tag: "Redacted"; value: unknown } =>
  typeof value === "object" &&
  value !== null &&
  (value as { _tag?: unknown })._tag === "Redacted" &&
  "value" in value;

const secretText = (value: unknown) => (typeof value === "string" ? value : JSON.stringify(value));

/**
 * Sorts one env value as the stock provider does: `Redacted` is a secret, a
 * string is a plain var, and anything else is `json`.
 */
const classify = (env: WorkerEnv, name: string, value: unknown) => {
  if (Redacted.isRedacted(value)) {
    env.secrets[name] = secretText(Redacted.value(value));
  } else if (isRedactedMarker(value)) {
    env.secrets[name] = secretText(value.value);
  } else if (typeof value === "string") {
    env.plain[name] = value;
  } else {
    env.json[name] = value;
  }
};

/**
 * The Worker's env values: the `plain_text`, `secret_text` and `json`
 * bindings its binding data records, then its `env` prop merged with the
 * `env` its bindings contribute, skipping any name a binding already has
 * (such as a resource bound through `env`). Each `Worker.URL` binding is a
 * plain var holding `selfUrl`. Values not resolved yet are left out.
 *
 * @param env - The Worker's `env` prop.
 * @param rows - The Worker's binding data.
 * @param selfUrl - The Worker's own URL (`url.ts`), or `undefined` when it
 *   isn't known.
 * @returns The env values by kind.
 */
export const workerEnv = (
  env: Record<string, unknown> | undefined,
  rows: readonly BindingRow[],
  selfUrl: string | undefined,
): WorkerEnv => {
  const result: WorkerEnv = { plain: {}, json: {}, secrets: {} };
  const named = new Set<string>();
  for (const item of itemsOf(rows)) {
    if (named.has(item.name)) {
      continue;
    }
    named.add(item.name);
    if (item.type === SELF_URL) {
      if (selfUrl !== undefined) {
        result.plain[item.name] = selfUrl;
      }
      continue;
    }
    if (!ENV_BINDING_TYPES.has(item.type)) {
      continue;
    }
    const value = item.type === "json" ? item.json : item.text;
    if (value === UNRESOLVED) {
      continue;
    }
    if (item.type === "secret_text") {
      result.secrets[item.name] = secretText(value);
    } else if (item.type === "plain_text") {
      result.plain[item.name] = String(value);
    } else {
      result.json[item.name] = value;
    }
  }
  const merged: Record<string, unknown> = { ...env };
  for (const row of rows) {
    Object.assign(merged, (row.data?.env as Record<string, unknown> | undefined) ?? {});
  }
  for (const [name, value] of Object.entries(merged)) {
    if (value === undefined || value === UNRESOLVED || named.has(name)) {
      continue;
    }
    classify(result, name, value);
  }
  return result;
};

/**
 * Why an Organism can't deploy the Worker's env values, or `undefined` when
 * it can.
 *
 * @param env - The Worker's env values.
 * @returns The first refusal, naming the value.
 */
export const envRefusal = (env: WorkerEnv): string | undefined => {
  const names = [...Object.keys(env.plain), ...Object.keys(env.json), ...Object.keys(env.secrets)];
  const reserved = names.find((name) => name.startsWith(RESERVED_PREFIX));
  if (reserved !== undefined) {
    return `env name ${reserved} starts with ${RESERVED_PREFIX}, which organism reserves for its own vars`;
  }
  // A json var's name is longer than the value's own, and must still be a
  // name celld accepts.
  const tooLong = Object.keys(env.json).find(
    (name) => `${JSON_VAR_PREFIX}${name}`.length > MAX_BINDING_NAME,
  );
  if (tooLong !== undefined) {
    return `json env value ${tooLong} has a name too long to deploy; use at most ${MAX_BINDING_NAME - JSON_VAR_PREFIX.length} characters`;
  }
  const unencodable = Object.entries(env.json).find(
    ([, value]) => JSON.stringify(value) === undefined,
  );
  if (unencodable !== undefined) {
    return `env value ${unencodable[0]} can't be encoded as JSON`;
  }
  return undefined;
};

/**
 * Whether the Worker needs the Entry wrapper: it has a secret or a `json`
 * value to put in `env`, or a binding deployed under an alias
 * (`bindingAliases` in `bindings.ts`).
 */
export const needsWrapper = (env: WorkerEnv, aliases: Record<string, string> = {}) =>
  Object.keys(env.secrets).length > 0 ||
  Object.keys(env.json).length > 0 ||
  Object.keys(aliases).length > 0;

/**
 * `record` with its keys sorted, so its JSON doesn't depend on their order.
 *
 * @param record - Any record.
 * @returns A copy whose keys are in `localeCompare` order.
 */
export const sortedByKey = <T>(record: Record<string, T>) =>
  Object.fromEntries(Object.entries(record).sort(([a], [b]) => a.localeCompare(b)));

/**
 * The celld `vars` for the Worker's env values: its plain vars, each `json`
 * value as JSON under {@link JSON_VAR_PREFIX}, the names of its secrets, and
 * its binding aliases under {@link ALIASES_VAR}. The secrets' values stay
 * out.
 *
 * @param env - The Worker's env values.
 * @param aliases - The Worker's binding aliases (`bindingAliases`).
 * @returns The config keys, empty when the Worker has no env values.
 */
export const envConfig = (
  env: WorkerEnv,
  aliases: Record<string, string> = {},
): Record<string, unknown> => {
  const vars: Record<string, string> = { ...env.plain };
  for (const [name, value] of Object.entries(env.json)) {
    vars[`${JSON_VAR_PREFIX}${name}`] = JSON.stringify(value);
  }
  const secrets = Object.keys(env.secrets).sort();
  if (secrets.length > 0) {
    vars[SECRET_NAMES_VAR] = JSON.stringify(secrets);
  }
  if (Object.keys(aliases).length > 0) {
    vars[ALIASES_VAR] = JSON.stringify(sortedByKey(aliases));
  }
  return Object.keys(vars).length === 0 ? {} : { vars: sortedByKey(vars) };
};

/**
 * A digest of a secret set, which changes whenever a name or value does.
 * Alchemy's state records it, so with `key`, the stack and stage's digest
 * key from organismd ({@link Client.digestKey}), it is an HMAC, which
 * reveals nothing about a low-entropy secret to anyone reading the state;
 * without one, a state organismd doesn't keep, it is a bare SHA-256.
 *
 * @param secrets - The secrets.
 * @param key - The digest key, hex, or `undefined` for none.
 * @returns A hex HMAC-SHA256 or SHA-256, or `undefined` for no secrets.
 */
export const secretsDigest = (
  secrets: Record<string, string>,
  key: string | undefined,
): string | undefined => {
  if (Object.keys(secrets).length === 0) {
    return undefined;
  }
  const hash =
    key === undefined ? createHash("sha256") : createHmac("sha256", Buffer.from(key, "hex"));
  return hash.update(JSON.stringify(sortedByKey(secrets))).digest("hex");
};

/**
 * The built Worker with its secrets folded into its digest, so changing a
 * secret updates the Worker even though its Artifact stays the same.
 *
 * @param built - A built Worker.
 * @param secrets - The Worker's secrets.
 * @param key - The digest key, as for {@link secretsDigest}.
 * @returns The Worker with its new digest.
 */
export const withSecrets = (
  built: Built,
  secrets: Record<string, string>,
  key: string | undefined,
): Built => {
  const digest = secretsDigest(secrets, key);
  return digest === undefined
    ? built
    : {
        ...built,
        digest: createHash("sha256").update(`${built.digest}:${digest}`).digest("hex"),
      };
};
