#!/usr/bin/env bash
set -euo pipefail

# The script under test sits beside this one, so the workflow can check a
# release tag's package with the workflow commit's publication scripts.
script="$(cd "$(dirname "$0")" && pwd)/publish-alchemy.sh"
real_bun=$(command -v bun)
fixture=$(mktemp -d)
# Only the known, generated fixture files are removed.
trap 'rm -f "$fixture/packages/.npmrc" "$fixture/packages/alchemy/package.json" "$fixture/published"; rmdir "$fixture/packages/alchemy" "$fixture/packages" "$fixture"' EXIT
mkdir -p "$fixture/packages/alchemy"
cp packages/alchemy/package.json "$fixture/packages/alchemy/package.json"
export real_bun fixture
export NPM_TOKEN=test-token
version=$(bun -e 'console.log(require("./packages/alchemy/package.json").version)')
export RELEASE_TAG="organism-alchemy-v$version"

# Answers the package document request: REGISTRY_BODY goes to --output, only
# for the package document's URL, as Forgejo serves no per-version document.
curl() {
  if [ "${CURL_FAILURE:-0}" != 0 ]; then return "$CURL_FAILURE"; fi
  local output="" url=""
  while [ $# -gt 0 ]; do
    case "$1" in
      --output) output=$2; shift ;;
      http*) url=$1 ;;
    esac
    shift
  done
  if [ "$url" != "https://git.trex-neon.ts.net/api/packages/wyattjoh/npm/@wyattjoh%2forganism-alchemy" ]; then
    printf '404'
    return
  fi
  if [ -n "$output" ]; then printf '%s' "$REGISTRY_BODY" > "$output"; fi
  printf '%s' "$REGISTRY_STATUS"
}
bun() {
  if [ "$1" != publish ]; then "$real_bun" "$@"; return; fi
  # Bun reads the workspace root's .npmrc, not the package's.
  test ! -e .npmrc
  test -f ../.npmrc
  grep -Fq '_authToken=${NPM_TOKEN}' ../.npmrc
  if grep -Fq "$NPM_TOKEN" ../.npmrc; then
    echo 'credential was written literally' >&2
    return 1
  fi
  printf '%s\n' published > "$fixture/published"
  return "${PUBLISH_FAILURE:-0}"
}
export -f curl bun
published_body="{\"versions\":{\"$version\":{}}}"
export REGISTRY_BODY=$published_body

run_case() {
  local status=$1 expected=$2 published=$3 actual=0
  export REGISTRY_STATUS=$status
  rm -f "$fixture/published"
  (cd "$fixture"; bash "$script") || actual=$?
  test "$actual" = "$expected"
  if [ "$published" = yes ]; then test -f "$fixture/published"; else test ! -f "$fixture/published"; fi
  test ! -e "$fixture/packages/.npmrc"
}

run_case 200 0 no
# The package exists, but not this version.
export REGISTRY_BODY='{"versions":{"0.0.1":{}}}'
run_case 200 0 yes
export REGISTRY_BODY=$published_body
run_case 404 0 yes
run_case 401 1 no
run_case 403 1 no
run_case 500 1 no
export CURL_FAILURE=28
run_case 000 28 no
unset CURL_FAILURE
export PUBLISH_FAILURE=1
run_case 404 1 yes
unset PUBLISH_FAILURE
export RELEASE_TAG=organism-alchemy-v999.0.0
run_case 404 1 no
export RELEASE_TAG="organism-alchemy-v$version"
printf '%s\n' operator-config > "$fixture/packages/.npmrc"
export REGISTRY_STATUS=404
if (cd "$fixture"; bash "$script"); then
  echo 'existing npmrc must not be replaced' >&2
  exit 1
fi
test "$(< "$fixture/packages/.npmrc")" = operator-config
echo 'Alchemy publication skip, retry, error, tag, and credential guards passed'
