// The Organism Worker build (ADR 0004): one JavaScript module plus wasm. The
// Worker's source builds through Alchemy's own SourceProvider
// (`Cloudflare.Workers.resolveSource`), with organism's rolldown plugins
// merged into its `build` options, and a thin second pass wraps that output
// in a generated entry for the Entry wrapper, the celld fixes and the
// reserved scheduled entrypoint. A Website's source (Vite, or a `source`
// provider such as Astro's) builds server output of several files, so its
// second pass is a full one: it collapses them into one module and applies
// the env view and the reserved-export check there. A Worker with no server
// output serves only its static assets.

import { createHash } from "node:crypto";
import { mkdirSync, realpathSync, rmSync, writeFileSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { NodeServices } from "@effect/platform-node";
import * as Artifacts from "alchemy/Artifacts";
import * as Bundle from "alchemy/Bundle";
import * as Cloudflare from "@alchemy.run/cloudflare";
import * as Data from "effect/Data";
import * as Effect from "effect/Effect";
import type * as rolldown from "rolldown";
import type { Artifact, AssetEntry } from "./client.ts";
import { type D1Migrations, withMigrations } from "./d1.ts";
import { isScriptName } from "./name.ts";
import { SCHEDULED_ENTRYPOINT } from "./runtime.ts";

/**
 * A Worker that can't be built into a single module celld deploys.
 */
export class WorkerBuildError extends Data.TaggedError("WorkerBuildError")<{
  readonly message: string;
}> {}

/**
 * What the build needs to know about one Worker.
 */
export type BuildInput = {
  /**
   * The Worker's fully qualified name, which keys its build directory.
   */
  fqn: string;
  /**
   * The Worker's script name, which tags every line its console prints
   * (ADR 0018).
   */
  script: string;
  /**
   * The user's entry module: a path relative to the working directory, or a
   * `file:` URL. A Website has none; its source names the entry.
   */
  main: string | undefined;
  /**
   * A Vite Website's `vite` options, built through Alchemy's Vite source.
   */
  vite?: ViteOptions | undefined;
  /**
   * A Website's `source` descriptor, such as Astro's, built through the
   * source provider it names.
   */
  source?: SourceOptions | undefined;
  /**
   * The env a Website's source sees at build time, which inlines its public
   * values (Vite's `VITE_`, Astro's `PUBLIC_`) into the client bundle, each
   * `Worker.URL` already its URL.
   */
  env?: Record<string, unknown> | undefined;
  /**
   * `true` for an ordinary module Worker, `false` for an Effect-native one.
   */
  external: boolean;
  /**
   * The Durable Object classes an ordinary Worker exports. An Effect-native
   * Worker's are the classes Alchemy's entry exports for its `exports`.
   */
  durableObjects: string[];
  /**
   * The `WorkflowEntrypoint` classes the Worker's Workflow bindings name,
   * which the Entry wrapper builds once the secrets are fetched
   * (`wrapWorkflow`) rather than wrapping as Durable Objects.
   */
  workflows?: readonly string[] | undefined;
  /**
   * An Effect-native Worker's `exports` (Durable Object classes, SQL
   * migrations), from which Alchemy generates its entry. Optional, since an
   * ordinary Worker has none.
   */
  exports?: Cloudflare.WorkerProps["exports"] | undefined;
  /**
   * Whether to wrap the Worker's exports and `env` in the Entry wrapper's
   * env view, which it needs for Brokered secrets and `json` env values
   * (ADR 0005). Every Worker gets the generated entry and its console tag
   * either way (ADR 0018).
   */
  wrap: boolean;
  compatibility: { date: string; flags: string[] };
  /**
   * Whether the Worker serves its static assets ahead of its code itself:
   * one with assets in a routed App, which the router reaches by service
   * binding, where celld serves no assets.
   */
  assetsFirst?: boolean | undefined;
  /**
   * Whether the Worker's `assets` config runs its code ahead of its assets
   * (`runWorkerFirst`), which a Worker serving only assets can't.
   */
  runWorkerFirst?: boolean | undefined;
  /**
   * Cron triggers, deployed as celld's `triggers.crons`.
   */
  crons: string[];
  /**
   * Whether the Worker's crons fire through its App's router rather than
   * celld: it then exports the Entry wrapper's reserved scheduled
   * entrypoint, which the router calls, and declares no `triggers.crons`
   * of its own, since celld fires only the router's.
   */
  scheduled: boolean;
  stack: { name: string; stage: string };
  /**
   * The Worker's rolldown output overrides (`build.output`).
   */
  output: rolldown.OutputOptions | undefined;
  /**
   * The Worker's `build` options (rolldown input overrides and Alchemy's
   * bundle options), merged with organism's own; their `output` is read
   * from {@link BuildInput.output}. Optional, since most Workers set none.
   */
  build?: WorkerBuildOptions | undefined;
};

/**
 * A built Worker: the Artifact to stage and a digest of its content.
 */
export type Built = {
  artifact: Artifact;
  /**
   * A SHA-256 over the Artifact, which changes whenever the code or its
   * config does.
   */
  digest: string;
  /**
   * The directory of the client assets the Worker's source built, for a
   * source that owns its assets, such as Vite.
   */
  assets?: string | undefined;
  /**
   * The asset settings that source gave its build: what the build itself
   * derives (such as a client-only Foldkit app's SPA fallback) under the
   * resource's own `assets`. Its `headers` and `redirects` are left out,
   * since the asset walk reads `_headers` and `_redirects` itself.
   */
  assetsConfig?: Record<string, unknown> | undefined;
  /**
   * The digest {@link withSource} gave a Worker whose source's input decides
   * its module and assets, which its digest covers in their place.
   */
  source?: string | undefined;
};

/**
 * The compatibility date a Worker gets when it sets none, matching Alchemy's
 * own default.
 */
const DEFAULT_COMPATIBILITY_DATE = "2026-08-31";

// Cloudflare turns on nodejs_compat by default from this date.
const NODEJS_COMPAT_DEFAULT_ON = "2026-08-04";
// The date from which nodejs_compat selects the v2 mode ordinary Workers need.
const NODEJS_COMPAT_V2_DATE = "2024-09-23";

/**
 * The Worker's compatibility settings, with Alchemy's default date and its
 * default `nodejs_compat` flag.
 *
 * @param declared - The Worker's `compatibility` prop.
 * @param external - Whether the Worker is an ordinary module Worker.
 * @returns The date and flags to build and deploy with.
 */
export const compatibility = (
  declared: { date?: string; flags?: string[] } | undefined,
  external: boolean,
) => {
  const date = declared?.date ?? DEFAULT_COMPATIBILITY_DATE;
  const flags = declared?.flags ?? [];
  const nodejsCompat =
    flags.includes("no_nodejs_compat") ||
    flags.includes("nodejs_compat") ||
    date >= NODEJS_COMPAT_DEFAULT_ON ||
    (external && date < NODEJS_COMPAT_V2_DATE)
      ? []
      : ["nodejs_compat"];
  return { date, flags: [...flags, ...nodejsCompat] };
};

/**
 * The name the build gives a Worker's module, from the entry it generates
 * (`entry.mjs`) and the Worker's `build.output.entryFileNames`, or
 * `undefined` when only building tells, such as a pattern with a hash.
 *
 * @param output - The Worker's rolldown output overrides.
 * @returns The module's name.
 */
export const plannedModuleName = (output: rolldown.OutputOptions | undefined) => {
  const pattern = output?.entryFileNames ?? "[name].js";
  return typeof pattern === "string" && !/\[(?!name\])[^\]]*\]/.test(pattern)
    ? moduleName(pattern.replaceAll("[name]", "entry"))
    : undefined;
};

