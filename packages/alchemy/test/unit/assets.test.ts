import { describe, expect, test } from "bun:test";
import { createHash } from "node:crypto";
import { mkdirSync, mkdtempSync, rmSync, symlinkSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { BunServices } from "@effect/platform-bun";
import * as Effect from "effect/Effect";
import { readSiteAssets, stageAssets } from "../../src/assets.ts";
import { siteOf } from "../../src/worker.ts";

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

/**
 * The failure reading `assets` ends with, as text, or `undefined`.
 */
const refusal = async (assets: Parameters<typeof readSiteAssets>[0]) => {
  const exit = await Effect.runPromiseExit(
    readSiteAssets(assets).pipe(Effect.provide(BunServices.layer)) as any,
  );
  return exit._tag === "Failure" ? String(exit.cause) : undefined;
};

const read = (assets: Parameters<typeof readSiteAssets>[0]) =>
  Effect.runPromise(readSiteAssets(assets).pipe(Effect.provide(BunServices.layer)) as any) as any;

describe("siteOf", () => {
  test("prefers Website asset props over build defaults", async () => {
    const directory = site({ "index.html": "<h1>hi</h1>" });
    try {
      const assets = await Effect.runPromise(
        siteOf(
          { vite: {}, assets: { notFoundHandling: "none" } },
          {
            assets: directory,
            assetsConfig: {
              notFoundHandling: "single-page-application",
              htmlHandling: "drop-trailing-slash",
            },
          },
        ).pipe(Effect.provide(BunServices.layer)),
      );
      expect(assets?.config).toEqual({
        binding: "ASSETS",
        html_handling: "drop-trailing-slash",
        not_found_handling: "none",
      });
    } finally {
      rmSync(directory, { recursive: true, force: true });
    }
  });
});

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

describe("readSiteAssets and symbolic links", () => {
  // A file outside the asset directory that a link would publish.
  const outside = site({ "secret.txt": "the secret" });
  const secret = path.join(outside, "secret.txt");

  test("refuses a file linked from outside the directory", async () => {
    const directory = site({ "index.html": "hi" });
    symlinkSync(secret, path.join(directory, "secret.txt"));
    expect(await refusal(directory)).toContain("secret.txt is a symbolic link");
  });

  test("refuses a linked _headers or _redirects", async () => {
    for (const name of ["_headers", "_redirects", ".assetsignore"]) {
      const directory = site({ "index.html": "hi" });
      symlinkSync(secret, path.join(directory, name));
      expect(await refusal(directory)).toContain(`${name} is a symbolic link`);
    }
  });

  test("refuses a linked directory, and a directory that is itself a link", async () => {
    const directory = site({ "index.html": "hi" });
    symlinkSync(outside, path.join(directory, "more"));
    expect(await refusal(directory)).toContain("more is a symbolic link");

    const link = path.join(site({}), "public");
    symlinkSync(site({ "index.html": "hi" }), link);
    expect(await refusal(link)).toContain("public is a symbolic link");
  });

  test("refuses a special file", async () => {
    const directory = site({ "index.html": "hi" });
    Bun.spawnSync(["mkfifo", path.join(directory, "pipe")]);
    expect(await refusal(directory)).toContain("pipe is a special file");
  });

  test("refuses a file swapped for a link before its body is staged", async () => {
    const directory = site({ "index.html": "hi" });
    const assets = await read(directory);
    rmSync(path.join(directory, "index.html"));
    symlinkSync(secret, path.join(directory, "index.html"));
    const staged: string[] = [];
    const client = {
      missingAssets: (digests: string[]) => Effect.succeed(digests),
      stageAsset: (_: string, body: Uint8Array) =>
        Effect.sync(() => {
          staged.push(new TextDecoder().decode(body));
        }),
    } as any;
    const exit = await Effect.runPromiseExit(stageAssets(client, assets));
    expect(exit._tag).toBe("Failure");
    expect(String((exit as any).cause)).toContain("UnsafeAssetError");
    expect(staged).toEqual([]);
  });
});
