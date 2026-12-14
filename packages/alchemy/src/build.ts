// Build the Worker's source through Alchemy, then bundle one JavaScript
// module plus wasm for workerd. The generated entry tags console output
// before the source evaluates and otherwise re-exports it unchanged.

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

/**
 * A Worker that can't be built into a single module workerd deploys.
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
   * An Effect-native Worker's `exports` (Durable Object classes, SQL
   * migrations), from which Alchemy generates its entry. Optional, since an
   * ordinary Worker has none.
   */
  exports?: Cloudflare.WorkerProps["exports"] | undefined;
  compatibility: { date: string; flags: string[] };
  /**
   * Whether the Worker's `assets` config runs its code ahead of its assets
   * (`runWorkerFirst`), which a Worker serving only assets can't.
   */
  runWorkerFirst?: boolean | undefined;
  /**
   * The Worker's cron triggers. The App Config dispatches each to its owner.
   */
  crons: string[];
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
 * Tag before the source evaluates and pass through its exports. Quote
 * non-default names so a dotted class such as Domain's `Model.View` survives.
 */
const entrySource = (script: string, source: string, exported: readonly string[] | undefined) => {
  const main = JSON.stringify(source);
  return [
    `import ${JSON.stringify(CONSOLE_TAG_PREFIX + script)};`,
    `export { default } from ${main};`,
    ...(exported === undefined
      ? [`export * from ${main};`]
      : exported
          .filter((name) => name !== "default")
          .map(
            (name) => `export { ${JSON.stringify(name)} as ${JSON.stringify(name)} } from ${main};`,
          )),
    "",
  ].join("\n");
};

/**
 * Read only source exports, not the mangled helpers rolldown adds to the
 * entry alongside otherwise unreachable chunks under `codeSplitting: false`.
 */
const entryExports = (exports: string[]): rolldown.Plugin => ({
  name: "organism:entry-exports",
  generateBundle(_, bundle) {
    const entry = Object.values(bundle).find((file) => file.type === "chunk" && file.isEntry);
    if (entry === undefined || entry.type !== "chunk") return;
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
 * Bundle the tagged entry and leave the source's external imports unchanged.
 */
const secondPass = (source: string): rolldown.Plugin => ({
  name: "organism:second-pass",
  resolveId: (id, importer) =>
    id === RUNTIME_ID
      ? RUNTIME_PATH
      : id.startsWith(CONSOLE_TAG_PREFIX)
        ? id
        : importer === undefined || id === source || importer === RUNTIME_PATH
          ? null
          : { id, external: true },
  load: (id) => (id.startsWith(CONSOLE_TAG_PREFIX) ? consoleTagSource(id) : null),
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
      : id.startsWith(CONSOLE_TAG_PREFIX)
        ? id
        : importer === undefined || importer === RUNTIME_PATH || path.isAbsolute(id)
          ? null
          : isRelative(id)
            ? /\.wasm(\?|$)/.test(id)
              ? { id: `./${path.basename(id.replace(/\?.*$/, ""))}`, external: true }
              : null
            : { id, external: true },
  load: (id) => (id.startsWith(CONSOLE_TAG_PREFIX) ? consoleTagSource(id) : null),
};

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
      plugins: [stubPlanOnlyModules, runtimeExternal, entryExports(exports), own?.plugins],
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
 * aside), naming its files, since organismd's `no_bundle` deploy takes exactly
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
        message: `Organism: Worker ${fqn} built into ${js.length} JavaScript chunks and ${other.length} other files (${names}); the Worker's Artifact takes exactly one JavaScript module plus wasm, so remove whatever splits the bundle`,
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
 * several chunks or carries any other file, because organismd's `no_bundle`
 * deploy takes exactly one module.
 *
 * @param input - The Worker to build.
 * @returns An Effect producing the built Artifact and its digest.
 */
export const buildWorker = Effect.fn("Organism.buildWorker")(function* (input: BuildInput) {
  // The console tag carries the script name, and organismd parses it back
  // by organismd's script-name rules (ADR 0018).
  if (!isScriptName(input.script)) {
    return yield* new WorkerBuildError({
      message: `Organism: Worker ${input.fqn} has the script name ${JSON.stringify(input.script)}, which organismd doesn't accept; use 1 to 63 lowercase letters, digits, or dashes, starting and ending with a letter or digit`,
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
  const entry = path.join(dir, "entry.mjs");
  writeFileSync(entry, entrySource(input.script, source, website ? undefined : built.exports));

  const output = yield* Bundle.build(
    {
      input: entry,
      cwd: process.cwd(),
      // The Website's build already chose its modules for a Worker; a
      // `require` it left stays one rather than becoming an import of
      // `node:module`.
      ...(website ? { platform: "neutral" as const } : {}),
      plugins: website ? [websiteSecondPass] : [secondPass(source)],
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
    config: wranglerConfig(input),
  };
  return {
    artifact,
    digest: digestOf(artifact),
    assets: built.assets,
    assetsConfig: built.assetsConfig,
  } satisfies Built;
});

/**
 * A Worker without code serves assets directly and cannot run crons or a
 * worker-first route.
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
    wasm: [],
    config: wranglerConfig(input),
  };
  return Effect.succeed({
    artifact,
    digest: digestOf(artifact),
    assets,
    assetsConfig,
  } satisfies Built);
};

/**
 * The keys of an asset-only Worker's organismd config that bind nothing.
 */
const ASSET_ONLY_KEYS = ["compatibility_date", "compatibility_flags", "assets", "vars"];

/**
 * The built Worker as organismd deploys it, once its bindings and env are in
 * its config: unchanged unless it has no module, when organismd serves it as an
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
 * The organismd config every build of the Worker starts from.
 */
const wranglerConfig = (input: BuildInput) => ({
  compatibility_date: input.compatibility.date,
  compatibility_flags: input.compatibility.flags,
  ...(input.crons.length > 0 ? { triggers: { crons: input.crons } } : {}),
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
 * What a plan knows of a Worker's build without running it: its organismd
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
    config: wranglerConfig(input),
  };
  return { artifact, digest: digestOf(artifact) };
};

/**
 * The built Worker with `config` added to its Artifact's organismd config, such
 * as its translated bindings.
 *
 * @param built - A built Worker.
 * @param config - organismd `wrangler.json` keys to add.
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
 * The built Worker serving `assets` beside its code: organismd's `assets` config
 * and the manifest, whose digests change the Worker's digest.
 *
 * @param built - A built Worker.
 * @param assets - organismd's `assets` block and the asset manifest.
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