/**
 * The name the Artifact gives the module rolldown writes at `output`, a
 * path in the build's output directory: its file name alone, which is where
 * organismd materializes it.
 *
 * @param output - The module's path as rolldown emits it.
 * @returns The module's name in the Artifact.
 */
const moduleName = (output: string) => path.basename(output);

/**
 * The Worker's `build` options, as Alchemy's Worker props type them.
 */
type WorkerBuildOptions = NonNullable<Cloudflare.WorkerProps["build"]>;

/**
 * A Vite Website's `vite` options, as Alchemy's Worker props type them.
 */
export type ViteOptions = NonNullable<Cloudflare.WorkerProps["vite"]>;

/**
 * A Website's `source` descriptor, as Alchemy's Worker props type it.
 */
export type SourceOptions = NonNullable<Cloudflare.WorkerProps["source"]>;

/**
 * Whether the Worker is a Website whose source builds its own server output
 * (its `vite` options, or a `source` provider), which a full second pass
 * collapses into one module.
 *
 * @param worker - The Worker's props or build input.
 * @returns Whether the Worker is such a Website.
 */
export const isWebsite = (worker: { vite?: unknown; source?: unknown }) =>
  worker.vite !== undefined || worker.source !== undefined;

/**
 * Alchemy's Worker bridge builds Effect's Node terminal, which subscribes to
 * `process.stdin` events. workerd's stdin is an event emitter; celld's is a
 * plain `{ fd, isTTY }` with no event methods, so the bridge would fail on
 * the first request. Nothing ever reads stdin in a Worker, so no-op methods
 * stand in.
 */
const STDIN_SHIM = `const stdin = globalThis.process?.stdin;
if (stdin && typeof stdin.once !== "function") {
  for (const method of ["on", "once", "off", "addListener", "removeListener"]) {
    stdin[method] = () => stdin;
  }
}`;

/**
 * Alchemy's Durable Object bridge returns a Proxy that answers every unknown
 * property with an RPC method, `then` included. celld awaits a new Durable
 * Object instance, so it would call that `then` and wait forever; workerd
 * never does. Each bridged class therefore hides `then`.
 */
const NOT_THENABLE = `const notThenable = (Base) => class extends Base {
  constructor(...args) {
    super(...args);
    return new Proxy(this, {
      get: (target, prop, receiver) => (prop === "then" ? undefined : Reflect.get(target, prop, receiver)),
    });
  }
};`;

/**
 * Alchemy's Worker bridge answers RPC calls through a Proxy whose `get`
 * dispatches any method the Worker's shape returns. celld looks an RPC
 * method up with `in` before reading it, and the Proxy has no `has` trap, so
 * every method would read as missing; workerd only reads it. The default
 * export therefore reports every string property except `then` as present,
 * and the bridge's `get` still decides what calling it does.
 */
const RPC_VISIBLE = `const rpcVisible = (Base) => class extends Base {
  constructor(...args) {
    super(...args);
    return new Proxy(this, {
      has: (target, prop) => (typeof prop === "string" && prop !== "then") || Reflect.has(target, prop),
    });
  }
};`;

/**
 * celld's `Response.clone()` throws for a streaming body that wasn't read
 * yet, where workerd tees it (as celld's own `Request.clone()` does). React
 * Router's RSC handler clones its stream response, so every page would fail.
 * A Website's clone of such a response therefore tees the body, keeping
 * one branch and handing the other to the copy.
 */
