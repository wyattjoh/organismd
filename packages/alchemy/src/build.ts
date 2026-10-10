// The Organism Worker build (ADR 0004): one JavaScript module plus wasm, built
// with Alchemy's public bundle API and the cloudflare-runtime rolldown plugins
// from a generated entry that wraps the user's module.

import { createHash } from "node:crypto";
import { mkdirSync, realpathSync, rmSync, writeFileSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import cloudflareRolldown from "@alchemy.run/cloudflare-runtime/rolldown";
import * as Bundle from "alchemy/Bundle";
import * as Data from "effect/Data";
import * as Effect from "effect/Effect";
import type * as rolldown from "rolldown";
import { esmExternalRequirePlugin } from "rolldown/plugins";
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
   * The Durable Object classes the Worker exports.
   */
  durableObjects: string[];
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

const toFsPath = (main: string) =>
  main.startsWith("file:") ? fileURLToPath(main) : path.resolve(main);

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
 * The Entry wrapper's runtime, which the generated entry imports.
 */
const RUNTIME = JSON.stringify(fileURLToPath(new URL("./runtime.ts", import.meta.url)));

/**
 * The generated entry. It passes an ordinary Worker straight through and
 * bridges an Effect-native one as Alchemy's own entry does, adjusted for
 * where celld differs from workerd. A Worker with Brokered secrets or `json`
 * env values also gets the Entry wrapper (ADR 0005) around its default
 * export and each Durable Object class, and a Worker whose crons its App's
 * router fires exports the reserved scheduled entrypoint over its default
 * export.
 */
const entrySource = (input: BuildInput) => {
  const main = JSON.stringify(toFsPath(input.main));
  const doClasses = input.durableObjects;
  const runtimeImports = [
    ...(input.wrap ? ["wrapDurableObject", "wrapWorker"] : []),
    ...(input.scheduled ? ["scheduledEntrypoint"] : []),
  ];
  const wrapperImport =
    runtimeImports.length > 0 ? [`import { ${runtimeImports.join(", ")} } from ${RUNTIME};`] : [];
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
  if (input.external) {
    if (!input.wrap && !input.scheduled) {
      return `export * from ${main};\nexport { default } from ${main};\n`;
    }
    return [
      ...(input.scheduled ? [`import { WorkerEntrypoint } from "cloudflare:workers";`] : []),
      ...wrapperImport,
      `import * as user from ${main};`,
      `export * from ${main};`,
      ...defaultExport("user.default"),
      ...doClasses.map((name) => `export const ${name} = ${wrappedClass(`user.${name}`, name)};`),
      "",
    ].join("\n");
  }
  return [
    `import { DurableObject, WorkerEntrypoint } from "cloudflare:workers";`,
    `import { makeDurableObjectBridge, makeWorkerBridge } from "alchemy/Cloudflare/Bridge";`,
    ...wrapperImport,
    `import entrypoint from ${main};`,
    STDIN_SHIM,
    `const meta = { entrypoint, stack: ${JSON.stringify(input.stack)} };`,
    RPC_VISIBLE,
    ...defaultExport("rpcVisible(makeWorkerBridge(WorkerEntrypoint, meta))"),
    ...(doClasses.length > 0
      ? [
          `const DurableObjectBridge = makeDurableObjectBridge(DurableObject, meta);`,
          NOT_THENABLE,
          ...doClasses.map(
            (name) =>
              `export class ${name} extends ${wrappedClass(`notThenable(DurableObjectBridge(${JSON.stringify(name)}))`, name)} {}`,
          ),
        ]
      : []),
    "",
  ].join("\n");
};

const realpathOrSelf = (file: string) => {
  try {
    return realpathSync(file);
  } catch {
    return file;
  }
};

/**
 * Refuses an ordinary Worker whose own module exports the name of the
 * reserved scheduled entrypoint, which the generated entry may take, and
 * which would then shadow the Worker's own export without a word.
 */
const reservedExport = (input: BuildInput): rolldown.Plugin => {
  const main = realpathOrSelf(toFsPath(input.main));
  return {
    name: "organism:reserved-export",
    moduleParsed(info) {
      if (info.exports.includes(SCHEDULED_ENTRYPOINT) && realpathOrSelf(info.id) === main) {
        this.error(
          `Worker ${input.fqn} exports ${SCHEDULED_ENTRYPOINT}, a name organism reserves for the entrypoint its App's router fires crons through; rename the export`,
        );
      }
    },
  };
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
          `import { envView } from ${RUNTIME};`,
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
 * Rebuilds `builtin:esm-external-require` with the rolldown copy this package
 * resolves, as Alchemy's own Worker build does, so rolldown's `instanceof`
 * check recognizes it even when cloudflare-runtime resolved another copy.
 */
const rebindBuiltins = (plugins: rolldown.RolldownPluginOption[]) =>
  plugins.map((plugin) =>
    typeof plugin === "object" &&
    plugin !== null &&
    "name" in plugin &&
    plugin.name === "builtin:esm-external-require" &&
    "_options" in plugin
      ? (esmExternalRequirePlugin(
          plugin._options as Parameters<typeof esmExternalRequirePlugin>[0],
        ) as rolldown.Plugin)
      : plugin,
  );

const isJs = (file: string) => /\.m?js$/.test(file);

/**
 * Builds the Worker into one JavaScript module plus wasm and returns it as an
 * Artifact. Fails when the output splits into several chunks or carries any
 * other file, because celld's `no_bundle` deploy takes exactly one module.
 *
 * @param input - The Worker to build.
 * @returns An Effect producing the built Artifact and its digest.
 */
export const buildWorker = Effect.fn("Organism.buildWorker")(function* (input: BuildInput) {
  const dir = path.resolve(".alchemy", "organism", input.fqn.replace(/[^A-Za-z0-9._-]/g, "_"));
  const outDir = path.join(dir, "dist");
  // A failed split build leaves orphan chunks behind; start clean.
  rmSync(dir, { recursive: true, force: true });
  mkdirSync(dir, { recursive: true });
  const entry = path.join(dir, "entry.mjs");
  writeFileSync(entry, entrySource(input));

  const output = yield* Bundle.build(
    {
      input: entry,
      cwd: process.cwd(),
      external: ["lightningcss", "fsevents"],
      plugins: [
        stubPlanOnlyModules,
        ...(input.external ? [reservedExport(input)] : []),
        ...(input.wrap ? [workersEnvView] : []),
        ...rebindBuiltins([
          cloudflareRolldown({
            compatibilityDate: input.compatibility.date,
            compatibilityFlags: input.compatibility.flags,
          }),
        ]),
      ],
      checks: { unresolvedImport: false, ineffectiveDynamicImport: false },
      // The stubbed modules' importers are dead code, so their missing
      // exports are expected.
      onLog: (level, log, handler) => {
        if (log.code === "IMPORT_IS_UNDEFINED" && log.message.includes("organism-stub:")) {
          return;
        }
        handler(level, log);
      },
    },
    {
      format: "esm",
      minify: true,
      keepNames: true,
      codeSplitting: false,
      ...input.output,
      dir: outDir,
    },
  ).pipe(
    Effect.mapError(
      (error) =>
        new WorkerBuildError({
          message: `Organism: building Worker ${input.fqn} failed: ${error.message}`,
        }),
    ),
  );

  const js = output.files.filter((file) => isJs(file.path));
  const wasm = output.files.filter((file) => file.path.endsWith(".wasm"));
  const other = output.files.filter((file) => !isJs(file.path) && !file.path.endsWith(".wasm"));
  const [module] = js;
  if (module === undefined || js.length > 1 || other.length > 0) {
    const files = output.files.map((file) => file.path).join(", ");
    return yield* new WorkerBuildError({
      message: `Organism: Worker ${input.fqn} built into ${js.length} JavaScript chunks and ${other.length} other files (${files}); celld deploys exactly one JavaScript module plus wasm, so remove whatever splits the bundle`,
    });
  }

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
