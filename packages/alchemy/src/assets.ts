// A Worker's static assets for an Organism: read the way Alchemy's stock
// provider reads them (`.assetsignore`, `base`, `_headers` and `_redirects`),
// described in the Artifact by path, digest and size, and served by workerd
// with the documented `assets` config and `ASSETS` binding. The bodies never
// ride in the Artifact or in Alchemy's state; they are staged with organismd
// on their own, content-addressed, and only the ones it lacks are sent.
//
// Like the daemon, which never sees the directory itself, the asset tree
// may hold only directories and regular files: a symbolic link could publish
// a file from outside it. The tree is walked without following links, and
// each body is read by opening it without following one and checking it is
// the very file the walk found, so a link swapped in afterwards is refused.

import { createHash } from "node:crypto";
import {
  closeSync,
  constants,
  fstatSync,
  lstatSync,
  openSync,
  readdirSync,
  readSync,
} from "node:fs";
import path from "node:path";
import * as Cloudflare from "@alchemy.run/cloudflare";
import * as Data from "effect/Data";
import * as Effect from "effect/Effect";
import type { AssetEntry, Client } from "./client.ts";

/**
 * organismd's limit on a Deployment's assets in total.
 */
const MAX_TOTAL_BYTES = 1024 * 1024 * 1024;

/**
 * How many asset bodies are sent to organismd at once.
 */
const UPLOAD_CONCURRENCY = 4;

/**
 * A regular file the walk found, by its device and inode.
 */
type Identity = { dev: bigint; ino: bigint };

/**
 * Where an asset body comes from: a file the walk found, or text such as
 * `_headers` from the Worker's props.
 */
type Source = { file: string; identity: Identity } | { text: string };

/**
 * An asset directory organismd can't deploy.
 */
export class UnsafeAssetError extends Data.TaggedError("UnsafeAssetError")<{
  readonly message: string;
}> {}

/**
 * A Worker's assets: organismd's `assets` config, the Artifact's manifest, and
 * where each digest's body is read from.
 */
export type SiteAssets = {
  config: Record<string, unknown>;
  files: AssetEntry[];
  sources: Map<string, Source>;
};

const sha256 = (body: Uint8Array | string) => createHash("sha256").update(body).digest("hex");

/**
 * Every regular file under `directory`, by its path relative to it, walked
 * without following links. Throws on a symbolic link or special file,
 * including the directory itself.
 */
const walk = (directory: string) => {
  const files = new Map<string, Identity>();
  const visit = (absolute: string, relative: string) => {
    const stat = lstatSync(absolute, { bigint: true });
    const shown = relative === "" ? directory : `${directory}/${relative}`;
    if (stat.isSymbolicLink()) {
      throw new Error(
        `${shown} is a symbolic link; an asset directory holds only files and directories`,
      );
    }
    if (stat.isFile()) {
      files.set(relative, { dev: stat.dev, ino: stat.ino });
      return;
    }
    if (!stat.isDirectory()) {
      throw new Error(
        `${shown} is a special file; an asset directory holds only files and directories`,
      );
    }
    for (const name of readdirSync(absolute)) {
      visit(path.join(absolute, name), relative === "" ? name : `${relative}/${name}`);
    }
  };
  visit(directory, "");
  return files;
};

/**
 * The body of a file the walk found, opened without following a link and
 * refused unless it is still that same regular file.
 */
const readFound = (file: string, identity: Identity): Uint8Array => {
  const fd = openSync(file, constants.O_RDONLY | constants.O_NOFOLLOW);
  try {
    const stat = fstatSync(fd, { bigint: true });
    if (!stat.isFile() || stat.dev !== identity.dev || stat.ino !== identity.ino) {
      throw new Error(`${file} changed while the assets were read`);
    }
    const body = new Uint8Array(Number(stat.size));
    let read = 0;
    while (read < body.byteLength) {
      const count = readSync(fd, body, read, body.byteLength - read, read);
      if (count === 0) {
        throw new Error(`${file} changed while the assets were read`);
      }
      read += count;
    }
    return body;
  } finally {
    closeSync(fd);
  }
};

const bodyOf = (source: Source): Uint8Array =>
  "file" in source
    ? readFound(source.file, source.identity)
    : new TextEncoder().encode(source.text);

/**
 * Runs a synchronous file read, failing with {@link UnsafeAssetError}.
 */
const attempt = <A>(read: () => A) =>
  Effect.try({
    try: read,
    catch: (error) =>
      new UnsafeAssetError({
        message: `Organism: ${error instanceof Error ? error.message : String(error)}`,
      }),
  });