const RESPONSE_CLONE = `const clone = Response.prototype.clone;
Response.prototype.clone = function () {
  if (this._bodyBytes === null && this.body !== null && !this.bodyUsed) {
    const [kept, copied] = this.body.tee();
    this.body = kept;
    const copy = new Response(copied, { status: this.status, statusText: this.statusText, headers: this.headers });
    copy.type = this.type;
    return copy;
  }
  return clone.call(this);
};`;

/**
 * celld serves a Worker's static assets ahead of its code only for the
 * script it serves, and in a routed App that is the router (ADR 0012), which
 * reaches each Worker by service binding. Such a Worker therefore serves a
 * `GET` or `HEAD` its assets match itself, as Cloudflare would before
 * running it, and runs its own `fetch` for everything else.
 */
const ASSETS_FIRST = `const assetsFirst = (handler) => {
  const serve = async (env, request, next) => {
    if (env?.ASSETS === undefined || (request.method !== "GET" && request.method !== "HEAD")) {
      return next();
    }
    const asset = await env.ASSETS.fetch(request);
    return asset.status === 404 ? next() : asset;
  };
  return typeof handler === "function"
    ? class extends handler {
        fetch(request) {
          return serve(this.env, request, () => super.fetch(request));
        }
      }
    : { ...handler, fetch: (request, env, ctx) => serve(env, request, () => handler.fetch(request, env, ctx)) };
};`;

/**
 * The module of an asset-only Worker in a routed App, which the router
 * reaches by service binding, where celld serves no assets: it answers every
 * request from its assets, as celld would serve it alone. It imports
 * nothing, so it needs no build.
 */
const ASSETS_ONLY = `export default { fetch: (request, env) => env.ASSETS.fetch(request) };\n`;

/**
 * The specifier both passes import the Entry wrapper's runtime by. The
 * source build leaves it external and the second pass bundles it, so the
 * `cloudflare:workers` env view and the wrapper share one copy, and with it
 * this isolate's fetched secrets.
 */
const RUNTIME_ID = "organism:runtime";
const RUNTIME_PATH = fileURLToPath(new URL("./runtime.ts", import.meta.url));

/**
 * The prefix of the module that tags the console of the Worker whose script
 * name follows it (`tagConsole` in the runtime). The second pass's entry
 * imports it before anything else, so even the Worker's module-scope output
 * is tagged.
 */
const CONSOLE_TAG_PREFIX = "\0organism:console-tag:";

const consoleTagSource = (id: string) =>
  [
    `import { tagConsole } from ${JSON.stringify(RUNTIME_ID)};`,
    `tagConsole(globalThis.console, ${JSON.stringify(id.slice(CONSOLE_TAG_PREFIX.length))});`,
    "",
  ].join("\n");

/**
 * The module holding {@link STDIN_SHIM}, which the second pass's entry
 * imports first, so it runs before anything the source build evaluates.
 */
const STDIN_SHIM_ID = "\0organism:stdin-shim";

/**
 * The module holding {@link RESPONSE_CLONE}, which a Website's second pass
 * imports first.
 */
const RESPONSE_CLONE_ID = "\0organism:response-clone";

/**
 * The second pass's generated entry over the source build's entry module
 * `source`. It passes an ordinary Worker straight through and adjusts an
 * Effect-native one, which Alchemy's own entry bridges, for where celld
 * differs from workerd. Every Worker's entry first tags its console with its
 * script name (ADR 0018). It passes on `exported`, the source's own exports
 * (`export *` for a Website, whose names aren't read), never a helper an
 * orphan chunk left on the entry. A Worker with Brokered secrets or `json` env values
 * also gets the Entry wrapper (ADR 0005) around its default export and each
 * Durable Object class of `classes`, and a Worker whose crons its App's
 * router fires exports the reserved scheduled entrypoint over its default
 * export. Each class is exported through a local class under a quoted alias
 * and read from the source by string key, as Alchemy's own entry does, so a
 * dotted name such as Domain's `<Model>.<View>` exports as it is. A Worker of a routed App serves its static assets ahead of its
 * code itself, since the router reaches it by service binding.
 */
