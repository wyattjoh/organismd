# Changelog

## [1.0.0](https://github.com/wyattjoh/organismd/compare/organism-alchemy-v0.12.0...organism-alchemy-v1.0.0) (2026-12-15)


### Features

* **alchemy:** delegate ingress router generation
* **alchemy:** refuse unsupported Containers
* **alchemy:** release v1 provider
* **alchemy:** remove placement weight setting
* **alchemy:** simplify Worker builds for App Config
* **alchemy:** support JSON service binding props
* **alchemy:** support SecretKey bindings
* **workerd:** advertise Commit protocol support
* **workerd:** apply asset directives from manifests
* **workerd:** replace broker secrets with native Commit bindings
* **workers:** support Durable Object moves
* **workflows:** support aliased Workflow bindings
* **workflows:** support workflow binding aliases


### Bug Fixes

* acknowledge mixed App settings and Worker changes in one Commit
* **alchemy:** prefer explicit Website asset settings
* **alchemy:** preserve Worker redirects in the router
* **alchemy:** protect secret binding props
* **alchemy:** refuse standalone Containers
* **alchemy:** reject unresolved service props at reconcile
* **secrets:** reconcile late Commit secret sets

## [0.12.0](https://github.com/wyattjoh/organismd/compare/organism-alchemy-v0.11.0...organism-alchemy-v0.12.0) (2026-12-10)


### Features

* **access:** bind Worker policy metadata to gated commits
* **access:** enforce Worker policies at the App router
* **access:** expose committed Worker policy scope
* **alchemy:** compile closed Worker Access policies
* **alchemy:** enable tailnet Worker Access declarations
* **alchemy:** resolve declared Worker Access policies locally

## [0.11.0](https://github.com/wyattjoh/organismd/compare/organism-alchemy-v0.10.0...organism-alchemy-v0.11.0) (2026-12-10)


### ⚠ BREAKING CHANGES

* **alchemy:** stacks must use Alchemy 2.0.0-beta.88 and Effect 4.2.

### Features

* **alchemy:** deploy Effect UI Websites
* **alchemy:** upgrade to Alchemy 2.0.0-beta.88 and Effect 4.2.1


### Bug Fixes

* **alchemy:** build Foldkit Websites through their beta.88 source provider
* **alchemy:** deploy Domain models in beta.88's one-class layout
* **alchemy:** re-export only a Worker source's own exports

## [0.10.0](https://github.com/wyattjoh/organismd/compare/organism-alchemy-v0.9.0...organism-alchemy-v0.10.0) (2026-11-21)


### Features

* **app:** refuse env keys celld removed at App create and PATCH

## [0.9.0](https://github.com/wyattjoh/organismd/compare/organism-alchemy-v0.8.0...organism-alchemy-v0.9.0) (2026-11-15)


### ⚠ BREAKING CHANGES

* **alchemy:** Consumers must install @alchemy.run/cloudflare at 2.0.0-beta.87, replace alchemy/Cloudflare imports, and align Alchemy and Effect dependencies and overrides with Effect 4.1.4.

### Miscellaneous Chores

* **alchemy:** document the latest Alchemy compatibility boundary

## [0.8.0](https://github.com/wyattjoh/organismd/compare/organism-alchemy-v0.7.0...organism-alchemy-v0.8.0) (2026-10-15)


### Features

* **alchemy:** refuse an invalid script name and cover every tagged build path (PRO-542)
* **alchemy:** tag every Worker's console output with its script (PRO-542)
* **console:** Node memory bar against its ceiling (PRO-635)
* Node memory pressure and D1 hydration in the console (PRO-601)
* per-Worker logs in the console (PRO-537)

## [0.7.0](https://github.com/wyattjoh/organismd/compare/organism-alchemy-v0.6.2...organism-alchemy-v0.7.0) (2026-10-13)


### Features

* **alchemy:** key secrets digests with the stack and stage's digest key
* **alchemy:** stop a deploy refused by its API token's Scope with organismd's reason
* scoped API tokens for the TCP API (PRO-406)


