// Separates plain Artifact vars from native bindings sent only in Commit.
import { createHash, createHmac } from "node:crypto";
import { isResolved } from "alchemy/Diff";
import { isPlainData } from "alchemy/Util/data";
import * as Redacted from "effect/Redacted";
import { type BindingRow, ENV_BINDING_TYPES, type Item, itemsOf, UNRESOLVED } from "./bindings.ts";
import type { Built } from "./build.ts";
import type { NativeBinding } from "./client.ts";
import { RESERVED_PREFIX } from "./runtime.ts";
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
   * Structured values, bound as JSON.
   */
  json: Record<string, unknown>;
  /**
   * Secret text bindings.
   */
  secrets: Record<string, string>;
  keys?: Record<string, SecretKey>;
  keyRefusal?: string;
};

type SecretKey = Extract<NativeBinding, { type: "secret_key" }>;
const usage = (value: unknown): value is SecretKey["usages"][number] =>
  value === "encrypt" ||
  value === "decrypt" ||
  value === "sign" ||
  value === "verify" ||
  value === "deriveKey" ||
  value === "deriveBits" ||
  value === "wrapKey" ||
  value === "unwrapKey";

const keyObject = (value: unknown): value is Record<string, unknown> =>
  typeof value === "object" && value !== null && !Array.isArray(value) && isPlainData(value);

const addKey = (env: WorkerEnv, item: Item) => {
  const { name, format, algorithm, usages, keyBase64, keyJwk } = item;
  if (
    [format, algorithm, usages, keyBase64, keyJwk].some(
      (value) => value === UNRESOLVED || !isResolved(value),
    )
  ) {
    return;
  }
  const refuse = (reason: string) => {
    env.keyRefusal ??= `SecretKey binding ${name}: ${reason}`;
  };
  if (format !== "raw" && format !== "jwk") {
    return refuse("Organism supports only raw or JWK key material");
  }
  if (
    (!keyObject(algorithm) && typeof algorithm !== "string") ||
    !Array.isArray(usages) ||
    !usages.every(usage)
  ) {
    return refuse("invalid algorithm or key usages");
  }
  const base = { type: "secret_key" as const, algorithm, usages };
  const key =
    format === "raw" && typeof keyBase64 === "string" && keyJwk === undefined
      ? { ...base, keyBase64 }
      : format === "jwk" && keyObject(keyJwk) && keyBase64 === undefined
        ? { ...base, keyJwk }
        : undefined;
  if (key === undefined) {
    return refuse("key material does not match the declared format");
  }
  env.keys = { ...env.keys, [name]: key };
};

/**
 * The shape Alchemy's state gives a `Redacted` value it has read back.
 */
const isRedactedMarker = (value: unknown): value is { _tag: "Redacted"; value: unknown } =>
  typeof value === "object" &&
  value !== null &&
  (value as { _tag?: unknown })._tag === "Redacted" &&
  "value" in value;

const secretText = (value: unknown): string =>
  Redacted.isRedacted(value)
    ? secretText(Redacted.value(value))
    : isRedactedMarker(value)
      ? secretText(value.value)
      : typeof value === "string"
        ? value
        : JSON.stringify(value);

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
  const result: WorkerEnv = {
    plain: Object.create(null),
    json: Object.create(null),
    secrets: Object.create(null),
  };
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
    if (item.type === "secret_key") {
      addKey(result, item);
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
  const merged: Record<string, unknown> = Object.assign(Object.create(null), env);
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
  const unencodable = Object.entries(env.json).find(
    ([, value]) => JSON.stringify(value) === undefined,
  );
  if (unencodable !== undefined) {
    return `env value ${unencodable[0]} can't be encoded as JSON`;
  }
  return env.keyRefusal;
};

/**
 * `record` with its keys sorted, so its JSON doesn't depend on their order.
 *
 * @param record - Any record.
 * @returns A copy whose keys are in `localeCompare` order.
 */
export const sortedByKey = <T>(record: Record<string, T>) =>
  Object.fromEntries(Object.entries(record).sort(([a], [b]) => a.localeCompare(b)));

/**
 * Bindings or settings with the keys of every object sorted, at any depth:
 * State returns what a deploy recorded in no particular key order.
 *
 * @param value - A JSON value, or `undefined`.
 * @returns A copy to compare or digest.
 */
export const inKeyOrder = <T>(value: T): T =>
  value === undefined
    ? value
    : JSON.parse(
        JSON.stringify(value, (_, held) =>
          typeof held === "object" && held !== null && !Array.isArray(held)
            ? sortedByKey(held)
            : held,
        ),
      );

/**
 * Lower only plain vars into the content-addressed Artifact.
 *
 * @param env - The Worker's classified bindings.
 * @returns Artifact config for plain vars, or an empty object.
 */
export const envConfig = (env: WorkerEnv): Record<string, unknown> =>
  Object.keys(env.plain).length === 0 ? {} : { vars: sortedByKey(env.plain) };

/**
 * Extract the values the provider must carry separately on Commit.
 *
 * @param env - The Worker's classified bindings.
 * @returns The native values keyed by binding name.
 */
export const nativeBindings = (env: WorkerEnv): Record<string, NativeBinding> =>
  sortedByKey({
    ...env.keys,
    ...Object.fromEntries(
      Object.entries(env.secrets).map(([name, text]) => [name, { type: "secret_text", text }]),
    ),
    ...Object.fromEntries(
      Object.entries(env.json).map(([name, json]) => [name, { type: "json", json }]),
    ),
  });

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
  secrets: Record<string, unknown>,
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
  secrets: Record<string, NativeBinding>,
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
