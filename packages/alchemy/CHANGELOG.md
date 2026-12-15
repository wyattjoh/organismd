# Changelog

## [1.0.0](https://git.trex-neon.ts.net/wyattjoh/organismd/compare/organism-alchemy-v0.12.0...organism-alchemy-v1.0.0) (2026-12-15)


### Features

* **alchemy:** delegate ingress router generation ([bccc313](https://git.trex-neon.ts.net/wyattjoh/organismd/commit/bccc3132572be07a782f662c55dfd138c9593a92))
* **alchemy:** delegate ingress router generation ([bccc313](https://git.trex-neon.ts.net/wyattjoh/organismd/commit/bccc3132572be07a782f662c55dfd138c9593a92))
* **alchemy:** refuse unsupported Containers ([15066d2](https://git.trex-neon.ts.net/wyattjoh/organismd/commit/15066d220490c3e81848f10bbce6652f532d873a))
* **alchemy:** release v1 provider ([8eb7ed3](https://git.trex-neon.ts.net/wyattjoh/organismd/commit/8eb7ed3ab0e72284a41c0525039d8579425a67bf))
* **alchemy:** remove placement weight setting ([4a3bd77](https://git.trex-neon.ts.net/wyattjoh/organismd/commit/4a3bd7797031464f9a31b6d3f23cb084b9e41ef1))
* **alchemy:** simplify Worker builds for App Config ([daa7ee1](https://git.trex-neon.ts.net/wyattjoh/organismd/commit/daa7ee1195553a355ad42f2bf6264197d3b5ba4f))
* **alchemy:** simplify Worker builds for App Config ([daa7ee1](https://git.trex-neon.ts.net/wyattjoh/organismd/commit/daa7ee1195553a355ad42f2bf6264197d3b5ba4f))
* **alchemy:** support JSON service binding props ([4e4a4dd](https://git.trex-neon.ts.net/wyattjoh/organismd/commit/4e4a4dd72cd7e0702e3c48978fe4f0d169fd6c17))
* **alchemy:** support SecretKey bindings ([24b4842](https://git.trex-neon.ts.net/wyattjoh/organismd/commit/24b484272e466cd6219043fe6ea6b2d0d1753289))
* **workerd:** advertise Commit protocol support ([07a6de9](https://git.trex-neon.ts.net/wyattjoh/organismd/commit/07a6de9a7036386b10cb8fa014febbe8621a3c7f))
* **workerd:** apply asset directives from manifests ([890a750](https://git.trex-neon.ts.net/wyattjoh/organismd/commit/890a75024cf5c7e962ead7eee9ef4874ddff291f))
* **workerd:** replace broker secrets with native Commit bindings ([1a5d6ac](https://git.trex-neon.ts.net/wyattjoh/organismd/commit/1a5d6ac46f01feade4d90fd09899466f980eeb09))
* **workers:** support Durable Object moves ([e566280](https://git.trex-neon.ts.net/wyattjoh/organismd/commit/e56628097d61fd6d3c44ba6bdd4362edc57f1b5c))
* **workflows:** support aliased Workflow bindings ([812ac28](https://git.trex-neon.ts.net/wyattjoh/organismd/commit/812ac2823bfe70c4089430863f2afa358f22b2ce))
* **workflows:** support workflow binding aliases ([84f8822](https://git.trex-neon.ts.net/wyattjoh/organismd/commit/84f8822b3f43dabbd77bf2bb5986084fd7fe9f9f))


### Bug Fixes

* acknowledge mixed App settings and Worker changes in one Commit ([8bad825](https://git.trex-neon.ts.net/wyattjoh/organismd/commit/8bad8253be57c3a0d92dcf5a38fb5d4f784b1140))
* **alchemy:** prefer explicit Website asset settings ([c14824e](https://git.trex-neon.ts.net/wyattjoh/organismd/commit/c14824e64ce295e310c169c07df76f07dc18660f))
* **alchemy:** preserve Worker redirects in the router ([d3310ff](https://git.trex-neon.ts.net/wyattjoh/organismd/commit/d3310ff55584372bc0bc87a684f31c56eee96094))
* **alchemy:** protect secret binding props ([ca3af32](https://git.trex-neon.ts.net/wyattjoh/organismd/commit/ca3af32ee0cbd467163bc677f5caea45fd98f892))
* **alchemy:** refuse standalone Containers ([742d701](https://git.trex-neon.ts.net/wyattjoh/organismd/commit/742d7012edcdfe96aa985f68e9a273113f749811))
* **alchemy:** reject unresolved service props at reconcile ([18f24c3](https://git.trex-neon.ts.net/wyattjoh/organismd/commit/18f24c3bca48745eac3830038b9b9fc371980632))
* **secrets:** reconcile late Commit secret sets ([5334cea](https://git.trex-neon.ts.net/wyattjoh/organismd/commit/5334cea0be5ddc170856e49ed8001919dd9b06b2))

## [0.12.0](https://git.trex-neon.ts.net/wyattjoh/organismd/compare/organism-alchemy-v0.11.0...organism-alchemy-v0.12.0) (2026-12-10)


### Features

* **access:** bind Worker policy metadata to gated commits ([03b1bb2](https://git.trex-neon.ts.net/wyattjoh/organismd/commit/03b1bb2d65550f9587fa1a325cff227965595491))
* **access:** enforce Worker policies at the App router ([6cb5517](https://git.trex-neon.ts.net/wyattjoh/organismd/commit/6cb55171fae9949c9dd6c93b4327c6063ec3c9f0))
* **access:** expose committed Worker policy scope ([75b76d2](https://git.trex-neon.ts.net/wyattjoh/organismd/commit/75b76d20c1d184040812c83e1f3563555697ca83))
* **alchemy:** compile closed Worker Access policies ([c691a9c](https://git.trex-neon.ts.net/wyattjoh/organismd/commit/c691a9c251ea53bae0bdcd5aa631d6c773622706))
* **alchemy:** enable tailnet Worker Access declarations ([5f27041](https://git.trex-neon.ts.net/wyattjoh/organismd/commit/5f27041c5d6b86deead58d0b6542a6ae609a6dce))
* **alchemy:** resolve declared Worker Access policies locally ([1ff9c05](https://git.trex-neon.ts.net/wyattjoh/organismd/commit/1ff9c05b9527e8106282de0849c33c1a831b6173))

## [0.11.0](https://git.trex-neon.ts.net/wyattjoh/organismd/compare/organism-alchemy-v0.10.0...organism-alchemy-v0.11.0) (2026-12-10)


### ⚠ BREAKING CHANGES

* **alchemy:** stacks must use Alchemy 2.0.0-beta.88 and Effect 4.2.

### Features

* **alchemy:** deploy Effect UI Websites ([dba8c18](https://git.trex-neon.ts.net/wyattjoh/organismd/commit/dba8c1827aa82b52c2c94e2e3201d90d52d770d0))
* **alchemy:** upgrade to Alchemy 2.0.0-beta.88 and Effect 4.2.1 ([6e211bb](https://git.trex-neon.ts.net/wyattjoh/organismd/commit/6e211bb3a69228c165b25e6cc94af4b6b6e339f5))


### Bug Fixes

* **alchemy:** build Foldkit Websites through their beta.88 source provider ([4ce1076](https://git.trex-neon.ts.net/wyattjoh/organismd/commit/4ce10768932c89d59b53d1d084bdedaaf12e3d77))
* **alchemy:** deploy Domain models in beta.88's one-class layout ([617903c](https://git.trex-neon.ts.net/wyattjoh/organismd/commit/617903c8e4d2689aa345ba3543b5fec78dd363fc))
* **alchemy:** re-export only a Worker source's own exports ([52a0944](https://git.trex-neon.ts.net/wyattjoh/organismd/commit/52a0944af2ef069ad74bc28efc5b1609a1477bd8))

## [0.10.0](https://git.trex-neon.ts.net/wyattjoh/organismd/compare/organism-alchemy-v0.9.0...organism-alchemy-v0.10.0) (2026-11-21)


### Features

* **app:** refuse env keys celld removed at App create and PATCH ([b063272](https://git.trex-neon.ts.net/wyattjoh/organismd/commit/b0632722d056457906fd8522114c72f01e6b0db5))

## [0.9.0](https://git.trex-neon.ts.net/wyattjoh/organismd/compare/organism-alchemy-v0.8.0...organism-alchemy-v0.9.0) (2026-11-15)


### ⚠ BREAKING CHANGES

* **alchemy:** Consumers must install @alchemy.run/cloudflare at 2.0.0-beta.87, replace alchemy/Cloudflare imports, and align Alchemy and Effect dependencies and overrides with Effect 4.1.4.

### Miscellaneous Chores

* **alchemy:** document the latest Alchemy compatibility boundary ([d7930ef](https://git.trex-neon.ts.net/wyattjoh/organismd/commit/d7930ef6d6b899f1268cc0d004c6c7167e6da26c))

## [0.8.0](https://git.trex-neon.ts.net/wyattjoh/organismd/compare/organism-alchemy-v0.7.0...organism-alchemy-v0.8.0) (2026-10-15)


### Features

* **alchemy:** refuse an invalid script name and cover every tagged build path (PRO-542) ([3f00abf](https://git.trex-neon.ts.net/wyattjoh/organismd/commit/3f00abfdb60f0a191714122bcebf9bc6d53cca8d))
* **alchemy:** tag every Worker's console output with its script (PRO-542) ([6ae14e3](https://git.trex-neon.ts.net/wyattjoh/organismd/commit/6ae14e3cb460295002edff92585d65c3df925c8b))
* **console:** Node memory bar against its ceiling (PRO-635) ([7f49042](https://git.trex-neon.ts.net/wyattjoh/organismd/commit/7f490424b60d27717aaf74af1eb21d71ad746eb1))
* Node memory pressure and D1 hydration in the console (PRO-601) ([5396970](https://git.trex-neon.ts.net/wyattjoh/organismd/commit/5396970a02ffdc01d72a07b7ec5d632a4a0570e9))
* per-Worker logs in the console (PRO-537) ([0e6935a](https://git.trex-neon.ts.net/wyattjoh/organismd/commit/0e6935a16fe319ba61f1748ee263cb5ebfca5efc))

## [0.7.0](https://git.trex-neon.ts.net/wyattjoh/organismd/compare/organism-alchemy-v0.6.2...organism-alchemy-v0.7.0) (2026-10-13)


### Features

* **alchemy:** key secrets digests with the stack and stage's digest key ([9c4b12b](https://git.trex-neon.ts.net/wyattjoh/organismd/commit/9c4b12b0e96b382d8cb612e7b157c687142bfbda))
* **alchemy:** stop a deploy refused by its API token's Scope with organismd's reason ([7e00a63](https://git.trex-neon.ts.net/wyattjoh/organismd/commit/7e00a6389330c5bfee553e3e2aef5dddcac29f78))
* scoped API tokens for the TCP API (PRO-406) ([d7e6913](https://git.trex-neon.ts.net/wyattjoh/organismd/commit/d7e69136f5a9aa51cf7de925d8ce7f6ca7b4d62e))


### Bug Fixes

* **state:** seal Redacted values in Alchemy State (PRO-407) ([e7f9e72](https://git.trex-neon.ts.net/wyattjoh/organismd/commit/e7f9e7275307d2baaa3d0206616d502a1df9555a))

## [0.6.2](https://git.trex-neon.ts.net/wyattjoh/organismd/compare/organism-alchemy-v0.6.1...organism-alchemy-v0.6.2) (2026-10-13)


### Bug Fixes

* **alchemy:** recover an interrupted create's App on destroy ([4a4bff9](https://git.trex-neon.ts.net/wyattjoh/organismd/commit/4a4bff9a05b505b1893694aa6eb440bccb98a80f))

## [0.6.1](https://git.trex-neon.ts.net/wyattjoh/organismd/compare/organism-alchemy-v0.6.0...organism-alchemy-v0.6.1) (2026-10-13)


### Bug Fixes

* **alchemy:** let a legacy Organism.App's primary pin the App's name ([14fd038](https://git.trex-neon.ts.net/wyattjoh/organismd/commit/14fd038ff852eb6be1f28e282fbf8cf152fd6214))
* **alchemy:** let a legacy Organism.App's primary pin the App's name ([3075ee6](https://git.trex-neon.ts.net/wyattjoh/organismd/commit/3075ee689fb8d40f435e8e32f382a5c91b615dba))

## [0.6.0](https://git.trex-neon.ts.net/wyattjoh/organismd/compare/organism-alchemy-v0.5.0...organism-alchemy-v0.6.0) (2026-10-13)


### Features

* **alchemy:** refuse changing a deployed Worker's pinned name ([9e95cf6](https://git.trex-neon.ts.net/wyattjoh/organismd/commit/9e95cf677cc02eb0c8294546c452dd8cea55acfa))
* **alchemy:** refuse changing a deployed Worker's pinned name (PRO-323) ([4ff9cbe](https://git.trex-neon.ts.net/wyattjoh/organismd/commit/4ff9cbee0dcbbb31b6c42b090dbf51fd1b9e90d1))
* ship map-over-focus console and scoped storage credentials ([f857bb4](https://git.trex-neon.ts.net/wyattjoh/organismd/commit/f857bb445cf510f216c8d7a27dd918ecf52a25fe))
* **storage:** scope credentials per app ([6198e02](https://git.trex-neon.ts.net/wyattjoh/organismd/commit/6198e02df3a9aae71bd8015bec552fd0f7f37f8b))


### Bug Fixes

* **ci:** give each pull request its own test concurrency group ([9e4b858](https://git.trex-neon.ts.net/wyattjoh/organismd/commit/9e4b858e246819a805146c4eeb79ec5d803fa45d))

## [0.5.0](https://git.trex-neon.ts.net/wyattjoh/organismd/compare/organism-alchemy-v0.4.0...organism-alchemy-v0.5.0) (2026-10-13)


### ⚠ BREAKING CHANGES

* **alchemy:** make the Worker the deploy unit (PRO-246)
* **alchemy:** `Organism.App` is removed. Upgrade organismd first, then the package. To keep an App's Prefix, data and Durable Objects, pin the Worker the App served first to the App's name (`name`), move the App's props onto the Worker (`memoryMb`/`placementWeight` to `organism`, `env` to `organism.nodeEnv`, `tailscale.tags` to `organism.tailscale.tags`, `public.hostname` to `domain`; Worker Services follow `workersDev`), and run `alchemy deploy --adopt`. See README "Migrating from `Organism.App`".

### Features

* **alchemy:** Commit components with several roots once per deploy ([d4835a2](https://git.trex-neon.ts.net/wyattjoh/organismd/commit/d4835a2e501d07ccecb53e52bb28fcb40d050574))
* **alchemy:** deploy a lone Worker as its own App ([d84f42a](https://git.trex-neon.ts.net/wyattjoh/organismd/commit/d84f42ab367d5f05ca6e817d6c695147c5e29683))
* **alchemy:** deploy assets-only Workers (Vite SPA, Foldkit, StaticSite) ([beda00d](https://git.trex-neon.ts.net/wyattjoh/organismd/commit/beda00d0736d608b3832a3cb7c8e73ad66a437d9))
* **alchemy:** deploy Astro Websites through their source provider ([1269184](https://git.trex-neon.ts.net/wyattjoh/organismd/commit/1269184521b3ee1b5448f2dd02103b5bb5c6bd8e))
* **alchemy:** deploy Vite Websites (TanStack Start, React Router) ([7ecebbc](https://git.trex-neon.ts.net/wyattjoh/organismd/commit/7ecebbcf6f9f90b01b1ba84425a65bbe6476014c))
* **alchemy:** deploy Workers joined by service bindings as one App ([29e66ed](https://git.trex-neon.ts.net/wyattjoh/organismd/commit/29e66edee1dd6d23e1735a563e5122e8e61c784d))
* **alchemy:** make the Worker the deploy unit (PRO-246) ([a607de3](https://git.trex-neon.ts.net/wyattjoh/organismd/commit/a607de3e9650c9851f2226fc8ff1d418988a3618))
* **alchemy:** organism settings on Worker props ([be7c1eb](https://git.trex-neon.ts.net/wyattjoh/organismd/commit/be7c1ebc9624c82f699fe504bc764568eba0121c))
* **alchemy:** refuse moving deployed Workers between Apps and detach removed members ([7e87d66](https://git.trex-neon.ts.net/wyattjoh/organismd/commit/7e87d664518d1096cc5efdb84a0e34fca504e202))
* **alchemy:** remove Organism.App; the Worker is the deploy unit ([a09407b](https://git.trex-neon.ts.net/wyattjoh/organismd/commit/a09407b3f754b41879b6ac7b3cf82c2bdc9b0356))
* **alchemy:** resolve Worker.URL to the Worker's own URL before the build ([e06a41e](https://git.trex-neon.ts.net/wyattjoh/organismd/commit/e06a41e9ea77e5c70a9542fe2942c555179a56a4))
* **alchemy:** serve a lone Worker's domain as its public hostnames ([e8b0f6a](https://git.trex-neon.ts.net/wyattjoh/organismd/commit/e8b0f6a2d730d05144bad9c49941b50568bb9ee1))
* take an App over with --adopt ([fb0ac98](https://git.trex-neon.ts.net/wyattjoh/organismd/commit/fb0ac98a8532b6d90ec8c04615f80377a6f71b05))


### Bug Fixes

* **alchemy:** route members' public hostnames and report members' own URLs ([cd6e3d1](https://git.trex-neon.ts.net/wyattjoh/organismd/commit/cd6e3d1f96650ba3538e8cfa3366370c432757fb))
* **ci:** detect an already-published Alchemy version from the package document ([8169fde](https://git.trex-neon.ts.net/wyattjoh/organismd/commit/8169fde06ecd06b90c3cc548b4cbc8ea766336ad))

## [0.4.0](https://git.trex-neon.ts.net/wyattjoh/organismd/compare/organism-alchemy-v0.3.0...organism-alchemy-v0.4.0) (2026-10-11)


### Features

* show every Worker of a multi-Worker App ([e9fc1a7](https://git.trex-neon.ts.net/wyattjoh/organismd/commit/e9fc1a7a11beb53591e442b7000bbce0d094a0cc))

## [0.3.0](https://git.trex-neon.ts.net/wyattjoh/organismd/compare/organism-alchemy-v0.2.1...organism-alchemy-v0.3.0) (2026-10-11)


### Features

* **alchemy:** allow worker_loader bindings ([cdd5b46](https://git.trex-neon.ts.net/wyattjoh/organismd/commit/cdd5b46df096de63879af0ea2e134c3bf33fd4f4))
* **alchemy:** allow worker_loader bindings ([857635d](https://git.trex-neon.ts.net/wyattjoh/organismd/commit/857635dec3c51437c3e9e12b81f30209ba5fe882))

## [0.2.1](https://git.trex-neon.ts.net/wyattjoh/organismd/compare/organism-alchemy-v0.2.0...organism-alchemy-v0.2.1) (2026-10-11)


### Bug Fixes

* **ci:** write the publish .npmrc where Bun reads it ([359a02e](https://git.trex-neon.ts.net/wyattjoh/organismd/commit/359a02ef92d9365ec1fc7e97d0613d46603819de))

## [0.2.0](https://git.trex-neon.ts.net/wyattjoh/organismd/compare/organism-alchemy-v0.1.0...organism-alchemy-v0.2.0) (2026-10-11)


### Features

* **alchemy:** prepare Bun source package for Forgejo registry ([fb20191](https://git.trex-neon.ts.net/wyattjoh/organismd/commit/fb20191399b8e74942b946b1360fefe8b6bbdf56))
* **alchemy:** publish provider through automated Forgejo releases ([cda3094](https://git.trex-neon.ts.net/wyattjoh/organismd/commit/cda3094860d55598d12fb43ba411cf02c774bb44))