const entrySource = (
  input: BuildInput,
  source: string,
  classes: readonly string[],
  exported: readonly string[] | undefined,
) => {
  const main = JSON.stringify(source);
  // The source's own exports, passed on by name: with an orphan chunk, its
  // entry also exports rolldown's helpers under mangled names (see
  // `entryExports`), which celld refuses as handlers. Each class goes out
  // under its own alias below instead.
  const reexport = (aliased: readonly string[]) => {
    if (exported === undefined) {
      return [`export * from ${main};`];
    }
    const names = exported.filter((name) => name !== "default" && !aliased.includes(name));
    return names.length === 0
      ? []
      : [
          `export { ${names.map((name) => `${JSON.stringify(name)} as ${JSON.stringify(name)}`).join(", ")} } from ${main};`,
        ];
  };
  const effect = !input.external;
  const runtimeImports = [
    ...(input.wrap ? ["wrapDurableObject", "wrapWorker", "wrapWorkflow"] : []),
    ...(input.scheduled ? ["scheduledEntrypoint"] : []),
  ];
  const wrapperImport =
    runtimeImports.length > 0
      ? [`import { ${runtimeImports.join(", ")} } from ${JSON.stringify(RUNTIME_ID)};`]
      : [];
  const withAssets = (expression: string) =>
    input.assetsFirst === true ? `assetsFirst(${expression})` : expression;
  const wrapped = (expression: string) =>
    withAssets(input.wrap ? `wrapWorker(${expression})` : expression);
  const wrappedClass = (expression: string, name: string) =>
    !input.wrap
      ? expression
      : input.workflows?.includes(name)
        ? `wrapWorkflow(${expression})`
        : `wrapDurableObject(${expression}, ${JSON.stringify(name)})`;
  // The default export, and the scheduled entrypoint over it.
  const defaultExport = (expression: string) =>
    input.scheduled
      ? [
          `const handler = ${wrapped(expression)};`,
          `export default handler;`,
          `export const ${SCHEDULED_ENTRYPOINT} = scheduledEntrypoint(WorkerEntrypoint, handler);`,
        ]
      : [`export default ${wrapped(expression)};`];
  const website = isWebsite(input);
  // The first import, so the Worker's console is tagged before any of its
  // modules evaluate (ADR 0018).
  const tagImport = `import ${JSON.stringify(CONSOLE_TAG_PREFIX + input.script)};`;
  if (input.external && !input.wrap && !input.scheduled && !website && input.assetsFirst !== true) {
    return [tagImport, ...reexport([]), `export { default } from ${main};`, ""].join("\n");
  }
  return [
    tagImport,
    ...(effect ? [`import ${JSON.stringify(STDIN_SHIM_ID)};`] : []),
    ...(website ? [`import ${JSON.stringify(RESPONSE_CLONE_ID)};`] : []),
    ...(input.scheduled ? [`import { WorkerEntrypoint } from "cloudflare:workers";`] : []),
    ...wrapperImport,
    `import * as user from ${main};`,
    ...reexport(classes),
    ...(effect ? [RPC_VISIBLE] : []),
    ...(input.assetsFirst === true ? [ASSETS_FIRST] : []),
    ...defaultExport(effect ? "rpcVisible(user.default)" : "user.default"),
    ...(effect && classes.length > 0 ? [NOT_THENABLE] : []),
    ...classes.map((name, i) => {
      const local = `OrganismClass${i}`;
      const own = `user[${JSON.stringify(name)}]`;
      return [
        effect
          ? `const ${local} = class extends ${wrappedClass(`notThenable(${own})`, name)} {};`
          : `const ${local} = ${wrappedClass(own, name)};`,
        `export { ${local} as ${JSON.stringify(name)} };`,
      ].join("\n");
    }),
    "",
  ].join("\n");
};

/**
 * Reads the source build's entry exports into `exports` and refuses a Worker
 * whose entry exports the name of the reserved scheduled entrypoint, which
 * the generated entry may take, and which would then shadow the Worker's own
 * export without a word. The entry's exports include whatever it re-exports
 * with `export *`. `exports` keeps only the names its modules export
 * ({@link moduleExports}): rolldown 1.2.16 can emit a chunk no module imports
 * even with `codeSplitting: false` (one of `@distilled.cloud/s3`'s lazily
 * imported modules), and the entry chunk then also exports helpers under
 * mangled names, which would otherwise read as Durable Object classes. That
 * chunk never reaches the Artifact.
 */
const entryExports = (fqn: string, exports: string[]): rolldown.Plugin => ({
  name: "organism:entry-exports",
  generateBundle(_, bundle) {
    const entry = Object.values(bundle).find((file) => file.type === "chunk" && file.isEntry);
    if (entry === undefined || entry.type !== "chunk") {
      return;
    }
    if (entry.exports.includes(SCHEDULED_ENTRYPOINT)) {
      this.error(
        `Worker ${fqn} exports ${SCHEDULED_ENTRYPOINT}, a name organism reserves for the entrypoint its App's router fires crons through; rename the export`,
      );
    }
    const own =
      entry.facadeModuleId === null
        ? undefined
        : new Set(moduleExports((id) => this.getModuleInfo(id), entry.facadeModuleId));
    exports.splice(
      0,
      exports.length,
      ...entry.exports.filter((name) => own === undefined || own.has(name)),
    );
  },
});

/**
 * The names module `id` exports, following each `export *` into the modules
 * it imports (an `export *` passes on no `default`).
 */
const moduleExports = (
  info: (id: string) => rolldown.ModuleInfo | null,
  id: string,
  seen: Set<string> = new Set(),
): string[] => {
  const module = seen.has(id) ? null : info(id);
  seen.add(id);
  if (module === null) {
    return [];
  }
  const named = module.exports.filter((name) => name !== "*");
  return module.exports.includes("*")
    ? [
        ...named,
        ...module.importedIds.flatMap((imported) =>
          moduleExports(info, imported, seen).filter((name) => name !== "default"),
        ),
      ]
    : named;
};

/**
 * Leaves the Entry wrapper's runtime out of the source build, for the second
 * pass to bundle once.
 */
const runtimeExternal: rolldown.Plugin = {
  name: "organism:runtime-external",
  resolveId: (id) => (id === RUNTIME_ID ? { id, external: true } : null),
};

const WORKERS_VIEW = "\0organism:cloudflare-workers";

/**
 * With the Entry wrapper, every import of `cloudflare:workers` gets the
 * module with its importable `env` replaced by the wrapper's view, so code
 * reading it (Alchemy's Effect runtime among it) sees secrets and parsed
 * `json` values too.
 */
