// The Organism Worker build (ADR 0004): one JavaScript module plus wasm, built
// with Alchemy's public bundle API and the cloudflare-runtime rolldown plugins
// from a generated entry that wraps the user's module.

import { createHash } from "node:crypto";
import { mkdirSync, rmSync, writeFileSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import cloudflareRolldown from "@alchemy.run/cloudflare-runtime/rolldown";
import * as Bundle from "alchemy/Bundle";
import * as Data from "effect/Data";
import * as Effect from "effect/Effect";
import type * as rolldown from "rolldown";
import { esmExternalRequirePlugin } from "rolldown/plugins";
import type { Artifact } from "./client.ts";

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
   * The Durable Object classes an Effect-native Worker exports.
   */
  durableObjects: string[];
  compatibility: { date: string; flags: string[] };
  /**
   * Cron triggers, deployed as celld's `triggers.crons`.
   */
  crons: string[];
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
export const DEFAULT_COMPATIBILITY_DATE = "2026-08-31";

// Cloudflare turns on nodejs_compat by default from this date.
const NODEJS_COMPAT_DEFAULT_ON = "2026-08-04";
// The date from which nodejs_compat selects the v2 mode ordinary Workers need.
const NODEJS_COMPAT_V2_DATE = "2024-09-23";

/**
 * The Worker's compatibility settings, with Alchemy's default date and its
 * default `nodejs_compat` flag.
 *
 * @param compatibility - The Worker's `compatibility` prop.
 * @param external - Whether the Worker is an ordinary module Worker.
 * @returns The date and flags to build and deploy with.
 */
export const compatibility = (
  compatibility: { date?: string; flags?: string[] } | undefined,
  external: boolean,
) => {
  const date = compatibility?.date ?? DEFAULT_COMPATIBILITY_DATE;
  const flags = compatibility?.flags ?? [];
  const nodejsCompat =
    flags.includes("no_nodejs_compat") ||
    flags.includes("nodejs_compat") ||
    date >= NODEJS_COMPAT_DEFAULT_ON ||
    (external && date < NODEJS_COMPAT_V2_DATE)
      ? []
      : ["nodejs_compat"];
  return { date, flags: [...flags, ...nodejsCompat] };
};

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
 * The generated entry. It is where the Entry wrapper (ADR 0005) hooks in; for
 * now it passes an ordinary Worker straight through and bridges an
 * Effect-native one as Alchemy's own entry does, adjusted for where celld
 * differs from workerd.
 */
const entrySource = (input: BuildInput) => {
  const main = JSON.stringify(toFsPath(input.main));
  if (input.external) {
    return `export * from ${main};\nexport { default } from ${main};\n`;
  }
  const doClasses = input.durableObjects;
  return [
    `import { DurableObject, WorkerEntrypoint } from "cloudflare:workers";`,
    `import { makeDurableObjectBridge, makeWorkerBridge } from "alchemy/Cloudflare/Bridge";`,
    `import entrypoint from ${main};`,
    STDIN_SHIM,
    `const meta = { entrypoint, stack: ${JSON.stringify(input.stack)} };`,
    RPC_VISIBLE,
    `export default rpcVisible(makeWorkerBridge(WorkerEntrypoint, meta));`,
    ...(doClasses.length > 0
      ? [
          `const DurableObjectBridge = makeDurableObjectBridge(DurableObject, meta);`,
          NOT_THENABLE,
          ...doClasses.map(
            (name) =>
              `export class ${name} extends notThenable(DurableObjectBridge(${JSON.stringify(name)})) {}`,
          ),
        ]
      : []),
    "",
  ].join("\n");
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
    module: { name: path.basename(module.path), content: text(module.content) },
    wasm: wasm.map((file) => ({
      name: file.path,
      content: base64(file.content),
    })),
    config: {
      compatibility_date: input.compatibility.date,
      compatibility_flags: input.compatibility.flags,
      ...(input.crons.length > 0 ? { triggers: { crons: input.crons } } : {}),
    },
  };
  return { artifact, digest: digestOf(artifact) } satisfies Built;
});

const digestOf = (artifact: Artifact) =>
  createHash("sha256").update(JSON.stringify(artifact)).digest("hex");

/**
 * The built Worker with `config` added to its Artifact's celld config, such
 * as its translated bindings, and the Co-hosted Workers it binds.
 *
 * @param built - A built Worker.
 * @param config - celld `wrangler.json` keys to add.
 * @param cohosted - The staged Artifact of each Co-hosted Worker, by script
 *   name.
 * @returns The Worker with the combined config and its new digest.
 */
export const withConfig = (
  built: Built,
  config: Record<string, unknown>,
  cohosted: Record<string, string> = {},
): Built => {
  const artifact: Artifact = {
    ...built.artifact,
    config: { ...built.artifact.config, ...config },
    ...(Object.keys(cohosted).length === 0 ? {} : { cohosted }),
  };
  return { artifact, digest: digestOf(artifact) };
};
