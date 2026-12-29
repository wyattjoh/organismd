# CI and releases

Forgejo and GitHub both run CI, and only GitHub releases. `.github/workflows/` mirrors `.forgejo/workflows/` and reuses `.forgejo/actions/devenv` and `.forgejo/scripts/`; change both together. Forgejo reads only the first of `.forgejo/workflows`, `.gitea/workflows` and `.github/workflows` that exists.

## Tests on GitHub

`test.yml` needs no secrets, so pull requests from forks run it too. Require the `ci-complete` check. Hosted runners have a kernel below Landlock ABI 9, so the sandbox tests skip; leave `ORGANISM_REQUIRE_SANDBOX` unset.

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

1. Push the `organism-alchemy-v*` tags to GitHub and create a GitHub release for `organism-alchemy-v1.0.0`, so release-please finds its starting point.
2. In GitHub, create the environment `npm`, limited to `main`, with yourself as a required reviewer. Add a tag ruleset that restricts who can create, move or delete `organism-alchemy-v*`, but still lets the release workflow create them. Under Actions settings, allow GitHub Actions to create and approve pull requests.
3. Set `RELEASES_ENABLED` to `true`, run `release.yml` from `main`, and merge the release pull request it opens.
4. Publish that version by hand, since a trusted publisher can only be added to an existing package. From a checkout of its tag:

   ```sh
   bash .github/scripts/npm-release.sh pack organism-alchemy-vX.Y.Z /tmp/organism-release
   npm login
   npm publish /tmp/organism-release/wyattjoh-organism-alchemy-X.Y.Z.tgz --access public
   ```

5. When the next version is ready to release, open the package on npmjs.com, then Settings, Trusted publishing, GitHub Actions:

   | Field | Value |
   | --- | --- |
   | Organization or user | `wyattjoh` |
   | Repository | `organismd` |
   | Workflow filename | `release.yml` |
   | Environment name | `npm` |
   | Allowed actions | also allow `npm publish` (new publishers allow only `npm stage publish`) |

   Then set `NPM_PUBLISH` to `true`. A new trusted publisher expires unless it publishes within 2 days, and a skipped version does not count. If it expires, delete it and add it again.
