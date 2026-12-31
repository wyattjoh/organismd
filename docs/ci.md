# CI and releases

Forgejo and GitHub both run CI, and only GitHub releases. `.github/workflows/` mirrors `.forgejo/workflows/` and reuses `.forgejo/actions/devenv` and `.forgejo/scripts/`; change both together. Forgejo reads only the first of `.forgejo/workflows`, `.gitea/workflows` and `.github/workflows` that exists.

## Tests on GitHub

`test.yml` needs no secrets, so pull requests from forks run it too. Require the `ci-complete` check. Hosted runners have a kernel below Landlock ABI 9, so in the `rust-` and `stacks-` shards the daemons run without the sandbox and the sandbox tests skip; leave `ORGANISM_REQUIRE_SANDBOX` unset. The `sandbox-vm` job covers the sandbox.

CI runs only what a change needs. The `scope` job reads the changed files and starts the rest:

- **Docs, skills or the website only:** no tests, on a pull request or on `main`. `scope` still checks that no real host name slipped in, and `website.yml` builds the site when `website/` or `skills/` changed.
- **Anything else in a pull request:** the shards that cover the changed files.
- **Anything else on `main`:** everything.

`.forgejo/scripts/changed-scope.sh` holds the rules. A file that no rule covers runs everything. Forgejo starts every job and skips the steps instead. CodeQL is set up in GitHub's settings, not here, so these rules don't apply to it.

Each job clears disk space in the background while it sets up, and prints `df` when its tests end. Only `main` saves caches, and GitHub keeps 10 GB of them per repository. The Nix store cache also holds `~/.cache/nix`, so devenv's inputs are not downloaded again. On GitHub, shards that compile the same things share one Cargo cache: `lint` (saved by `rust-1`), `tests` (saved by `rust-3`) and `stacks` (saved by `stacks-1`).

GitHub splits the tests into six `rust-` and six `stacks-` shards, and Forgejo into three of each. `.forgejo/scripts/test-shard.sh` holds one list of test files for each GitHub shard; a Forgejo shard runs two of them. To rebalance, move names between the lists.

### The sandbox tests

The `sandbox-vm` job builds the test binaries on the runner and runs them in a virtual machine whose kernel, from the nixpkgs in `flake.lock`, has the Landlock ABI the sandbox needs. It starts for any change that starts `rust-1`, always runs in full, and prints the kernel and the Landlock ABI. `ORGANISM_REQUIRE_SANDBOX=1` is set in the machine, so a missing sandbox fails the job. So does a missing `/dev/kvm`: GitHub offers nested virtualization on its Linux runners but does not support it officially. Nothing falls back to emulation or skips.

The job is on trial: `ci-complete` does not need it yet. The Alchemy stack tests do not run in the machine: on GitHub `worker-access.test.ts`, which needs the sandbox, skips its tests.

Run the same tests on any x86_64 Linux host with Nix and KVM, whatever its kernel:

```sh
devenv shell -- bash nix/tests/sandbox-vm.sh          # what CI runs
devenv shell -- bash nix/tests/sandbox-vm.sh sandbox  # one test binary
```

## Website deploy

`website.yml` runs on a push to `main` that changes `website/` or `skills/`, and on every release, which changes `.release-please-manifest.json`. It deploys `organismd.dev` from Forgejo when `DEPLOY_WEBSITE` is `true` there, and from GitHub only when `DEPLOY_WEBSITE` is `true` and `DEPLOY_WEBSITE_FORGE` is `github`, with the secrets `CLOUDFLARE_ACCOUNT_ID` and `CLOUDFLARE_API_TOKEN`. Nothing locks across forges, so unset `DEPLOY_WEBSITE` on Forgejo first.

## Releases

`.github/workflows/release.yml` has two parts, each off until its repository variable is `true`:

- `RELEASES_ENABLED`: release-please opens a release pull request for Conventional Commits that change `packages/alchemy`. Merging it creates the `organism-alchemy-vX.Y.Z` tag and GitHub release.
- `NPM_PUBLISH`: publishes `@wyattjoh/organism-alchemy` to public npm with trusted publishing, after a release, or for an existing tag:

  ```sh
  gh workflow run release.yml -f tag=organism-alchemy-vX.Y.Z
  ```

It runs only from `main`, for a tag whose commit is on `main`. Dependencies run only in the `check` job; `pack` builds the tarball from a fresh checkout without installing them, and only `publish` has the publishing identity.

`.github/scripts/npm-release.sh` refuses a tarball whose name, version or registry is wrong, and skips a version already on npm. To retry a failed publish, dispatch the workflow with the tag; it uses the scripts on `main`. npm refuses to publish a version lower than `latest`.

npm generates provenance only when the repository and package are public. While the repository is private, publishing works and the version has no provenance; it cannot be added later.

A release pull request opened with `GITHUB_TOKEN` does not start `test.yml`; close and reopen it.

### Turn releases on

Versions up to 1.0.0 are only in the private Forgejo registry. The first version on npm is the next one.

GitHub already has the older tags, a release for `organism-alchemy-v1.0.0` as release-please's starting point, an `npm` environment limited to `main`, a ruleset that stops release tags from being moved or deleted, and permission for Actions to open pull requests.

1. Make the repository public.
2. Add yourself as a required reviewer of the `npm` environment. GitHub does not offer that for a private repository on this plan.
3. Create the package on npm, since a trusted publisher can only be added to an existing one. Staging it is enough: npm shows a `0.0.0-stage` placeholder, and the staged code stays hidden until someone approves it. From a checkout of `main`, with npm 11.15 or newer:

   ```sh
   npm login
   (cd packages/alchemy && bun pm pack --ignore-scripts --destination /tmp/organism-stage)
   npm stage publish /tmp/organism-stage/wyattjoh-organism-alchemy-X.Y.Z.tgz --access public
   ```

4. Add the trusted publisher, which asks for two-factor confirmation:

   ```sh
   npm trust github @wyattjoh/organism-alchemy --repo wyattjoh/organismd \
     --file release.yml --env npm --allow-publish
   ```

   It expires unless it publishes within 2 days, and a skipped version does not count. If it expires, delete it and add it again.
5. Set `RELEASES_ENABLED` and `NPM_PUBLISH` to `true`, then merge the open release pull request. GitHub publishes that version.
6. Reject the staged version, so nobody approves it later: `npm stage list @wyattjoh/organism-alchemy`, then `npm stage reject <stage-id>`.