const workersEnvView: rolldown.Plugin = {
  name: "organism:cloudflare-workers-env",
  resolveId: (id, importer) =>
    id === "cloudflare:workers" && importer !== WORKERS_VIEW ? WORKERS_VIEW : null,
  load: (id) =>
    id === WORKERS_VIEW
      ? [
          `import { env as raw } from "cloudflare:workers";`,
          `import { envView } from ${JSON.stringify(RUNTIME_ID)};`,
          `export * from "cloudflare:workers";`,
          `export const env = envView(raw);`,
          "",
        ].join("\n")
      : null,
};

/**
 * `vite` is reachable only from Alchemy's plan-time Vite source, which
 * rolldown still emits as an orphan chunk with code splitting off. It is dead
 * at runtime, so it resolves to an empty CommonJS module: named imports from
 * it (Alchemy's Vite dev server imports `isFileLoadingAllowed`) read
 * `undefined` rather than failing the build as missing exports.
 */
const stubPlanOnlyModules: rolldown.Plugin = {
  name: "organism:stub-plan-only",
  resolveId: (id) => (id === "vite" ? "\0organism-stub:vite" : null),
  load: (id) => (id.startsWith("\0organism-stub:") ? "module.exports = {};" : null),
};

/**
 * The second pass's resolution: the generated entry, the source build's
 * entry module `source` and the Entry wrapper's runtime are bundled, and
 * everything the source build left external (`cloudflare:` and `node:`
 * modules, wasm beside it) stays external, unchanged. A `node:` module
 * imported only for its side effects is dropped, as in a Website's second
 * pass: Effect's Node platform leaves a bare `import "node:string_decoder"`,
 * which celld has no stub for.
 */
const secondPass = (source: string): rolldown.Plugin => ({
  name: "organism:second-pass",
  resolveId: (id, importer) =>
    id === RUNTIME_ID
      ? RUNTIME_PATH
      : id === STDIN_SHIM_ID || id.startsWith(CONSOLE_TAG_PREFIX)
        ? id
        : importer === undefined || id === source || importer === RUNTIME_PATH
          ? null
          : { id, external: true, moduleSideEffects: !id.startsWith("node:") },
  load: (id) =>
    id === STDIN_SHIM_ID
      ? STDIN_SHIM
      : id.startsWith(CONSOLE_TAG_PREFIX)
        ? consoleTagSource(id)
        : null,
});

const isRelative = (id: string) => id.startsWith("./") || id.startsWith("../");

/**
 * `dir` as its real path, since Vite fails to load its config under a
 * symbolic link (such as macOS's `/tmp`).
 */
const realRoot = (dir: string | undefined) => realpathSync(path.resolve(dir ?? "."));

/**
 * A Website's second pass, which collapses its source's server output into
 * one module: the generated entry, the Entry wrapper's runtime and every file of
 * the output a relative import reaches (the entry's sibling chunks, and
 * another environment's beside them) are bundled, wasm stays external beside
 * the module under its file name, and every other specifier the build
 * left external (`cloudflare:` and `node:` modules) stays external.
 */
const websiteSecondPass: rolldown.Plugin = {
  name: "organism:website-second-pass",
  resolveId: (id, importer) =>
    id === RUNTIME_ID
      ? RUNTIME_PATH
      : id === RESPONSE_CLONE_ID || id.startsWith(CONSOLE_TAG_PREFIX)
        ? id
        : importer === undefined || importer === RUNTIME_PATH || path.isAbsolute(id)
          ? null
          : isRelative(id)
            ? /\.wasm(\?|$)/.test(id)
              ? { id: `./${path.basename(id.replace(/\?.*$/, ""))}`, external: true }
              : null
            : // Node's built-in modules have no side effects, so one imported
              // only for them (React's `import "node:module"`, which celld
              // has no stub for) is dropped.
              { id, external: true, moduleSideEffects: !id.startsWith("node:") },
  load: (id) =>
    id === RESPONSE_CLONE_ID
      ? RESPONSE_CLONE
      : id.startsWith(CONSOLE_TAG_PREFIX)
        ? consoleTagSource(id)
        : null,
};

/**
 * Refuses, as {@link entryExports} does in a source build, a Website's
 * source entry module `source` exporting the name of the reserved scheduled
 * entrypoint.
 */
const sourceExports = (fqn: string, source: string): rolldown.Plugin => ({
  name: "organism:source-exports",
  buildEnd(error) {
    const names = error === undefined ? this.getModuleInfo(source)?.exports : undefined;
    if (names === undefined) {
      return;
    }
    if (names.includes(SCHEDULED_ENTRYPOINT)) {
      this.error(
        `Worker ${fqn} exports ${SCHEDULED_ENTRYPOINT}, a name organism reserves for the entrypoint its App's router fires crons through; rename the export`,
      );
    }
  },
});

/**
 * The source build's `build` options: the Worker's own, with organism's
 * rolldown plugins ahead of its plugins (and of Alchemy's Cloudflare ones),
 * code splitting off unless the Worker turns it on, and output into `dir`.
 */
const sourceBuildOptions = (
  input: BuildInput,
  dir: string,
  exports: string[],
): WorkerBuildOptions => {
  const own = input.build?.input;
  return {
    ...input.build,
    input: {
      ...own,
      plugins: [
        stubPlanOnlyModules,
        runtimeExternal,
        entryExports(input.fqn, exports),
        ...(input.wrap ? [workersEnvView] : []),
        own?.plugins,
      ],
      // The stubbed modules' importers are dead code, so their missing
      // exports are expected.
      onLog: (level, log, handler) => {
        if (log.code === "IMPORT_IS_UNDEFINED" && log.message.includes("organism-stub:")) {
          return;
        }
        return own?.onLog === undefined ? handler(level, log) : own.onLog(level, log, handler);
      },
    },
    output: { codeSplitting: false, ...input.output, dir },
  };
};

