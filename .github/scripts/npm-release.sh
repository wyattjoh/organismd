#!/usr/bin/env bash
# Publishes a released @wyattjoh/organism-alchemy to public npm. Run from the
# repository root of the release tag's checkout.
#
#   npm-release.sh pack <tag> <directory>   pack, with publishConfig for npm
#   npm-release.sh publish <tag> <tarball>  verify, then publish if missing
#
# The checkout keeps its Forgejo publishConfig, which the Forgejo release
# asserts; only the packed package.json is rewritten. publish needs npm 11.5.1
# or newer and the workflow's OIDC identity, and takes no token. DRY_RUN=1
# passes --dry-run to npm.
set -euo pipefail

name=@wyattjoh/organism-alchemy
registry=https://registry.npmjs.org/

die() {
  echo "$*" >&2
  exit 1
}

# Fails unless the tarball is the tag's version of the package, set for npm.
verify() {
  local tag=$1 tarball=$2
  # The script is JavaScript, so nothing in it should expand.
  # shellcheck disable=SC2016
  tar -xOzf "$tarball" package/package.json | node -e '
    const [tag, name, registry] = process.argv.slice(1);
    const p = JSON.parse(require("fs").readFileSync(0, "utf8"));
    const fail = (why) => { console.error(why); process.exit(1); };
    if (p.name !== name) fail(`packed name is ${p.name}, not ${name}`);
    if (tag !== `organism-alchemy-v${p.version}`) fail(`tag ${tag} does not match packed version ${p.version}`);
    const c = p.publishConfig ?? {};
    if (c.registry !== registry || c.access !== "public" || Object.keys(c).length !== 2)
      fail(`packed publishConfig is not public npm: ${JSON.stringify(c)}`);
  ' "$tag" "$name" "$registry"
}

# Not local to their functions: the EXIT trap reads it after they return.
work=""

pack() {
  local tag=$1 out=$2 packed
  mkdir -p "$out"
  out=$(cd "$out" && pwd)
  work=$(mktemp -d)
  trap 'rm -rf "$work"' EXIT
  (cd packages/alchemy && bun pm pack --ignore-scripts --destination "$work" >&2)
  packed=("$work"/*.tgz)
  tar -xzf "${packed[0]}" -C "$work"
  node -e '
    const fs = require("fs");
    const [file, registry] = process.argv.slice(1);
    const p = JSON.parse(fs.readFileSync(file, "utf8"));
    p.publishConfig = { registry, access: "public" };
    fs.writeFileSync(file, JSON.stringify(p, null, 2) + "\n");
  ' "$work/package/package.json" "$registry"
  # Files only, as the original had no directory entries.
  (cd "$work" && find package -type f | sort > files &&
    COPYFILE_DISABLE=1 tar -czf "$out/${packed[0]##*/}" -T files)
  verify "$tag" "$out/${packed[0]##*/}"
}

publish() {
  local tag=$1 tarball version status
  # npm reads a bare relative path as a package name.
  tarball="$(cd "$(dirname "$2")" && pwd)/$(basename "$2")"
  verify "$tag" "$tarball"
  version=${tag#organism-alchemy-v}

  node -e 'const [a, b, c] = process.argv[1].split(".").map(Number); process.exit(a > 11 || (a === 11 && (b > 5 || (b === 5 && c >= 1))) ? 0 : 1)' "$(npm --version)" \
    || die "Trusted publishing needs npm 11.5.1 or newer."

  # A lookup that fails is not evidence that the version is absent.
  work=$(mktemp -d)
  trap 'rm -rf "$work"' EXIT
  status=$(curl --silent --show-error --connect-timeout 15 --max-time 60 \
    --output "$work/metadata" --write-out '%{http_code}' \
    "${registry}@wyattjoh%2forganism-alchemy")
  case "$status" in
    200)
      if node -e 'const d = JSON.parse(require("fs").readFileSync(process.argv[1], "utf8")); process.exit(Object.hasOwn(d.versions ?? {}, process.argv[2]) ? 0 : 1)' "$work/metadata" "$version"; then
        echo "$name@$version is already on npm; skipping."
        return 0
      fi
      ;;
    404) ;;
    *) die "Registry lookup failed with HTTP $status; refusing to publish." ;;
  esac

  npm publish "$tarball" --access public --registry "$registry" ${DRY_RUN:+--dry-run}
}

[[ $# -eq 3 ]] || die "usage: npm-release.sh pack|publish <tag> <directory|tarball>"
[[ "$2" =~ ^organism-alchemy-v[0-9]+\.[0-9]+\.[0-9]+$ ]] || die "Not a release tag: $2"
case "$1" in
  pack) pack "$2" "$3" ;;
  publish) publish "$2" "$3" ;;
  *) die "Unknown command: $1" ;;
esac
