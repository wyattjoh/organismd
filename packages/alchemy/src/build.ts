// The Organism Worker build (ADR 0004): one JavaScript module plus wasm. The
// Worker's source builds through Alchemy's own SourceProvider
// (`Cloudflare.Workers.resolveSource`), with organism's rolldown plugins
// merged into its `build` options, and a thin second pass wraps that output
// in a generated entry for the Entry wrapper, the celld fixes and the
// reserved scheduled entrypoint.

import { createHash } from "node:crypto";
import { mkdirSync, rmSync, writeFileSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { NodeServices } from "@effect/platform-node";
import * as Artifacts from "alchemy/Artifacts";
import * as Bundle from "alchemy/Bundle";
import * as Cloudflare from "alchemy/Cloudflare";
import * as Data from "effect/Data";
import * as Effect from "effect/Effect";
import type * as rolldown from "rolldown";
import type { Artifact, AssetEntry } from "./client.ts";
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
   * The user's entry module: a path relative to the working directory, or a
   * `file:` URL.
   */
  main: string;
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
   * An Effect-native Worker's `exports` (Durable Object classes, SQL
   * migrations), from which Alchemy generates its entry. Optional, since an
   * ordinary Worker has none.
   */
  exports?: Cloudflare.WorkerProps["exports"] | undefined;
  /**
   * Whether to wrap the Worker in the Entry wrapper, which it needs for
   * Brokered secrets and `json` env values (ADR 0005).
   */
  wrap: boolean;
  compatibility: { date: string; flags: string[] };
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
 * The specifier both passes import the Entry wrapper's runtime by. The
 * source build leaves it external and the second pass bundles it, so the
 * `cloudflare:workers` env view and the wrapper share one copy, and with it
 * this isolate's fetched secrets.
 */
const RUNTIME_ID = "organism:runtime";
const RUNTIME_PATH = fileURLToPath(new URL("./runtime.ts", import.meta.url));

/**
 * The module holding {@link STDIN_SHIM}, which the second pass's entry
 * imports first, so it runs before anything the source build evaluates.
 */
const STDIN_SHIM_ID = "\0organism:stdin-shim";

/**
 * The second pass's generated entry over the source build's entry module
 * `source`. It passes an ordinary Worker straight through and adjusts an
 * Effect-native one, which Alchemy's own entry bridges, for where celld
 * differs from workerd. A Worker with Brokered secrets or `json` env values
 * also gets the Entry wrapper (ADR 0005) around its default export and each
 * Durable Object class of `classes`, and a Worker whose crons its App's
 * router fires exports the reserved scheduled entrypoint over its default
 * export.
 */
const entrySource = (input: BuildInput, source: string, classes: readonly string[]) => {
  const main = JSON.stringify(source);
  const effect = !input.external;
  const runtimeImports = [
    ...(input.wrap ? ["wrapDurableObject", "wrapWorker"] : []),
    ...(input.scheduled ? ["scheduledEntrypoint"] : []),
  ];
  const wrapperImport =
    runtimeImports.length > 0
      ? [`import { ${runtimeImports.join(", ")} } from ${JSON.stringify(RUNTIME_ID)};`]
      : [];
  const wrapped = (expression: string) => (input.wrap ? `wrapWorker(${expression})` : expression);
  const wrappedClass = (expression: string, name: string) =>
    input.wrap ? `wrapDurableObject(${expression}, ${JSON.stringify(name)})` : expression;
  // The default export, and the scheduled entrypoint over it.
  const defaultExport = (expression: string) =>
    input.scheduled
      ? [
          `const handler = ${wrapped(expression)};`,
          `export default handler;`,
          `export const ${SCHEDULED_ENTRYPOINT} = scheduledEntrypoint(WorkerEntrypoint, handler);`,
        ]
      : [`export default ${wrapped(expression)};`];
  if (input.external && !input.wrap && !input.scheduled) {
    return `export * from ${main};\nexport { default } from ${main};\n`;
  }
  return [
    ...(effect ? [`import ${JSON.stringify(STDIN_SHIM_ID)};`] : []),
    ...(input.scheduled ? [`import { WorkerEntrypoint } from "cloudflare:workers";`] : []),
    ...wrapperImport,
    `import * as user from ${main};`,
    `export * from ${main};`,
    ...(effect ? [RPC_VISIBLE] : []),
    ...defaultExport(effect ? "rpcVisible(user.default)" : "user.default"),
    ...(effect && classes.length > 0 ? [NOT_THENABLE] : []),
    ...classes.map((name) =>
      effect
        ? `export class ${name} extends ${wrappedClass(`notThenable(user.${name})`, name)} {}`
        : `export const ${name} = ${wrappedClass(`user.${name}`, name)};`,
    ),
    "",
  ].join("\n");
};

/**
 * Reads the source build's entry exports into `exports` and refuses a Worker
 * whose entry exports the name of the reserved scheduled entrypoint, which
 * the generated entry may take, and which would then shadow the Worker's own
 * export without a word. The entry's exports include whatever it re-exports
 * with `export *`.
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
    exports.splice(0, exports.length, ...entry.exports);
  },
});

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
 * at runtime, so it resolves to an empty module.
 */