const isJs = (file: string) => /\.m?js$/.test(file);

/**
 * Refuses an output that isn't one JavaScript module plus wasm (source maps
 * aside), naming its files, since celld's `no_bundle` deploy takes exactly
 * one module.
 */
const singleModule = (fqn: string, output: Bundle.BundleOutput) => {
  const files = output.files.filter((file) => !file.path.endsWith(".map"));
  const js = files.filter((file) => isJs(file.path));
  const wasm = files.filter((file) => file.path.endsWith(".wasm"));
  const other = files.filter((file) => !isJs(file.path) && !file.path.endsWith(".wasm"));
  const [module] = js;
  if (module === undefined || js.length > 1 || other.length > 0) {
    const names = files.map((file) => file.path).join(", ");
    return Effect.fail(
      new WorkerBuildError({
        message: `Organism: Worker ${fqn} built into ${js.length} JavaScript chunks and ${other.length} other files (${names}); celld deploys exactly one JavaScript module plus wasm, so remove whatever splits the bundle`,
      }),
    );
  }
  return Effect.succeed({ module, wasm });
};

const buildFailed = (fqn: string) => (error: { message: string }) =>
  new WorkerBuildError({ message: `Organism: building Worker ${fqn} failed: ${error.message}` });

/**
 * The Worker's source, as Alchemy's SourceProvider resolves it, with the
 * context its `hash` and `build` take. A `main` Worker's `build` options get
 * organism's plugins and output into `dir`, and its entry's exports land in
 * `exports`. A Website's root is its real path ({@link realRoot}).
 */
const sourceOf = (input: BuildInput, dir: string, exports: string[]) =>
  Effect.gen(function* () {
    const props = (
      input.vite !== undefined
        ? {
            isExternal: true,
            vite: { ...input.vite, rootDir: realRoot(input.vite.rootDir) },
            env: input.env,
          }
        : input.source !== undefined
          ? { isExternal: true, source: sourceWithRealRoot(input.source), env: input.env }
          : {
              main: input.main,
              isExternal: input.external,
              exports: input.exports,
              build: sourceBuildOptions(input, dir, exports),
            }
    ) as Cloudflare.WorkerProps;
    const source = yield* Cloudflare.Workers.resolveSource(props);
    const context = Cloudflare.Workers.makeSourceContext({
      id: input.fqn,
      fqn: input.fqn,
      workerName: input.fqn,
      props,
      compatibility: input.compatibility,
      stack: input.stack,
    });
    return { source, context };
  });

/**
 * A `source` descriptor with its project root (the descriptor's own
 * `rootDir`, which Alchemy hands the provider) as its real path
 * ({@link realRoot}).
 */
const sourceWithRealRoot = (source: SourceOptions): SourceOptions =>
  source.rootDir === undefined ? source : { ...source, rootDir: realRoot(source.rootDir) };

/**
 * Runs `effect`, which uses the Worker's source, with the services
 * Alchemy's SourceProvider needs, failing as a {@link WorkerBuildError}.
 */
const withSourceServices = <A, E, R>(input: BuildInput, effect: Effect.Effect<A, E, R>) =>
  effect.pipe(
    Effect.mapError((error) =>
      error instanceof WorkerBuildError
        ? error
        : buildFailed(input.fqn)(error as unknown as { message: string }),
    ),
    Effect.scoped,
    Effect.provideService(Artifacts.Artifacts, Artifacts.makeScopedArtifacts(new Map(), input.fqn)),
    Effect.provide(NodeServices.layer),
  );

/**
 * Builds the Worker's source through Alchemy's SourceProvider into `dir`,
 * with organism's plugins merged into a `main` Worker's `build` options, and
 * returns the output, the names its entry exports and the client assets a
 * source owns. A source that builds only client assets, such as a Vite SPA,
 * has no `bundle`.
 */
const buildSource = (input: BuildInput, dir: string) =>
  withSourceServices(
    input,
    Effect.gen(function* () {
      const exports: string[] = [];
      const { source, context } = yield* sourceOf(input, dir, exports);
      const built = yield* source.build(context);
      const owned = source.ownsAssets ? built.assets : undefined;
      const { headers: _headers, redirects: _redirects, ...assetsConfig } = owned?.config ?? {};
      return {
        bundle: built.bundle,
        exports,
        assets: owned?.directory,
        assetsConfig: owned === undefined ? undefined : assetsConfig,
      };
    }),
  );

/**
 * The digest of a Website's input as its source (Alchemy's Vite source, or
 * a `source` provider) hashes it, without building, or `undefined` for any
 * other Worker, whose source only a build tells.
 *
 * @param input - The Worker to hash.
 * @returns An Effect producing the source's input digest.
 */
export const sourceInputHash = Effect.fn("Organism.sourceInputHash")(function* (input: BuildInput) {
  if (!isWebsite(input)) {
    return undefined;
  }
  return yield* withSourceServices(
    input,
    Effect.gen(function* () {
      const { source, context } = yield* sourceOf(input, "", []);
      return (yield* source.hash(context, undefined)).input;
    }),
  );
});

/**
 * Writes a Website source's server output under `dir` at its own paths, so the
 * relative imports between its files, across environments too, resolve.
 */
