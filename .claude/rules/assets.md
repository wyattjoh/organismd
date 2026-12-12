---
paths:
  - "src/artifact/assets.rs"
  - "src/supervisor/assets.rs"
  - "src/supervisor/commit/candidate.rs"
  - "src/workerd/config.rs"
  - "tests/workerd_activation.rs"
  - "packages/alchemy/src/assets.ts"
  - "packages/alchemy/src/worker.ts"
  - "packages/alchemy/test/stack/assets.test.ts"
---

# Assets

Keep asset validation, content addressing and upload behavior consistent across the provider and daemon. See [Alchemy](alchemy.md) for Worker build and staging context.

For workerd, the generated public router targets the member's `<script>-assets` service when the Artifact declares `config.assets`, whether or not it has a JS module or names an asset binding. A default service binding to a module-less App member also targets that generated assets service; there is no named Worker entrypoint to select. Keep the backing Worker's `ASSETS` binding conditional on the Artifact explicitly naming it. `first_commit_routes_assets_without_an_env_binding` exercises this through the public socket.

Only exact root `_headers` and `_redirects` manifest entries feed `AssetsService.config.headers` and `.redirects`. `write_assets` extracts strictly UTF-8 text from the same materialized, digest-verified bytes, with a 100 KiB manifest ceiling and a GET bounded to the declared length (including when a normal asset of any Worker in the App shares the digest). Prepare these bytes before stopping an accepted Instance; Roll and restore both use them in the runtime and canonical Config. Leave syntax and request behavior to native workerd. Never log the directive text or put it inline in an Artifact or Stack State. A directive change can change Version; ordinary asset body changes alone still Roll without changing Version.

Static assets on the celld compatibility path follow celld's documented support (`.claude/references/celld/docs/services/static-assets.md`). A Worker's `assets` prop is read the way Alchemy's stock provider reads it (`Cloudflare.readAssets`: `.assetsignore`, `base`, and `_headers`/`_redirects` from the props or the directory) by `packages/alchemy/src/assets.ts`, and its routing config becomes celld's `assets` block (`html_handling`, `not_found_handling`, `run_worker_first`) with the binding always `ASSETS`, as the stock provider binds it; `checks.ts` refuses `serveDirectly` and `runWorkerFirst` routes celld would refuse. A Worker with no server output (for example a static Astro or Vite site) stages no `module`, whether standalone or co-hosted. The daemon generates its assets service and routes to it without a provider shim. Nested index pages use workerd's HTML routing. Neither crons nor `runWorkerFirst` apply without a module. A Vite Website's assets are the client directory its source built, read the same way with its `assets` config. The asset tree may hold only directories and regular files, as `celld deploy` requires: it is walked without following links and a symbolic link or special file anywhere in it (the directory, `_headers`, `_redirects` and `.assetsignore` included) is refused, because organismd materializes regular files and celld could no longer catch one; each body is read with `O_NOFOLLOW` and refused unless it is the very file (device and inode) the walk found. The Artifact carries only a manifest (`assets`: each file's path, SHA-256 and size, `src/artifact/assets.rs`, held to celld's limits: 20,000 files, 25 MiB each, 1 GiB in total) beside `config.assets`; the bodies never ride in the Artifact or in Alchemy's state, which records only their digest as `hash.assets`. Before staging the Artifact, the Worker provider asks `POST /artifacts/assets/missing` (`{"digests": […]}` answers `{"missing": […]}`) and sends only those bodies with `PUT /artifacts/assets/{sha256}` (raw body, at most 25 MiB, refused with 400 unless it matches the digest), which organismd keeps content-addressed at `_organism/artifacts/assets/{sha256}` (`src/supervisor/assets.rs`). `POST /artifacts` answers 409 naming the bodies it lacks. A Commit writes each body, checked against its digest, into the materialized asset directory the generated workerd App Config points to.
