# Changelog

## [2.0.0](https://github.com/wyattjoh/organismd/compare/organism-alchemy-v1.0.1...organism-alchemy-v2.0.0) (2027-01-02)


### ⚠ BREAKING CHANGES

* a Worker's `anchor` attribute is now `primary`, and organismd reports the Worker role `primary` instead of `anchor`.

### Features

* **alchemy:** let the console's stack keep its own observer token ([fc6cc2a](https://github.com/wyattjoh/organismd/commit/fc6cc2a3f74cec0a89ddce5b8addc17428111428))
* **alchemy:** send the git commit with each deploy ([250a9d1](https://github.com/wyattjoh/organismd/commit/250a9d195283e5e7f57b8472cec5c2b2c03b5cad))
* **alchemy:** set an App's tailnet tags ([3cc4854](https://github.com/wyattjoh/organismd/commit/3cc4854ba725edf851dfcb7753d9236f40e5e0ee))
* **apps:** protect an App from deletion ([735ac70](https://github.com/wyattjoh/organismd/commit/735ac70f5ec7ef5f8b52875d25a02e970c47b165))
* **apps:** warn when an App passes its storage limit ([3443734](https://github.com/wyattjoh/organismd/commit/3443734c7fcf72c410c342adf0604d32e418f0cf))
* **metrics:** let an App turn request recording off ([c0ef5a8](https://github.com/wyattjoh/organismd/commit/c0ef5a84f8dc985cebc89c358514f39b4911f4ae))
* **outbound:** let a stack declare the tailnet destinations of its App ([f1ceec7](https://github.com/wyattjoh/organismd/commit/f1ceec79f09233bc62a8ff16697f3718f8f32ac4))
* **tailscale:** run a Tailscale machine for each new App ([c2617d3](https://github.com/wyattjoh/organismd/commit/c2617d3a13843f242f5334b2a97d9ef3eda6e973))
* **workerd:** update workerd to 1.20261229.1 ([4e6a8be](https://github.com/wyattjoh/organismd/commit/4e6a8bece61d6b414c2112deaae23ed68284ffcd))


### Bug Fixes

* **alchemy:** keep a protected App nameable and let deploy tokens set protect ([c1e42f3](https://github.com/wyattjoh/organismd/commit/c1e42f3ff727c8f046544c1e6122168eaf7e1b37))
* **alchemy:** keep every Worker's state when a protected App's destroy is refused ([3a8782c](https://github.com/wyattjoh/organismd/commit/3a8782c4cc520ba06d4df8a52a6944c05d56016c))
* **alchemy:** let a deploy remove one Worker from a protected App ([9bf28db](https://github.com/wyattjoh/organismd/commit/9bf28dbee8b989e9b2d189734f53ba3dbaaba8b1))
* **alchemy:** name a git commit only when it is what was built ([258ed87](https://github.com/wyattjoh/organismd/commit/258ed8780e9f54382fb51ab7f2761160286ffad5))
* **alchemy:** refuse a bad storage warning limit before a deploy commits ([7b89ca0](https://github.com/wyattjoh/organismd/commit/7b89ca0ea1d7f68abf7142656e8929c0c2046fd8))
* **alchemy:** refuse a bad storage warning limit that another resource gives ([29db732](https://github.com/wyattjoh/organismd/commit/29db732b43fcab4bf30affd2b432651084ec75f3))
* **console:** answer 404 for a missing asset ([a5681c1](https://github.com/wyattjoh/organismd/commit/a5681c1f83fdf58085062435ea86f97787bffc30))
* **supervisor:** give an App only a port block with both slots free ([5c7359b](https://github.com/wyattjoh/organismd/commit/5c7359b0954b570a4f59a089dae958834e79e870))
* **tailscale:** start a machine whose restore a failed delete ended ([a89250e](https://github.com/wyattjoh/organismd/commit/a89250e1bd273870dca2735fbf5c08479261223a))


### Performance Improvements

* **console:** let browsers cache the hashed assets ([0ba2029](https://github.com/wyattjoh/organismd/commit/0ba20293126a39b07731a88058f05fca8b088be7))


### Code Refactoring

* call the anchor Worker the primary Worker ([5d7ba20](https://github.com/wyattjoh/organismd/commit/5d7ba2082ddaaca3b0bfac672a97a7874e308291))

## [1.0.1](https://github.com/wyattjoh/organismd/compare/organism-alchemy-v1.0.0...organism-alchemy-v1.0.1) (2026-12-31)


### Bug Fixes

* **alchemy:** bind an App to its stack only under a Stack lease ([3bccf7a](https://github.com/wyattjoh/organismd/commit/3bccf7ab69eb3b862d00abe8991c5ba4680d9233))
* **alchemy:** Commit an App whenever its members change ([5d16224](https://github.com/wyattjoh/organismd/commit/5d16224f36d41eaa7dd1fdc559679d1688c264a0))
* **alchemy:** count only waits through Workers and refuse waits in a cycle ([7cb59ab](https://github.com/wyattjoh/organismd/commit/7cb59ab6754c5d37bd28e3a497a15d3a6d02595b))
* **alchemy:** let a callee read a root when another root waits on it ([252fb02](https://github.com/wyattjoh/organismd/commit/252fb027ebdc46f6a986b3a7ab28509e894007db))
* **alchemy:** let callees bind each other by name ([62c8797](https://github.com/wyattjoh/organismd/commit/62c8797d0e459da317c2a702310dfa9f581cec25))
* **alchemy:** order a callee bound by any expression naming it ([fe3ec4a](https://github.com/wyattjoh/organismd/commit/fe3ec4abe662845f872fa22a0223fc55ff8eea23))
* **alchemy:** publish the provider to public npm from GitHub ([cb2391c](https://github.com/wyattjoh/organismd/commit/cb2391c24cda77a5ed0ef1199fab1b5248193fcd))
* **alchemy:** refuse a queue sent to from one App and consumed in another ([26347e2](https://github.com/wyattjoh/organismd/commit/26347e257e003b9ce074b009a6f896fa8ae3affa))
* **console:** run the console on its own observer token ([74f74f7](https://github.com/wyattjoh/organismd/commit/74f74f7fc4527f38b07f6f46ff39fc8dbfcd59a3))
* refuse a leased change to an App no stack manages ([3c75678](https://github.com/wyattjoh/organismd/commit/3c75678a8c4b04b53b31bc1d98f4782e16962a70))
* **state:** bound State writes and check the Stack lease before sealing ([98b42f4](https://github.com/wyattjoh/organismd/commit/98b42f40147aaae73770bc820490735bf791f336))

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
