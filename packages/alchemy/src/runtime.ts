// The Entry wrapper's runtime (ADR 0005), bundled into every Worker that has
// Brokered secrets or `json` env values. It runs inside celld, so it imports
// nothing.
//
// Every `env` a Worker sees (handler arguments, `this.env`, and the
// importable `env` of `cloudflare:workers`) is a view over celld's own: the
// reserved vars are hidden, each `json` var appears parsed under its own
// name, and each secret appears once this isolate has fetched them. Every
// handler and Durable Object method waits for that fetch, which happens once
// per isolate, before it runs.

/**
 * The prefix of every var organism adds to a Worker.
 */
export const RESERVED_PREFIX = "__ORGANISM_";

/**
 * The prefix of the var carrying one `json` value, followed by its name.
 */
export const JSON_VAR_PREFIX = `${RESERVED_PREFIX}JSON_`;

/**
 * The var listing the Worker's Brokered secret names, as a JSON array.
 */
export const SECRET_NAMES_VAR = `${RESERVED_PREFIX}SECRET_NAMES`;

/**
 * The var a Commit adds with the secret broker's URL for the App.
 */
export const SECRETS_URL_VAR = `${RESERVED_PREFIX}SECRETS_URL`;

/**
 * The var a Commit adds with the App token the Worker fetches its secrets
 * with.
 */
export const SECRETS_TOKEN_VAR = `${RESERVED_PREFIX}SECRETS_TOKEN`;

type Env = Record<PropertyKey, unknown>;

/**
 * This isolate's secrets once fetched.
 */
let secrets: Record<string, string> | undefined;
let fetching: Promise<void> | undefined;

/**
 * Fetches this App's secrets once per isolate. A failed fetch is retried by
 * the next event.
 *
 * @param raw - celld's `env`, which carries the broker's URL and token.
 * @returns A promise that settles once the secrets are cached.
 */
export const loadSecrets = (raw: Env): Promise<void> => {
  if (secrets !== undefined) {
    return Promise.resolve();
  }
  fetching ??= fetchSecrets(raw).then(
    (fetched) => {
      secrets = fetched;
    },
    (error) => {
      fetching = undefined;
      throw error;
    },
  );
  return fetching;
};

const fetchSecrets = async (raw: Env): Promise<Record<string, string>> => {
  if (secretNames(raw).size === 0) {
    return {};
  }
  const url = raw[SECRETS_URL_VAR];
  const token = raw[SECRETS_TOKEN_VAR];
  if (typeof url !== "string" || typeof token !== "string") {
    throw new Error(
      "Organism: this Worker has Brokered secrets but no secret broker URL or App token; deploy it through its Organism.App",
    );
  }
  const response = await fetch(url, { headers: { authorization: `Bearer ${token}` } });
  if (!response.ok) {
    throw new Error(
      `Organism: fetching this App's secrets from organismd failed with HTTP ${response.status}: ${await response.text()}`,
    );
  }
  const body = (await response.json()) as { secrets: Record<string, string> };
  return body.secrets;
};

const parsed = new WeakMap<object, { names: Set<string>; json: Map<string, unknown> }>();

/**
 * The secret names and parsed `json` values `raw` carries, read once.
 */
const overlay = (raw: Env) => {
  let found = parsed.get(raw);
  if (found === undefined) {
    const names = raw[SECRET_NAMES_VAR];
    const json = new Map<string, unknown>();
    for (const key of Reflect.ownKeys(raw)) {
      if (typeof key === "string" && key.startsWith(JSON_VAR_PREFIX)) {
        json.set(key.slice(JSON_VAR_PREFIX.length), JSON.parse(String(raw[key])));
      }
    }
    found = {
      names: new Set(typeof names === "string" ? (JSON.parse(names) as string[]) : []),
      json,
    };
    parsed.set(raw, found);
  }
  return found;
};

const secretNames = (raw: Env) => overlay(raw).names;

/**
 * Whether a view is lent to a Durable Object constructor that is still
 * running, and which class it is.
 */
type Guard = { constructing: string | undefined };

const views = new WeakMap<object, Env>();

/**
 * The `env` a Worker sees over celld's `raw` one. A view with a `guard`
 * refuses secret reads while its Durable Object constructor runs.
 *
 * @param raw - celld's `env`.
 * @param guard - The constructor guard, for a Durable Object's view.
 * @returns The view.
 */
