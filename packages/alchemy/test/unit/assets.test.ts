import { describe, expect, test } from "bun:test";
import { createHash } from "node:crypto";
import { mkdirSync, mkdtempSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { BunServices } from "@effect/platform-bun";
import * as Effect from "effect/Effect";
import { readSiteAssets } from "../../src/assets.ts";

const sha256 = (body: string) => createHash("sha256").update(body).digest("hex");

/**
 * A directory holding `files`, keyed by their paths inside it.
 */
const site = (files: Record<string, string>) => {
  const directory = mkdtempSync(path.join(tmpdir(), "organism-assets-"));
  for (const [name, body] of Object.entries(files)) {
    mkdirSync(path.dirname(path.join(directory, name)), { recursive: true });
    writeFileSync(path.join(directory, name), body);
  }
  return directory;
};

const read = (assets: Parameters<typeof readSiteAssets>[0]) =>
  Effect.runPromise(readSiteAssets(assets).pipe(Effect.provide(BunServices.layer)) as any) as any;

describe("readSiteAssets", () => {
  test("describes each file by path, digest and size, and binds ASSETS", async () => {
    const directory = site({
      "index.html": "<h1>hi</h1>",
      "css/app.css": "body {}",
      "copy.html": "<h1>hi</h1>",
      _headers: "/css/*\n  X-Test: yes\n",
      ".assetsignore": "secret.txt\n",
      "secret.txt": "nope",
    });
    const assets = await read(directory);
    expect(assets.config).toEqual({ binding: "ASSETS" });
    expect(assets.files).toEqual([
      { path: "_headers", sha256: sha256("/css/*\n  X-Test: yes\n"), size: 21 },
      { path: "copy.html", sha256: sha256("<h1>hi</h1>"), size: 11 },
      { path: "css/app.css", sha256: sha256("body {}"), size: 7 },
      { path: "index.html", sha256: sha256("<h1>hi</h1>"), size: 11 },
    ]);
    // Identical bodies are staged once.
    expect(assets.sources.size).toBe(3);
  });

  test("maps the routing config and prefers the props' _redirects", async () => {
    const directory = site({ "docs/index.html": "docs", _redirects: "/a /b 301\n" });
    const assets = await read({
      directory,
      base: "/site",
      htmlHandling: "drop-trailing-slash",
      notFoundHandling: "single-page-application",
      runWorkerFirst: ["/api/*"],
      redirects: "/old /new 302\n",
    });
    expect(assets.config).toEqual({
      binding: "ASSETS",
      html_handling: "drop-trailing-slash",
      not_found_handling: "single-page-application",
      run_worker_first: ["/api/*"],
    });
    expect(assets.files.map((file: { path: string }) => file.path)).toEqual([
      "_redirects",
      "site/docs/index.html",
    ]);
    expect(assets.files[0].sha256).toBe(sha256("/old /new 302\n"));
  });

  test("leaves run_worker_first out when it is false", async () => {
    const assets = await read({ directory: site({ "a.txt": "a" }), runWorkerFirst: false });
    expect(assets.config).toEqual({ binding: "ASSETS" });
  });
});
