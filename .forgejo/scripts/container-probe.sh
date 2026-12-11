#!/usr/bin/env bash
# A real celld serving attempt checks fencing, not merely Docker socket access.
set -euo pipefail

# Cargo exits successfully for a filter that matched zero tests. Require both
# the selected test's result and the one-test summary before claiming coverage.
rust_serving_ran() {
  local output=$1
  [[ "$output" == *"test apps_serve_their_own_containers_and_a_delete_reaps_only_its_own ... "* ]] &&
    [[ "$output" == *"test result: ok. 1 passed; 0 failed;"* ]]
}

run_rust_serving_test() {
  local budget=$1 output status=0
  if output=$(timeout "$budget" cargo test --test containers apps_serve_their_own_containers_and_a_delete_reaps_only_its_own -- --exact --nocapture 2>&1); then
    :
  else
    status=$?
  fi
  printf '%s\n' "$output"
  if (( status != 0 )); then
    return "$status"
  fi
  if ! rust_serving_ran "$output"; then
    echo 'Rust container serving test did not run exactly once; refusing to claim coverage.' >&2
    return 1
  fi
}

classify_container_probe() {
  local engine_status=$1 smoke_status=$2 smoke_output=$3
  if (( engine_status != 0 )); then
    printf '%s\n' engine-unreachable
  elif (( smoke_status == 0 )) && rust_serving_ran "$smoke_output" &&
    [[ "$smoke_output" == *"SKIPPED apps_serve_their_own_containers_and_a_delete_reaps_only_its_own: the host's engine is reachable, but celld can't fence its container bridges here"* ]] &&
    [[ "$smoke_output" == *"the fence container exited with 139: Segmentation fault"* ]]; then
    printf '%s\n' bridge-unfenceable
  elif (( smoke_status == 0 )) && rust_serving_ran "$smoke_output" &&
    [[ "$smoke_output" != *"SKIPPED apps_serve_their_own_containers_and_a_delete_reaps_only_its_own:"* ]]; then
    printf '%s\n' capable
  else
    # Unexpected failures (including other fence exits and zero matched tests)
    # must run and fail in the serving lane, not turn into an attributed skip.
    printf '%s\n' serving-error
  fi
}

main() {
  local engine_status=0 smoke_status=0 smoke_output='' outcome
  if timeout 15s docker info --format '{{.ServerVersion}}'; then
    :
  else
    engine_status=$?
  fi
  if (( engine_status == 0 )); then
    # SeaweedFS is needed for the real App/Node/Ingress test. Stop it on exit
    # even when the smoke command fails; don't turn a test failure into a skip.
    trap 'timeout 2m devenv down || echo "SeaweedFS cleanup failed" >&2' EXIT
    if smoke_output=$(timeout 2m devenv up -d 2>&1); then
      printf '%s\n' "$smoke_output"
      if smoke_output=$(timeout 18m devenv shell -- bash -c 'source .forgejo/scripts/container-probe.sh; run_rust_serving_test 15m' 2>&1); then
        :
      else
        smoke_status=$?
      fi
    else
      smoke_status=$?
    fi
    printf '%s\n' "$smoke_output"
  fi
  outcome=$(classify_container_probe "$engine_status" "$smoke_status" "$smoke_output")
  case "$outcome" in
    engine-unreachable)
      echo 'Container serving unavailable: no reachable container engine (docker info failed).'
      printf 'ready=false\nreason=engine-unreachable\n' >> "$GITHUB_OUTPUT"
      ;;
    bridge-unfenceable)
      echo 'Container serving unavailable: celld could not fence its container bridges; see the smoke test log above.'
      printf 'ready=false\nreason=bridge-unfenceable\n' >> "$GITHUB_OUTPUT"
      ;;
    serving-error)
      echo 'Container probe did not prove serving (unexpected test failure or test not run); running the serving job to surface the failure.'
      printf 'ready=true\nreason=serving-error\n' >> "$GITHUB_OUTPUT"
      ;;
    capable)
      echo 'Container serving available: engine reachable and celld served from a fenced bridge.'
      printf 'ready=true\nreason=capable\n' >> "$GITHUB_OUTPUT"
      ;;
  esac
}

if [[ "${BASH_SOURCE[0]}" == "$0" ]]; then
  main "$@"
fi
