// The Entry wrapper's runtime (ADRs 0005 and 0018), bundled into every
// Worker. It runs inside celld, so it imports nothing.
//
// Every Worker's console output carries a tag naming its script (see
// `tagConsole`), installed before the Worker's own modules evaluate.
//
// For a Worker with Brokered secrets, `json` env values or aliased bindings, every `env` it
// sees (handler arguments, `this.env`, and the importable `env` of
// `cloudflare:workers`) is a view over celld's own: the reserved vars are
// hidden, each `json` var appears parsed under its own
// name, each binding deployed under a reserved alias (a dotted Workflow
// binding celld can't take) appears under its own name, and each secret
// appears once this isolate has fetched them. Every
// handler and Durable Object method waits for that fetch, which happens once
// per isolate, before it runs.
//
// A Worker of an App with more than one Worker that declares crons also
// exports a reserved named entrypoint the App's router fires them through.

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

/**
 * The var mapping each binding name celld can't take (such as Domain's
 * dotted `<Model>.DomainBackfill` Workflow binding) to the reserved name it
 * is deployed under, as a JSON object.
 */
export const ALIASES_VAR = `${RESERVED_PREFIX}ALIASES`;

/**
 * The prefix of the reserved name a Workflow binding celld can't take is
 * deployed under, followed by a short hash of its own name.
 */
export const WORKFLOW_ALIAS_PREFIX = `${RESERVED_PREFIX}WF_`;

/**
 * The console methods celld writes to its journal, the ones the tag covers.
 */
const CONSOLE_METHODS = ["debug", "error", "info", "log", "warn"] as const;

/**
 * The tag starting each line a Worker's `console` prints: `[organism:` and
 * the Worker's script name (celld's script-name rules: 1 to 63 bytes of
 * `[a-z0-9-]`, starting and ending with a letter or digit), then `] `. celld
 * puts `ERROR ` or `WARN ` ahead of it for `console.error` and
 * `console.warn`, so a line's message is `[ERROR |WARN ]<tag><text>`.
 *
 * @param script - The Worker's script name.
 * @returns The tag, its trailing space included.
 */
export const consoleTag = (script: string) => `[organism:${script}] `;

/**
 * One console argument as celld's console prints it: a string as it is, an
 * Error as its stack, anything else as JSON, else as a string.
 */
const formatted = (value: unknown): unknown => {
  if (typeof value === "string") {
    return value;
  }
  if (value instanceof Error) {
    return value.stack || `${value.name}: ${value.message}`;
  }
  try {
    return JSON.stringify(value);
  } catch {
    return String(value);
  }
};

/**
 * Patches `target`'s `debug`, `error`, `info`, `log` and `warn` so each line
 * they print starts with {@link consoleTag}, which lets organismd tell which
 * Worker printed it. The arguments are formatted as celld would, and each
 * line of the message (split on `\n` or `\r\n`) goes to the original method
 * as a call of its own, so every journal line carries both celld's level
 * prefix and the tag. Other methods are left as they are.
 *
 * @param target - The console to patch, `globalThis.console` in a Worker.
 * @param script - The Worker's script name.
 */