const writeServerOutput = (output: Bundle.BundleOutput, dir: string) => {
  for (const file of output.files) {
    const target = path.join(dir, file.path);
    mkdirSync(path.dirname(target), { recursive: true });
    writeFileSync(target, file.content);
  }
};

/**
 * Builds the Worker into one JavaScript module plus wasm and returns it as an
 * Artifact. Its source builds through Alchemy's SourceProvider, and a second
 * pass wraps that output in the generated entry; a Website source's server
 * output, its entry first, collapses into that module there. A Worker with
 * no server output (no `main` and no Website source, or a Vite SPA) serves
 * only its assets (see {@link assetOnly}). Fails when the output splits into
 * several chunks or carries any other file, because celld's `no_bundle`
 * deploy takes exactly one module.
 *
 * @param input - The Worker to build.
 * @returns An Effect producing the built Artifact and its digest.
 */
export const buildWorker = Effect.fn("Organism.buildWorker")(function* (input: BuildInput) {
  // The console tag carries the script name, and organismd parses it back
  // by celld's script-name rules (ADR 0018).
  if (!isScriptName(input.script)) {
    return yield* new WorkerBuildError({
      message: `Organism: Worker ${input.fqn} has the script name ${JSON.stringify(input.script)}, which celld doesn't accept; use 1 to 63 lowercase letters, digits, or dashes, starting and ending with a letter or digit`,
    });
  }
  const dir = path.resolve(".alchemy", "organism", input.fqn.replace(/[^A-Za-z0-9._-]/g, "_"));
  const sourceDir = path.join(dir, "source");
  const outDir = path.join(dir, "dist");
  // A failed split build leaves orphan chunks behind; start clean.
  rmSync(dir, { recursive: true, force: true });
  mkdirSync(dir, { recursive: true });

  const website = isWebsite(input);
  // A Worker with neither `main` nor a Website source has no source to
  // build; its `assets` prop is all it serves.
  const built =
    input.main === undefined && !website
      ? { bundle: undefined, exports: [], assets: undefined, assetsConfig: undefined }
      : yield* buildSource(input, sourceDir);
  if (built.bundle === undefined) {
    return yield* assetOnly(input, built.assets, built.assetsConfig);
  }
  // A Website source's output is its entry first, then the chunks and files
  // (such as server CSS) beside it; only the second pass's output is held to
  // one module.
  const { module: sourceModule, wasm } = website
    ? {
        module: built.bundle.files[0],
        wasm: built.bundle.files.filter((file) => file.path.endsWith(".wasm")),
      }
    : yield* singleModule(input.fqn, built.bundle);
  if (website) {
    writeServerOutput(built.bundle, sourceDir);
  }
  const source = path.join(sourceDir, sourceModule.path);
  // An Effect-native Worker's Durable Object classes are the ones Alchemy's
  // entry exports beside its bridged default export.
  const classes = input.external
    ? input.durableObjects
    : built.exports.filter((name) => name !== "default").sort();
  const entry = path.join(dir, "entry.mjs");
  writeFileSync(entry, entrySource(input, source, classes, website ? undefined : built.exports));

  const output = yield* Bundle.build(
    {
      input: entry,
      cwd: process.cwd(),
      // The Website's build already chose its modules for a Worker; a
      // `require` it left stays one rather than becoming an import of
      // `node:module`.
      ...(website ? { platform: "neutral" as const } : {}),
      plugins: website
        ? [
            ...(input.wrap ? [workersEnvView] : []),
            websiteSecondPass,
            sourceExports(input.fqn, source),
          ]
        : [secondPass(source)],
      checks: { unresolvedImport: false, ineffectiveDynamicImport: false },
    },
    {
      format: "esm",
      minify: input.output?.minify ?? true,
      keepNames: input.output?.keepNames ?? true,
      codeSplitting: false,
      sourcemap: false,
      entryFileNames: input.output?.entryFileNames,
      dir: outDir,
    },
  ).pipe(Effect.mapError(buildFailed(input.fqn)));
  const { module } = yield* singleModule(input.fqn, output);

  const text = (content: string | Uint8Array) =>
    typeof content === "string" ? content : new TextDecoder().decode(content);
  const base64 = (content: string | Uint8Array) => Buffer.from(content).toString("base64");
  const artifact: Artifact = {
    module: { name: moduleName(module.path), content: text(module.content) },
    wasm: wasm.map((file) => ({
      name: website ? path.basename(file.path) : file.path,
      content: base64(file.content),
    })),
    config: celldConfig(input),
  };
  return {
    artifact,
    digest: digestOf(artifact),
    assets: built.assets,
    assetsConfig: built.assetsConfig,
  } satisfies Built;
});

/**
 * A Worker with no server module, which serves only its static assets:
 * alone, celld serves it as an asset-only project, with no module at all,
 * and in a routed App it gets {@link ASSETS_ONLY}. It runs no code of its
 * own, so crons and `runWorkerFirst` are refused, as celld refuses them.
 */
const assetOnly = (
  input: BuildInput,
  assets: string | undefined,
  assetsConfig: Record<string, unknown> | undefined,
) => {
  const refused =
    input.crons.length > 0
      ? "it has no code for its crons to run; remove its crons"
      : input.runWorkerFirst === true
        ? "`assets.runWorkerFirst` has no code to run first; remove it"
        : undefined;
  if (refused !== undefined) {
    return Effect.fail(
      new WorkerBuildError({
        message: `Organism: Worker ${input.fqn} serves only static assets, so ${refused} or give it a server entry`,
      }),
    );
  }
  const artifact: Artifact = {
    ...(input.assetsFirst === true ? { module: { name: "entry.js", content: ASSETS_ONLY } } : {}),
    wasm: [],
    config: celldConfig(input),
  };
  return Effect.succeed({
    artifact,
    digest: digestOf(artifact),
    assets,
    assetsConfig,
  } satisfies Built);
};