### Bug Fixes

* **state:** seal Redacted values in Alchemy State (PRO-407)

## [0.6.2](https://github.com/wyattjoh/organismd/compare/organism-alchemy-v0.6.1...organism-alchemy-v0.6.2) (2026-10-13)


### Bug Fixes

* **alchemy:** recover an interrupted create's App on destroy

## [0.6.1](https://github.com/wyattjoh/organismd/compare/organism-alchemy-v0.6.0...organism-alchemy-v0.6.1) (2026-10-13)


### Bug Fixes

* **alchemy:** let a legacy Organism.App's primary pin the App's name
* **alchemy:** let a legacy Organism.App's primary pin the App's name

## [0.6.0](https://github.com/wyattjoh/organismd/compare/organism-alchemy-v0.5.0...organism-alchemy-v0.6.0) (2026-10-13)


### Features

* **alchemy:** refuse changing a deployed Worker's pinned name
* **alchemy:** refuse changing a deployed Worker's pinned name (PRO-323)
* ship map-over-focus console and scoped storage credentials
* **storage:** scope credentials per app


### Bug Fixes

* **ci:** give each pull request its own test concurrency group

## [0.5.0](https://github.com/wyattjoh/organismd/compare/organism-alchemy-v0.4.0...organism-alchemy-v0.5.0) (2026-10-13)


### ⚠ BREAKING CHANGES

* **alchemy:** make the Worker the deploy unit (PRO-246)
* **alchemy:** `Organism.App` is removed. Upgrade organismd first, then the package. To keep an App's Prefix, data and Durable Objects, pin the Worker the App served first to the App's name (`name`), move the App's props onto the Worker (`memoryMb`/`placementWeight` to `organism`, `env` to `organism.nodeEnv`, `tailscale.tags` to `organism.tailscale.tags`, `public.hostname` to `domain`; Worker Services follow `workersDev`), and run `alchemy deploy --adopt`. See README "Migrating from `Organism.App`".

### Features

* **alchemy:** Commit components with several roots once per deploy
* **alchemy:** deploy a lone Worker as its own App
* **alchemy:** deploy assets-only Workers (Vite SPA, Foldkit, StaticSite)
* **alchemy:** deploy Astro Websites through their source provider
* **alchemy:** deploy Vite Websites (TanStack Start, React Router)
* **alchemy:** deploy Workers joined by service bindings as one App
* **alchemy:** make the Worker the deploy unit (PRO-246)
* **alchemy:** organism settings on Worker props
* **alchemy:** refuse moving deployed Workers between Apps and detach removed members
* **alchemy:** remove Organism.App; the Worker is the deploy unit
* **alchemy:** resolve Worker.URL to the Worker's own URL before the build
* **alchemy:** serve a lone Worker's domain as its public hostnames
* take an App over with --adopt


### Bug Fixes

* **alchemy:** route members' public hostnames and report members' own URLs
* **ci:** detect an already-published Alchemy version from the package document

## [0.4.0](https://github.com/wyattjoh/organismd/compare/organism-alchemy-v0.3.0...organism-alchemy-v0.4.0) (2026-10-11)


### Features

* show every Worker of a multi-Worker App

## [0.3.0](https://github.com/wyattjoh/organismd/compare/organism-alchemy-v0.2.1...organism-alchemy-v0.3.0) (2026-10-11)


### Features

* **alchemy:** allow worker_loader bindings
* **alchemy:** allow worker_loader bindings

## [0.2.1](https://github.com/wyattjoh/organismd/compare/organism-alchemy-v0.2.0...organism-alchemy-v0.2.1) (2026-10-11)


### Bug Fixes

* **ci:** write the publish .npmrc where Bun reads it

## 0.2.0 (2026-10-11)


### Features

* **alchemy:** prepare Bun source package for Forgejo registry
* **alchemy:** publish provider through automated Forgejo releases
