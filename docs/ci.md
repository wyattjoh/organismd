# CI and releases

Forgejo and GitHub both run CI. `.github/workflows/` mirrors `.forgejo/workflows/` and reuses `.forgejo/actions/devenv` and `.forgejo/scripts/`; change both together. Forgejo reads only the first of `.forgejo/workflows`, `.gitea/workflows` and `.github/workflows` that exists.

## Tests on GitHub

`test.yml` needs no secrets, so pull requests from forks run it too. Require the `ci-complete` check. Hosted runners have a kernel below Landlock ABI 9, so the sandbox tests skip; leave `ORGANISM_REQUIRE_SANDBOX` unset.

## Website deploy

`website.yml` runs on a push to `main` that changes `website/` or `skills/`, and on every release, which changes `.release-please-manifest.json`. It deploys `organismd.dev` from Forgejo when `DEPLOY_WEBSITE` is `true` there, and from GitHub only when `DEPLOY_WEBSITE` is `true` and `DEPLOY_WEBSITE_FORGE` is `github`, with the secrets `CLOUDFLARE_ACCOUNT_ID` and `CLOUDFLARE_API_TOKEN`. Nothing locks across forges, so unset `DEPLOY_WEBSITE` on Forgejo first.

## Releases on GitHub

`release.yml` has two parts, each off until its repository variable is `true`:

- `RELEASES_ENABLED`: upstream release-please opens release pull requests and creates releases. Disable the Forgejo release first; both edit the same manifest.
- `NPM_PUBLISH`: publishes `@wyattjoh/organism-alchemy` to public npm with trusted publishing, after a release, or for an existing tag:

  ```sh
  gh workflow run release.yml -f tag=organism-alchemy-vX.Y.Z
  ```

It runs only from `main`, for a tag whose commit is on `main`. Dependencies run only in the `check` job; `pack` builds the tarball from a fresh checkout without installing them, and only `publish` has the publishing identity.

`.github/scripts/npm-release.sh` rewrites `publishConfig` in the packed copy only, because the Forgejo release asserts the one in the repository. A version already on npm is skipped. npm refuses to publish a version lower than `latest`.

npm generates provenance only when the repository and package are public. While the repository is private, publishing works and the version has no provenance; it cannot be added later.

### Before the first publish

1. `packages/alchemy/package.json` needs `repository.url` `git+https://github.com/wyattjoh/organismd.git` in the tag being published; npm requires the match.
2. Push the `organism-alchemy-v*` tags to GitHub and create a GitHub release for the newest, so release-please finds its starting point. Remove `release-as` from `release-please-config.json`.
3. Publish one version by hand, since a trusted publisher can only be added to an existing package. From a checkout of the release tag, with `<main>` a checkout of main:

   ```sh
   bun install --cwd packages --frozen-lockfile
   bash <main>/.github/scripts/npm-release.sh pack organism-alchemy-vX.Y.Z /tmp/organism-release
   npm login
   npm publish /tmp/organism-release/wyattjoh-organism-alchemy-X.Y.Z.tgz --access public --registry https://registry.npmjs.org/
   ```

4. In GitHub, create the environment `npm`, limited to `main`, with yourself as a required reviewer. Add a tag ruleset that restricts who can create, move or delete `organism-alchemy-v*`. Under Actions settings, allow GitHub Actions to create and approve pull requests.
5. On npmjs.com, open the package, then Settings, Trusted publishing, GitHub Actions:

   | Field | Value |
   | --- | --- |
   | Organization or user | `wyattjoh` |
   | Repository | `organismd` |
   | Workflow filename | `release.yml` |
   | Environment name | `npm` |
   | Allowed actions | also allow `npm publish` (new publishers allow only `npm stage publish`) |

6. Set `NPM_PUBLISH` (and `RELEASES_ENABLED`) to `true`.

A new trusted publisher expires unless it publishes within 2 days. A skipped version does not count, so add it only when the next version is ready to release. If it expires, delete it and add it again.

A release pull request opened with `GITHUB_TOKEN` does not start `test.yml`; close and reopen it.