/**
 * The keys of an asset-only Worker's celld config that bind nothing.
 */
const ASSET_ONLY_KEYS = ["compatibility_date", "compatibility_flags", "assets", "vars"];

/**
 * The built Worker as celld deploys it, once its bindings and env are in
 * its config: unchanged unless it has no module, when celld serves it as an
 * asset-only project, which takes no bindings or vars. Its env values reach
 * only its build (a Vite SPA inlines its `VITE_` ones into its client
 * bundle), so its vars are left out, while its digest, which a plan
 * compares without building, keeps covering them. Any other binding is
 * refused.
 *
 * @param fqn - The Worker's FQN.
 * @param built - The Worker with its bindings, env and assets.
 * @returns An Effect producing the Worker to stage.
 */
export const assetOnlyDeploy = (fqn: string, built: Built) => {
  if (built.artifact.module !== undefined) {
    return Effect.succeed(built);
  }
  const { vars: _vars, ...config } = built.artifact.config;
  const bindings = Object.keys(config).filter((key) => !ASSET_ONLY_KEYS.includes(key));
  if (bindings.length > 0) {
    return Effect.fail(
      new WorkerBuildError({
        message: `Organism: Worker ${fqn} serves only static assets, so it takes no bindings (${bindings.join(", ")}); remove them or give it a server entry`,
      }),
    );
  }
  return Effect.succeed({ ...built, artifact: { ...built.artifact, config } } satisfies Built);
};

/**
 * The celld config every build of the Worker starts from.
 */
const celldConfig = (input: BuildInput) => ({
  compatibility_date: input.compatibility.date,
  compatibility_flags: input.compatibility.flags,
  ...(input.crons.length > 0 && !input.scheduled ? { triggers: { crons: input.crons } } : {}),
});

/**
 * A digest of the Artifact, or, for a Worker whose source's input digest
 * `source` decides its module and assets, of `source` and the Artifact's
 * config without its assets, which a plan knows without building.
 */
const digestOf = (artifact: Artifact, source?: string) =>
  createHash("sha256")
    .update(
      JSON.stringify(
        source === undefined
          ? artifact
          : [
              source,
              { ...artifact.config, assets: undefined },
              // Left out without migrations, so such a digest is unchanged.
              ...(artifact.d1Migrations === undefined ? [] : [artifact.d1Migrations]),
            ],
      ),
    )
    .digest("hex");

/**
 * The built Worker whose module and assets the digest `source` decides: a
 * Website's, from its source's input digest and the settings it builds
 * with. Its digest then stays the same until `source` or its config changes.
 *
 * @param built - A built Worker, or one {@link plannedBuild} stands in for.
 * @param source - A digest of everything the source build reads.
 * @returns The Worker with its new digest.
 */
export const withSource = (built: Built, source: string): Built => ({
  ...built,
  source,
  digest: digestOf(built.artifact, source),
});

/**
 * What a plan knows of a Worker's build without running it: its celld
 * config, with neither module nor assets. With {@link withSource} its digest
 * is the one a build of the same source gives.
 *
 * @param input - The Worker to plan.
 * @returns A Built with an empty module.
 */
export const plannedBuild = (input: BuildInput): Built => {
  const artifact: Artifact = {
    module: { name: plannedModuleName(input.output) ?? "entry.js", content: "" },
    wasm: [],
    config: celldConfig(input),
  };
  return { artifact, digest: digestOf(artifact) };
};

/**
 * The built Worker with `config` added to its Artifact's celld config, such
 * as its translated bindings.
 *
 * @param built - A built Worker.
 * @param config - celld `wrangler.json` keys to add.
 * @returns The Worker with the combined config and its new digest.
 */
export const withConfig = (built: Built, config: Record<string, unknown>): Built => {
  const artifact: Artifact = {
    ...built.artifact,
    config: { ...built.artifact.config, ...config },
  };
  return { ...built, artifact, digest: digestOf(artifact, built.source) };
};

/**
 * The built Worker with the migrations of the D1 databases it binds
 * (`d1.ts`), whose files change the Worker's digest.
 *
 * @param built - A built Worker, its bindings in its config.
 * @param databases - The migrations of its databases, by database name.
 * @returns The Worker with its migrations and its new digest.
 */
export const withD1Migrations = (
  built: Built,
  databases: ReadonlyMap<string, D1Migrations>,
): Built => {
  const artifact = withMigrations(built.artifact, databases);
  return artifact === built.artifact
    ? built
    : { ...built, artifact, digest: digestOf(artifact, built.source) };
};

/**
 * The built Worker serving `assets` beside its code: celld's `assets` config
 * and the manifest, whose digests change the Worker's digest.
 *
 * @param built - A built Worker.
 * @param assets - celld's `assets` block and the asset manifest.
 * @returns The Worker with its assets and its new digest.
 */
export const withAssets = (
  built: Built,
  assets: { config: Record<string, unknown>; files: AssetEntry[] },
): Built => {
  const artifact: Artifact = {
    ...built.artifact,
    config: { ...built.artifact.config, assets: assets.config },
    assets: assets.files,
  };
  return { ...built, artifact, digest: digestOf(artifact, built.source) };
};