const stubPlanOnlyModules: rolldown.Plugin = {
  name: "organism:stub-plan-only",
  resolveId: (id) => (id === "vite" ? "\0organism-stub:vite" : null),
  load: (id) => (id.startsWith("\0organism-stub:") ? "export {}" : null),
};

/**
 * The second pass's resolution: the generated entry, the source build's
 * entry module `source` and the Entry wrapper's runtime are bundled, and
 * everything the source build left external (`cloudflare:` and `node:`
 * modules, wasm beside it) stays external, unchanged.
 */
const secondPass = (source: string): rolldown.Plugin => ({
  name: "organism:second-pass",
  resolveId: (id, importer) =>
    id === RUNTIME_ID
      ? RUNTIME_PATH
      : id === STDIN_SHIM_ID
        ? id
        : importer === undefined || id === source || importer === RUNTIME_PATH
          ? null
          : { id, external: true },
  load: (id) => (id === STDIN_SHIM_ID ? STDIN_SHIM : null),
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
 * Builds the Worker's source through Alchemy's SourceProvider into `dir`,
 * with organism's plugins merged into its `build` options, and returns the
 * output and the names its entry exports.
 */
const buildSource = (input: BuildInput, dir: string) =>
  Effect.gen(function* () {
    const exports: string[] = [];
    const props = {
      main: input.main,
      isExternal: input.external,
      exports: input.exports,
      build: sourceBuildOptions(input, dir, exports),
    } as Cloudflare.WorkerProps;
    const source = yield* Cloudflare.Workers.resolveSource(props);
    const built = yield* source.build(
      Cloudflare.Workers.makeSourceContext({
        id: input.fqn,
        fqn: input.fqn,
        workerName: input.fqn,
        props,
        compatibility: input.compatibility,
        stack: input.stack,
      }),
    );
    if (built.bundle === undefined) {
      return yield* new WorkerBuildError({
        message: `Organism: Worker ${input.fqn} built no server module`,
      });
    }
    return { bundle: built.bundle, exports };
  }).pipe(
    Effect.mapError((error) =>
      error instanceof WorkerBuildError ? error : buildFailed(input.fqn)(error),
    ),
    Effect.scoped,
    Effect.provideService(Artifacts.Artifacts, Artifacts.makeScopedArtifacts(new Map(), input.fqn)),
    Effect.provide(NodeServices.layer),
  );

/**
 * Builds the Worker into one JavaScript module plus wasm and returns it as an
 * Artifact. Its source builds through Alchemy's SourceProvider, and a second
 * pass wraps that output in the generated entry. Fails when the output splits
 * into several chunks or carries any other file, because celld's `no_bundle`
 * deploy takes exactly one module.
 *
 * @param input - The Worker to build.
 * @returns An Effect producing the built Artifact and its digest.
 */
export const buildWorker = Effect.fn("Organism.buildWorker")(function* (input: BuildInput) {
  const dir = path.resolve(".alchemy", "organism", input.fqn.replace(/[^A-Za-z0-9._-]/g, "_"));
  const sourceDir = path.join(dir, "source");
  const outDir = path.join(dir, "dist");
  // A failed split build leaves orphan chunks behind; start clean.
  rmSync(dir, { recursive: true, force: true });
  mkdirSync(dir, { recursive: true });

  const built = yield* buildSource(input, sourceDir);
  const { module: sourceModule, wasm } = yield* singleModule(input.fqn, built.bundle);
  const source = path.join(sourceDir, sourceModule.path);
  // An Effect-native Worker's Durable Object classes are the ones Alchemy's
  // entry exports beside its bridged default export.
  const classes = input.external
    ? input.durableObjects
    : built.exports.filter((name) => name !== "default").sort();
  const entry = path.join(dir, "entry.mjs");
  writeFileSync(entry, entrySource(input, source, classes));

  const output = yield* Bundle.build(
    {
      input: entry,
      cwd: process.cwd(),
      plugins: [secondPass(source)],
      checks: { unresolvedImport: false, ineffectiveDynamicImport: false },
    },
    {
      format: "esm",
      minify: input.output?.minify ?? true,
      keepNames: input.output?.keepNames ?? true,
      codeSplitting: false,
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
      name: file.path,
      content: base64(file.content),
    })),
    config: {
      compatibility_date: input.compatibility.date,
      compatibility_flags: input.compatibility.flags,
      ...(input.crons.length > 0 && !input.scheduled ? { triggers: { crons: input.crons } } : {}),
    },
  };
  return { artifact, digest: digestOf(artifact) } satisfies Built;
});

const digestOf = (artifact: Artifact) =>
  createHash("sha256").update(JSON.stringify(artifact)).digest("hex");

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
  return { artifact, digest: digestOf(artifact) };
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
  return { artifact, digest: digestOf(artifact) };
};
