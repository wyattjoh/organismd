---
paths:
  - "src/artifact/assets.rs"
  - "src/supervisor/assets.rs"
  - "packages/alchemy/src/assets.ts"
  - "packages/alchemy/src/worker.ts"
  - "packages/alchemy/test/stack/assets.test.ts"
---

# Assets

Keep asset validation, content addressing and upload behavior consistent across the provider and daemon. See [Alchemy](alchemy.md) for Worker build and staging context.

Static assets follow celld's documented support (`.claude/references/celld/docs/services/static-assets.md`). A Worker's `assets` prop is read the way Alchemy's stock provider reads it (`Cloudflare.readAssets`: `.assetsignore`, `base`, and `_headers`/`_redirects` from the props or the directory) by `packages/alchemy/src/assets.ts`, and its routing config becomes celld's `assets` block (`html_handling`, `not_found_handling`, `run_worker_first`) with the binding always `ASSETS`, as the stock provider binds it; `checks.ts` refuses `serveDirectly` and `runWorkerFirst` routes celld would refuse, and assets-only Workers (no `main`) are not supported. A Vite Website's assets are the client directory its source built, read the same way with its `assets` config. A Worker with assets in a routed App serves them itself ahead of its code (`assetsFirst` in `src/build.ts`), since celld serves assets only for the router there. The asset tree may hold only directories and regular files, as `celld deploy` requires: it is walked without following links and a symbolic link or special file anywhere in it (the directory, `_headers`, `_redirects` and `.assetsignore` included) is refused, because organismd materializes regular files and celld could no longer catch one; each body is read with `O_NOFOLLOW` and refused unless it is the very file (device and inode) the walk found. The Artifact carries only a manifest (`assets`: each file's path, SHA-256 and size, `src/artifact/assets.rs`, held to celld's limits: 20,000 files, 25 MiB each, 1 GiB in total) beside `config.assets`; the bodies never ride in the Artifact or in Alchemy's state, which records only their digest as `hash.assets`. Before staging the Artifact, the Worker provider asks `POST /artifacts/assets/missing` (`{"digests": […]}` answers `{"missing": […]}`) and sends only those bodies with `PUT /artifacts/assets/{sha256}` (raw body, at most 25 MiB, refused with 400 unless it matches the digest), which organismd keeps content-addressed at `_organism/artifacts/assets/{sha256}` (`src/supervisor/assets.rs`). `POST /artifacts` answers 409 naming the bodies it lacks. A Commit writes each body, checked against its digest, into the project's `assets/` directory, which the generated `assets.directory` names, and `celld deploy` uploads them into the App's Prefix.
