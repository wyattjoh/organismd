#!/usr/bin/env bash
set -euo pipefail
source "$(dirname "$0")/container-probe.sh"

assert_case() {
  local expected=$1 actual
  shift
  actual=$(classify_container_probe "$@")
  [[ "$actual" == "$expected" ]] || { echo "expected $expected, got $actual" >&2; exit 1; }
}

name='apps_serve_their_own_containers_and_a_delete_reaps_only_its_own'
passed="test $name ... ok

test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 5 filtered out"
skipped="test $name ... SKIPPED $name: the host's engine is reachable, but celld can't fence its container bridges here, so no container starts:
[alpha/0] the container bridges are not fenced; no container starts on this node error=fence the container bridges: the fence container exited with 139: Segmentation fault (core dumped)
ok

test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 5 filtered out"
no_tests='running 0 tests

test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 6 filtered out'
permission="test $name ... FAILED: App alpha's Node couldn't fence its container bridges: the container bridges are not fenced; no container starts on this node: the fence container exited with 1: Operation not permitted"

assert_case engine-unreachable 1 0 ''
assert_case bridge-unfenceable 0 0 "$skipped"
assert_case serving-error 0 101 "$permission"
assert_case serving-error 0 0 "test $name ... SKIPPED $name: couldn't fence (exit 1)
ok

test result: ok. 1 passed; 0 failed; 0 ignored"
assert_case capable 0 0 "$passed"
assert_case serving-error 0 0 "$no_tests"
assert_case serving-error 0 101 'test result: FAILED. assertion mismatch'

rust_serving_ran "$passed"
rust_serving_ran "$skipped"
if rust_serving_ran "$no_tests"; then echo 'zero tests must not count as coverage' >&2; exit 1; fi

# Stub cargo, not the result parser, so the same wrapper used in both CI jobs
# rejects a successful exact-filter invocation that ran no tests. timeout
# launches a subprocess, so a shell function cannot stand in for cargo.
export no_tests

fake_dir=$(mktemp -d)
trap 'unlink "$fake_dir/cargo"; rmdir "$fake_dir"' EXIT
printf '#!/usr/bin/env bash\nprintf "%%s\\n" "$no_tests"\n' > "$fake_dir/cargo"
chmod +x "$fake_dir/cargo"
if PATH="$fake_dir:$PATH" run_rust_serving_test 5s; then
  echo 'zero-test cargo result must fail the serving wrapper' >&2
  exit 1
fi
echo 'container probe classification and zero-test serving guard passed'
