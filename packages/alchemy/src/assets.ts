// A Worker's static assets for an Organism: read the way Alchemy's stock
// provider reads them (`.assetsignore`, `base`, `_headers` and `_redirects`),
// described in the Artifact by path, digest and size, and served by celld
// with the documented `assets` config and `ASSETS` binding. The bodies never
// ride in the Artifact or in Alchemy's state; they are staged with organismd
// on their own, content-addressed, and only the ones it lacks are sent.

import { createHash } from "node:crypto";
import { readFileSync } from "node:fs";
import path from "node:path";
import * as Cloudflare from "alchemy/Cloudflare";
import * as Effect from "effect/Effect";
import type { AssetEntry, Client } from "./client.ts";

/**
 * celld's limit on a Deployment's assets in total.
 */
const MAX_TOTAL_BYTES = 1024 * 1024 * 1024;

/**
 * How many asset bodies are sent to organismd at once.
 */
const UPLOAD_CONCURRENCY = 4;

/**
 * Where an asset body comes from: a file, or text such as `_headers` from
 * the Worker's props.
 */
type Source = { file: string } | { text: string };

/**
 * A Worker's assets: celld's `assets` config, the Artifact's manifest, and
 * where each digest's body is read from.
 */
export type SiteAssets = {
  config: Record<string, unknown>;
  files: AssetEntry[];
  sources: Map<string, Source>;
};

const sha256 = (body: Uint8Array | string) => createHash("sha256").update(body).digest("hex");

const bodyOf = (source: Source): Uint8Array =>
  "file" in source ? readFileSync(source.file) : new TextEncoder().encode(source.text);

/**
 * celld's `assets` block for Alchemy's asset routing config. The binding is
 * always `ASSETS`, as the stock provider binds it.
 */
const celldConfig = (config: Cloudflare.AssetsConfig | undefined) => ({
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
 * celld reads from the asset directory.
 *
 * @param assets - The Worker's `assets` prop.
 * @returns The assets, or fails when they exceed celld's limits.
 */
export const readSiteAssets = Effect.fn("Organism.readSiteAssets")(function* (
  assets: Cloudflare.WorkerAssetsConfig,
) {
  const props: Cloudflare.AssetsProps =
    typeof assets === "string"
      ? { directory: assets }
      : (({ hash: _hash, ...props }) => props)(assets as Cloudflare.AssetsWithHash);
  const read = yield* Cloudflare.readAssets(props);
  const directory = path.resolve(read.directory);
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
  for (const name of Object.keys(read.manifest)) {
    add(name, { file: path.join(directory, onDisk(name)) });
  }
  const headers = read.config?.headers;
  const redirects = read.config?.redirects;
  if (headers !== undefined) {
    add("_headers", { text: headers });
  }
  if (redirects !== undefined) {
    add("_redirects", { text: redirects });
  }
  const total = files.reduce((sum, file) => sum + file.size, 0);
  if (total > MAX_TOTAL_BYTES) {
    return yield* Effect.fail(
      new Cloudflare.TooManyAssetsError({
        message: `Assets in ${props.directory} total ${total} bytes; celld deploys at most 1 GiB`,
        directory: props.directory,
        count: files.length,
      }),
    );
  }
  return {
    config: celldConfig(read.config),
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
    (digest) => client.stageAsset(digest, bodyOf(assets.sources.get(digest) as Source)),
    { concurrency: UPLOAD_CONCURRENCY, discard: true },
  );
});
