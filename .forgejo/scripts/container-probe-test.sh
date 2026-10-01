#!/usr/bin/env bash
set -euo pipefail
source "$(dirname "$0")/container-probe.sh"

assert_case() {
  local expected=$1 actual
  shift
  actual=$(classify_container_probe "$@")
  [[ "$actual" == "$expected" ]] || { echo "expected $expected, got $actual" >&2; exit 1; }
}

unfenced='the container bridges are not fenced; no container starts on this node'
assert_case engine-unreachable 1 0 ''
assert_case bridge-unfenceable 0 0 "SKIPPED apps_serve_their_own_containers_and_a_delete_reaps_only_its_own: the host's engine is reachable, but celld can't fence its container bridges here: $unfenced"
assert_case bridge-unfenceable 0 101 "App alpha's Node couldn't fence its container bridges: $unfenced: Operation not permitted"
assert_case capable 0 0 'test result: ok. 1 passed'
assert_case capable 0 101 'test result: FAILED. assertion mismatch'
assert_case capable 0 101 "unrelated failure; $unfenced"
echo 'container probe classification: engine absent, fencing absent, capable and unexpected failure passed'
