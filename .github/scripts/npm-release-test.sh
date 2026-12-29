#!/usr/bin/env bash
# Tests npm-release.sh against a fixture package, with the registry and the
# upload faked. Needs bun and node.
set -euo pipefail

script="$(cd "$(dirname "$0")" && pwd)/npm-release.sh"
fixture=$(mktemp -d)
trap 'rm -rf "$fixture"' EXIT
export fixture
mkdir -p "$fixture/packages/alchemy/src"
: > "$fixture/packages/alchemy/src/index.ts"
manifest="$fixture/packages/alchemy/package.json"
printf '%s\n' '{"name":"@wyattjoh/organism-alchemy","version":"1.2.3","files":["src"],"publishConfig":{"access":"public","registry":"https://registry.npmjs.org/"}}' > "$manifest"
tag=organism-alchemy-v1.2.3
tarball="$fixture/out/wyattjoh-organism-alchemy-1.2.3.tgz"

curl() {
  if [[ " $* " == *Authorization* ]]; then return 9; fi
  if [ "${CURL_FAILURE:-0}" != 0 ]; then return "$CURL_FAILURE"; fi
  [[ "${!#}" == "https://registry.npmjs.org/@wyattjoh%2forganism-alchemy" ]] || return 9
  local output=""
  while [ $# -gt 0 ]; do
    if [ "$1" = --output ]; then output=$2; fi
    shift
  done
  printf '%s' "$REGISTRY_BODY" > "$output"
  printf '%s' "$REGISTRY_STATUS"
}
npm() {
  if [ "$1" = --version ]; then echo "${NPM_VERSION:-11.6.0}"; return; fi
  test "$1" = publish
  test -f "$2"
  printf '%s\n' "$*" > "$fixture/published"
}
export -f curl npm
export REGISTRY_BODY='{"versions":{"1.2.3":{}}}'

(cd "$fixture" && bash "$script" pack "$tag" out 2> /dev/null)
test -f "$tarball"
tar -tzf "$tarball" | grep -Fqx package/src/index.ts

# run_case <registry status> <exit status> <published: yes|no> [tag] [tarball]
run_case() {
  local expected=$2 published=$3 actual=0
  export REGISTRY_STATUS=$1
  rm -f "$fixture/published"
  bash "$script" publish "${4:-$tag}" "${5:-$tarball}" || actual=$?
  test "$actual" = "$expected"
  if [ "$published" = yes ]; then test -f "$fixture/published"; else test ! -f "$fixture/published"; fi
}

run_case 404 0 yes
run_case 200 0 no
export REGISTRY_BODY='{"versions":{"0.0.1":{}}}'
run_case 200 0 yes
run_case 500 1 no
export CURL_FAILURE=28
run_case 000 28 no
unset CURL_FAILURE
run_case 404 1 no organism-alchemy-v9.9.9
run_case 404 1 no v1.2.3
NPM_VERSION=11.4.0 run_case 404 1 no
# A tarball that names another registry is never published.
printf '%s\n' '{"name":"@wyattjoh/organism-alchemy","version":"1.2.3","files":["src"],"publishConfig":{"registry":"https://forge.invalid/npm/"}}' > "$manifest"
(cd "$fixture/packages/alchemy" && bun pm pack --destination "$fixture/raw" > /dev/null)
run_case 404 1 no "$tag" "$fixture/raw/wyattjoh-organism-alchemy-1.2.3.tgz"
echo 'npm release pack, tag, version, skip, and registry guards passed'