export const tagConsole = (target: Record<string, unknown>, script: string): void => {
  const tag = consoleTag(script);
  for (const method of CONSOLE_METHODS) {
    const original = target[method];
    if (typeof original !== "function") {
      continue;
    }
    target[method] = (...args: unknown[]) => {
      for (const line of args.map(formatted).join(" ").split(/\r?\n/)) {
        original.call(target, `${tag}${line}`);
      }
    };
  }
};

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
const loadSecrets = (raw: Env): Promise<void> => {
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
      "Organism: this Worker has Brokered secrets but no secret broker URL or App token; deploy it through `Organism.providers()`",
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

const parsed = new WeakMap<
  object,
  { names: Set<string>; json: Map<string, unknown>; aliases: Map<string, string> }
>();

/**
 * The secret names, parsed `json` values and binding aliases `raw`
 * carries, read once.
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
    const aliases = raw[ALIASES_VAR];
    found = {
      names: new Set(typeof names === "string" ? (JSON.parse(names) as string[]) : []),
      json,
      aliases: new Map(
        typeof aliases === "string"
          ? Object.entries(JSON.parse(aliases) as Record<string, string>)
          : [],
      ),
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
  // The reserved name an aliased binding is deployed under, if `key` is one.
  const aliased = (key: PropertyKey) =>
    typeof key === "string" ? overlay(raw).aliases.get(key) : undefined;
  const has = (key: PropertyKey) =>
    visible(key) &&
    (isSecret(key) ||
      overlay(raw).json.has(key as string) ||
      aliased(key) !== undefined ||
      key in raw);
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
    if (typeof key === "string" && json.has(key)) {
      return json.get(key);
    }
    const target = aliased(key);
    return target === undefined ? raw[key] : raw[target];
  };
  const keys = () => {
    const { names, json, aliases } = overlay(raw);
    return [
      ...new Set([
        ...Reflect.ownKeys(raw).filter(visible),
        ...json.keys(),
        ...names,
        ...aliases.keys(),
      ]),
    ];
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
        // Proxy the instance so each method waits for secrets first.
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
 * The named entrypoint each cron-declaring Worker of an App with more than
 * one Worker exports, through which the App's router fires its crons. celld
 * fires only the served script's crons, and a service binding's
 * `scheduled()` reaches only its own script, so the router calls this over
 * RPC instead. No Worker may export a name of its own like it.
 */
export const SCHEDULED_ENTRYPOINT = "__OrganismScheduled";

/**
 * One cron occurrence the router asks a Worker to run.
 */
export type ScheduledEvent = { cron: string; scheduledTime: number };

/**
 * How a Worker's `scheduled` handler ended for one occurrence: `error`
 * describes a failure, and `noRetry` says the handler called
 * `controller.noRetry()`. A function can't cross RPC, so the controller's
 * `noRetry` is reported back this way.
 */
export type ScheduledOutcome = { error?: string; noRetry: boolean };

/**
 * The {@link SCHEDULED_ENTRYPOINT} class for a Worker whose default export
 * is `handler` (an object of handlers or a `WorkerEntrypoint` class), built
 * on celld's `WorkerEntrypoint` as `Base`. Its `run` method runs the
 * handler's `scheduled` for one occurrence, with celld's `env` and this
 * call's `ctx`, and reports how it ended rather than throwing.
 *
 * @param Base - celld's `WorkerEntrypoint`.
 * @param handler - The Worker's (possibly wrapped) default export.
 * @returns The entrypoint class.
 */
export const scheduledEntrypoint = (Base: any, handler: any): any =>
  class extends Base {
    async run(event: ScheduledEvent): Promise<ScheduledOutcome> {
      let noRetry = false;
      const controller = {
        cron: event.cron,
        scheduledTime: event.scheduledTime,
        noRetry: () => {
          noRetry = true;
        },
      };
      try {
        if (typeof handler === "function") {
          await new handler(this.ctx, this.env).scheduled(controller);
        } else {
          await handler.scheduled.call(handler, controller, this.env, this.ctx);
        }
        return { noRetry };
      } catch (error) {
        console.error(`scheduled handler for cron ${JSON.stringify(event.cron)} failed:`, error);
        return {
          error: error instanceof Error ? (error.stack ?? error.message) : String(error),
          noRetry,
        };
      }
    }
  };

/**
 * A Workflow class whose instance is built only once this isolate's secrets
 * are fetched, with its `env` the view. celld builds an instance for each
 * run and calls only its `run`, and Alchemy's Workflow bridge starts building
 * the Worker in its constructor, where Config may read a secret, so the
 * constructor returns a stand-in whose `run` awaits the secrets, builds the
 * instance and runs it. The class keeps `Base` on its prototype chain, which
 * celld checks reaches `WorkflowEntrypoint`.
 *
 * @param Base - The user's (or Alchemy's bridged) `WorkflowEntrypoint` class.
 * @returns The wrapped class, or `Base` when it isn't a class.
 */
export const wrapWorkflow = (Base: any): any => {
  if (typeof Base !== "function") {
    return Base;
  }
  // A function, not a class: a derived class can't skip `super`.
  function Wrapped(this: unknown, ctx: unknown, env: Env) {
    const instance = loadSecrets(env).then(() =>
      Reflect.construct(Base, [ctx, envView(env)], Wrapped),
    );
    const standIn = Object.create(Wrapped.prototype);
    standIn.run = async (...args: unknown[]) => (await instance).run(...args);
    return standIn;
  }
  Object.setPrototypeOf(Wrapped, Base);
  Wrapped.prototype = Object.create(Base.prototype, {
    constructor: { value: Wrapped, writable: true, configurable: true },
  });
  Object.defineProperty(Wrapped, "name", { value: Base.name });
  return Wrapped;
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
      // Proxy the instance so each method waits for secrets first.
      return awaitingSecrets(this, env);
    }
  };
  Object.defineProperty(Wrapped, "name", { value: className });
  return Wrapped;
};