export const envView = (raw: Env, guard?: Guard): Env => {
  if (raw === null || typeof raw !== "object") {
    return raw;
  }
  if (guard === undefined) {
    const existing = views.get(raw);
    if (existing !== undefined) {
      return existing;
    }
  }
  const visible = (key: PropertyKey) =>
    !(typeof key === "string" && key.startsWith(RESERVED_PREFIX));
  const isSecret = (key: PropertyKey) => typeof key === "string" && overlay(raw).names.has(key);
  const has = (key: PropertyKey) =>
    visible(key) && (isSecret(key) || overlay(raw).json.has(key as string) || key in raw);
  const read = (key: PropertyKey): unknown => {
    if (!visible(key)) {
      return undefined;
    }
    if (isSecret(key)) {
      const name = key as string;
      if (guard?.constructing !== undefined) {
        throw new Error(
          `Organism: the constructor of Durable Object ${guard.constructing} read the secret ${name}, but a Durable Object constructor runs before its secrets are fetched. Read env.${name} in a method (or inside ctx.blockConcurrencyWhile) instead.`,
        );
      }
      if (secrets === undefined) {
        throw new Error(
          `Organism: the secret ${name} was read before this isolate fetched its secrets; read it inside a handler or Durable Object method, not at module scope.`,
        );
      }
      return secrets[name];
    }
    const { json } = overlay(raw);
    return typeof key === "string" && json.has(key) ? json.get(key) : raw[key];
  };
  const keys = () => {
    const { names, json } = overlay(raw);
    return [...new Set([...Reflect.ownKeys(raw).filter(visible), ...json.keys(), ...names])];
  };
  const view = new Proxy({} as Env, {
    get: (_, key) => read(key),
    has: (_, key) => has(key),
    set: (_, key, value) => Reflect.set(raw, key, value),
    deleteProperty: (_, key) => Reflect.deleteProperty(raw, key),
    ownKeys: () => keys(),
    // Listing a secret's name never reads it; reading it is what may fail.
    getOwnPropertyDescriptor: (_, key) =>
      !has(key)
        ? undefined
        : isSecret(key)
          ? { get: () => read(key), enumerable: true, configurable: true }
          : { value: read(key), writable: true, enumerable: true, configurable: true },
  });
  if (guard === undefined) {
    views.set(raw, view);
  }
  return view;
};

/**
 * `target` with every method made to wait for this isolate's secrets. The
 * method runs against `target` itself, so its own calls stay direct.
 */
const awaitingSecrets = <T extends object>(target: T, raw: Env): T =>
  new Proxy(target, {
    get: (object, key) => {
      const value = Reflect.get(object, key);
      if (
        typeof key !== "string" ||
        typeof value !== "function" ||
        key === "constructor" ||
        key === "then"
      ) {
        return value;
      }
      return async (...args: unknown[]) => {
        await loadSecrets(raw);
        return value.apply(object, args);
      };
    },
  });

/**
 * A Worker's default export with `env` replaced by its view and every
 * handler waiting for this isolate's secrets: an object of handlers, or a
 * `WorkerEntrypoint` class.
 *
 * @param handler - The user's default export.
 * @returns The wrapped export.
 */
export const wrapWorker = (handler: any): any => {
  if (typeof handler === "function") {
    return class extends handler {
      constructor(ctx: unknown, env: Env) {
        super(ctx, envView(env));
        // biome-ignore lint/correctness/noConstructorReturn: the instance is proxied so each method first awaits the secrets.
        return awaitingSecrets(this, env);
      }
    };
  }
  if (handler === null || typeof handler !== "object") {
    return handler;
  }
  const wrapped: Record<string, unknown> = {};
  for (const key of Object.keys(handler)) {
    const value = handler[key];
    wrapped[key] =
      typeof value === "function"
        ? async (input: unknown, env: Env, ...rest: unknown[]) => {
            await loadSecrets(env);
            return value.call(handler, input, envView(env), ...rest);
          }
        : value;
  }
  return wrapped;
};

/**
 * celld's Durable Object state with `blockConcurrencyWhile` waiting for this
 * isolate's secrets first, so work a constructor defers there can read them.
 */
const stateAwaitingSecrets = (state: any, raw: Env) =>
  state === null || typeof state !== "object"
    ? state
    : new Proxy(state, {
        get: (target, key) => {
          const value = Reflect.get(target, key);
          if (key === "blockConcurrencyWhile" && typeof value === "function") {
            return (callback: () => unknown) =>
              value.call(target, () => loadSecrets(raw).then(callback));
          }
          return typeof value === "function" ? value.bind(target) : value;
        },
      });

/**
 * A Durable Object class whose `env` is its view and whose every method waits
 * for this isolate's secrets. Reading a secret in its constructor fails with
 * an error explaining where to read it instead.
 *
 * @param Base - The user's (or Alchemy's bridged) class.
 * @param className - The class's exported name.
 * @returns The wrapped class, or `Base` when it isn't a class.
 */
export const wrapDurableObject = (Base: any, className: string): any => {
  if (typeof Base !== "function") {
    return Base;
  }
  const Wrapped = class extends Base {
    constructor(state: unknown, env: Env) {
      const guard: Guard = { constructing: className };
      super(stateAwaitingSecrets(state, env), envView(env, guard));
      guard.constructing = undefined;
      // biome-ignore lint/correctness/noConstructorReturn: the instance is proxied so each method first awaits the secrets.
      return awaitingSecrets(this, env);
    }
  };
  Object.defineProperty(Wrapped, "name", { value: className });
  return Wrapped;
};
