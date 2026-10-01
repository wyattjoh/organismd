#!/usr/bin/env bash
# A real celld serving attempt checks fencing, not merely Docker socket access.
set -euo pipefail

classify_container_probe() {
  local engine_status=$1 smoke_status=$2 smoke_output=$3
  if (( engine_status != 0 )); then
    printf '%s\n' engine-unreachable
  elif [[ "$smoke_output" == *"the container bridges are not fenced; no container starts on this node"* ]] &&
    { { (( smoke_status == 0 )) && [[ "$smoke_output" == *"SKIPPED apps_serve_their_own_containers_and_a_delete_reaps_only_its_own:"* ]]; } ||
      { (( smoke_status != 0 )) && [[ "$smoke_output" == *"couldn't fence its container bridges"* ]]; }; }; then
    printf '%s\n' bridge-unfenceable
  else
    # An unexpected smoke failure is a regression, not a reason to skip the
    # serving lane. Let that lane run and fail with its own test diagnostics.
    printf '%s\n' capable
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
    # MinIO is needed for the real App/Node/Ingress test. Stop it on exit even
    # when the smoke command fails; don't turn a test failure into a skip.
    trap 'timeout 2m devenv down || echo "MinIO cleanup failed" >&2' EXIT
    if smoke_output=$(timeout 2m devenv up -d 2>&1); then
      printf '%s\n' "$smoke_output"
      if smoke_output=$(timeout 15m devenv shell -- bash -c 'cargo test --test containers apps_serve_their_own_containers_and_a_delete_reaps_only_its_own -- --exact --nocapture' 2>&1); then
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
    capable)
      if (( smoke_status != 0 )); then
        echo 'Container probe failed for a reason other than the known fencing failure; running the serving job to surface the failure.'
      else
        echo 'Container serving available: engine reachable and celld served from a fenced bridge.'
      fi
      printf 'ready=true\nreason=capable\n' >> "$GITHUB_OUTPUT"
      ;;
  esac
}

if [[ "${BASH_SOURCE[0]}" == "$0" ]]; then
  main "$@"
fi