/**
 * organismd's `assets` block for Alchemy's asset routing config. The binding is
 * always `ASSETS`, as the stock provider binds it.
 */
const wranglerConfig = (config: Cloudflare.AssetsConfig | undefined) => ({
  binding: "ASSETS",
  ...(config?.htmlHandling === undefined ? {} : { html_handling: config.htmlHandling }),
  ...(config?.notFoundHandling === undefined
    ? {}
    : { not_found_handling: config.notFoundHandling }),
  ...(config?.runWorkerFirst === undefined || config.runWorkerFirst === false
    ? {}
    : { run_worker_first: config.runWorkerFirst }),
});

/**
 * Reads the Worker's `assets` prop: every file Alchemy would upload, plus
 * `_headers` and `_redirects` (the props' own, else the directory's), which
 * organismd reads from the asset directory.
 *
 * @param assets - The Worker's `assets` prop.
 * @returns The assets, or fails when they exceed organismd's limits.
 */
export const readSiteAssets = Effect.fn("Organism.readSiteAssets")(function* (
  assets: Cloudflare.WorkerAssetsConfig,
) {
  const props: Cloudflare.AssetsProps =
    typeof assets === "string"
      ? { directory: assets }
      : (({ hash: _hash, ...props }) => props)(assets as Cloudflare.AssetsWithHash);
  const directory = path.resolve(props.directory);
  const found = yield* attempt(() => walk(directory));
  // `_headers` and `_redirects` come from the walk too, so readAssets's own
  // reads of them, which follow links, are never used.
  const directive = (name: string) => {
    const identity = found.get(name);
    return identity === undefined
      ? undefined
      : new TextDecoder().decode(readFound(path.join(directory, name), identity));
  };
  const directives = yield* attempt(() => ({
    headers: props.headers ?? directive("_headers"),
    redirects: props.redirects ?? directive("_redirects"),
  }));
  const read = yield* Cloudflare.readAssets({
    ...props,
    ...(directives.headers === undefined ? {} : { headers: directives.headers }),
    ...(directives.redirects === undefined ? {} : { redirects: directives.redirects }),
  });
  // Manifest keys carry `base`; the files are on disk without it.
  const onDisk = (name: string) =>
    read.pathPrefix && name.startsWith(`${read.pathPrefix}/`)
      ? name.slice(read.pathPrefix.length)
      : name;
  const sources = new Map<string, Source>();
  const files: AssetEntry[] = [];
  const add = (name: string, source: Source) => {
    const body = bodyOf(source);
    const digest = sha256(body);
    sources.set(digest, source);
    files.push({ path: name.replace(/^\/+/, ""), sha256: digest, size: body.byteLength });
  };
  yield* attempt(() => {
    for (const name of Object.keys(read.manifest)) {
      const relative = onDisk(name).replace(/^\/+/, "");
      const identity = found.get(relative);
      if (identity === undefined) {
        throw new Error(`${directory}/${relative} changed while the assets were read`);
      }
      add(name, { file: path.join(directory, relative), identity });
    }
    if (directives.headers !== undefined) {
      add("_headers", { text: directives.headers });
    }
    if (directives.redirects !== undefined) {
      add("_redirects", { text: directives.redirects });
    }
  });
  const total = files.reduce((sum, file) => sum + file.size, 0);
  if (total > MAX_TOTAL_BYTES) {
    return yield* Effect.fail(
      new Cloudflare.TooManyAssetsError({
        message: `Assets in ${props.directory} total ${total} bytes; an Organism deploys at most 1 GiB`,
        directory: props.directory,
        count: files.length,
      }),
    );
  }
  return {
    config: wranglerConfig(read.config),
    files: files.sort((a, b) => (a.path < b.path ? -1 : a.path > b.path ? 1 : 0)),
    sources,
  } satisfies SiteAssets;
});

/**
 * Stages every asset body organismd doesn't hold yet.
 *
 * @param client - The organismd client.
 * @param assets - The Worker's assets.
 */
export const stageAssets = Effect.fn("Organism.stageAssets")(function* (
  client: Client,
  assets: SiteAssets,
) {
  const missing = yield* client.missingAssets([...assets.sources.keys()]);
  yield* Effect.forEach(
    missing,
    (digest) =>
      attempt(() => bodyOf(assets.sources.get(digest) as Source)).pipe(
        Effect.flatMap((body) => client.stageAsset(digest, body)),
      ),
    { concurrency: UPLOAD_CONCURRENCY, discard: true },
  );
});
