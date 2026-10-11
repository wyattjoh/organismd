#!/usr/bin/env bash
# Run from the repository root, after checking the exact release-tag checkout.
set -euo pipefail

: "${NPM_TOKEN:?Set NPM_TOKEN to a Forgejo package-write credential}"
: "${RELEASE_TAG:?Set RELEASE_TAG to the tag checked out for publication}"

cd packages/alchemy
registry=https://git.trex-neon.ts.net/api/packages/wyattjoh/npm/
version=$(bun -e 'console.log(require("./package.json").version)')
[[ "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]
test "$RELEASE_TAG" = "organism-alchemy-v$version"
bun -e 'const p = require("./package.json"); if (p.name !== "@wyattjoh/organism-alchemy" || p.publishConfig.registry !== process.argv[1]) process.exit(1)' "$registry"

# Authentication and server failures are not evidence that a version is absent.
status=$(curl --silent --show-error --connect-timeout 15 --max-time 60 \
  --header "Authorization: Bearer $NPM_TOKEN" \
  --output /dev/null --write-out '%{http_code}' \
  "${registry}@wyattjoh%2Forganism-alchemy/$version")
case "$status" in
  200)
    echo "@wyattjoh/organism-alchemy@$version is already published; skipping."
    exit 0
    ;;
  404) ;;
  *)
    echo "Registry lookup failed with HTTP $status; refusing to publish." >&2
    exit 1
    ;;
esac

# Bun reads .npmrc from the workspace root (packages/), never from the
# package directory. Never replace an operator's existing config.
npmrc=../.npmrc
if [ -e "$npmrc" ] || [ -L "$npmrc" ]; then
  echo "Refusing to replace an existing packages/.npmrc." >&2
  exit 1
fi
umask 077
trap 'rm -f "$npmrc"' EXIT
printf '%s\n' \
  "@wyattjoh:registry=$registry" \
  '//git.trex-neon.ts.net/api/packages/wyattjoh/npm/:_authToken=${NPM_TOKEN}' > "$npmrc"
bun publish
