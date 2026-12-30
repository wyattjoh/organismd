#!/usr/bin/env bash
# Runs one shard of the full suite inside `devenv shell`, with SeaweedFS already
# up. The integration tests run one at a time (RUST_TEST_THREADS=1), so CI
# splits them across parallel jobs instead. A pull request's run can be
# narrowed to the files it changes by changed-scope.sh, which sets the
# ORGANISM_SCOPE_* variables this script honours; see integration-tests.md.
#
# The runner takes eight jobs at once, so the six shards leave two slots free
# for a concurrent run. rust-1..3 run the Rust test binaries and stacks-1..3 the
# Alchemy stack files, each list balanced by its measured duration: rust-1 also
# runs the formatting check, clippy and the unit tests, and stacks-1 runs the
# checks and `alchemy dev` test first. A Rust binary or stack file named in no
# list goes to a shard by a checksum of its own name, so adding one never moves
# another file. To add one, put it in a list once its duration is known, and
# keep the six lists close in duration.
set -euo pipefail

RUST_SHARDS=3
STACKS_SHARDS=3
RUST_SHARD_1=(public storage_credentials state_service daemon_apps)
RUST_SHARD_2=(workerd_activation registry_lease supervision d1_migrations state_seal events harness_smoke static_assets app_cli)
RUST_SHARD_3=(tailscale status commit token_revocation stack_lease_apps state_read_bench commit_race api_scopes logs workerd_r2 app_management sandbox remote_api)
STACKS_SHARD_1=(
  test/stack/queues.test.ts
  test/stack/recovery.test.ts
  test/stack/warnings.test.ts
  test/stack/websockets.test.ts
  test/stack/worker-access.test.ts
  test/stack/bindings.test.ts
  test/stack/workflows.test.ts
  test/stack/secrets.test.ts
  test/stack/assets.test.ts
  test/stack/d1.test.ts
)
STACKS_SHARD_2=(
  test/stack/app-members.test.ts
  test/stack/tailscale.test.ts
  test/stack/astro.test.ts
  test/stack/containers.test.ts
  test/stack/worker.test.ts
  test/stack/component.test.ts
  test/stack/vite.test.ts
  test/stack/ownership.test.ts
  test/stack/public.test.ts
)
STACKS_SHARD_3=(
  test/stack/retire.test.ts
  test/stack/member-bindings.test.ts
  test/stack/state.test.ts
  test/stack/effect-ui.test.ts
  test/stack/roots.test.ts
  test/stack/plain.test.ts
  test/stack/assets-only.test.ts
  test/stack/console.test.ts
  test/stack/app.test.ts
  test/stack/domain.test.ts
  test/stack/roll.test.ts
  test/stack/scopes.test.ts
  test/stack/adopt.test.ts
  test/stack/replacement.test.ts
)

contains() {
  local needle=$1 item
  shift
  for item in "$@"; do
    [[ "$item" == "$needle" ]] && return 0
  done
  return 1
}

# Prints the number of the rust-N shard that runs the test binary named.
rust_shard_of() {
  local name=$1
  if contains "$name" "${RUST_SHARD_1[@]}"; then
    echo 1
  elif contains "$name" "${RUST_SHARD_2[@]}"; then
    echo 2
  elif contains "$name" "${RUST_SHARD_3[@]}"; then
    echo 3
  else
    echo $(( $(cksum <<< "$name" | cut -d' ' -f1) % RUST_SHARDS + 1 ))
  fi
}

# Prints the number of the stacks-N shard that runs the Alchemy stack file named
# relative to the package.
stack_shard_of() {
  local file=$1
  if contains "$file" "${STACKS_SHARD_1[@]}"; then
    echo 1
  elif contains "$file" "${STACKS_SHARD_2[@]}"; then
    echo 2
  elif contains "$file" "${STACKS_SHARD_3[@]}"; then
    echo 3
  else
    echo $(( $(cksum <<< "$file" | cut -d' ' -f1) % STACKS_SHARDS + 1 ))
  fi
}

# Prints `--test <name>` for each integration test binary in the chosen shard.
rust_args() {
  local shard=$1 file name
  for file in tests/*.rs; do
    name=$(basename "$file" .rs)
    [[ "$name" == alchemy_stacks ]] && continue
    if [[ "$(rust_shard_of "$name")" == "$shard" ]]; then printf -- '--test %s ' "$name"; fi
  done
}

# Prints the Alchemy stack files in the chosen shard, relative to the package.
stack_files() {
  local shard=$1 file
  for file in packages/alchemy/test/stack/*.test.ts; do
    file=${file#packages/alchemy/}
    if [[ "$(stack_shard_of "$file")" == "$shard" ]]; then printf '%s ' "$file"; fi
  done
}

# changed-scope.sh narrows a pull request's run and sets the ORGANISM_SCOPE_*
# variables; they apply only to a narrowed run, since a full run sets them empty.
scoped() {
  [[ "${ORGANISM_SCOPE_NARROWED:-}" == true ]]
}

# Prints the Rust test args of a shard: the scope's list when narrowed.
rust_test_args() {
  if scoped; then printf '%s\n' "${ORGANISM_SCOPE_RUST_TESTS-}"; else rust_args "$1"; fi
}

# Prints the stack files of a shard: the scope's list when narrowed.
stack_test_files() {
  if scoped; then printf '%s\n' "${ORGANISM_SCOPE_STACK_FILES-}"; else stack_files "$1"; fi
}

# Runs the Rust test binaries of a shard; a narrowed shard may have none.
run_rust() {
  local tests
  tests=" $(rust_test_args "$1") "
  # Verify workerd before the legacy App test binaries, which can still fail on
  # legacy expectations. Keep all selected binaries required.
  if [[ "$tests" == *" --test workerd_activation "* ]]; then
    cargo test --test workerd_activation
    tests=${tests/ --test workerd_activation / }
  fi
  # shellcheck disable=SC2086
  [[ -z "${tests// /}" ]] || cargo test $tests
}

# Runs the Alchemy stack files of a shard; a narrowed shard may have none.
run_stacks() {
  local files
  files=$(stack_test_files "$1")
  if [[ -z "$files" ]]; then return 0; fi
  ORGANISM_STACK_TESTS=$files cargo test --test alchemy_stacks -- --nocapture
}

# The formatting and package checks, which need neither SeaweedFS nor a build.
checks() {
  cargo fmt --check
  bash .forgejo/scripts/changed-scope-test.sh
  bun install --cwd packages --frozen-lockfile
  bash .github/scripts/npm-release-test.sh
  local package
  for package in alchemy console; do
    bun run --cwd "packages/$package" format:check
    bun run --cwd "packages/$package" lint
    bun run --cwd "packages/$package" typecheck
    bun run --cwd "packages/$package" test
  done
  bun run --cwd packages/console build
}

wait_for_seaweedfs() {
  local deadline=$((SECONDS + 60))
  until curl -sS --max-time 2 -o /dev/null "$ORGANISM_TEST_S3_ENDPOINT/"; do
    if ((SECONDS >= deadline)); then
      echo "SeaweedFS did not become ready at $ORGANISM_TEST_S3_ENDPOINT within 60s" >&2
      return 1
    fi
    sleep 1
  done
}

# The distribution suite ignores this fixture. Linux CI and devenv must run
# the same generated Config against real workerd and SeaweedFS exactly once.
run_workerd_fixture() {
  if [[ "$(uname -s)" != Linux ]]; then
    echo "Not run: generated workerd Config fixture requires Linux (CI runs it on Linux)."
    return 0
  fi
  local output
  if ! output=$(ORGANISM_TEST_PORT_RANGE="${ORGANISM_TEST_PORT_RANGE:-30000-32767}" \
    cargo test --bin organismctl \
      workerd::launcher::tests::generated_app_config_runs_worker_durable_objects_and_bundled_services \
      -- --ignored --exact --nocapture 2>&1); then
    printf '%s\n' "$output"
    return 1
  fi
  printf '%s\n' "$output"
  grep -Eq '1 passed; 0 failed' <<< "$output" || {
    echo "Generated workerd Config fixture did not execute exactly once" >&2
    return 1
  }
}

# tools/organism-migrate is a standalone workspace (its own Cargo.lock), so
# `cargo test` at the root never builds it. Build it and run its tests here.
# The tests/export.rs fixtures are `#[ignore]`d: they need the pinned celld,
# which devenv and CI do not provide. They run too when ORGANISM_MIGRATE_TEST_CELLD
# names a celld, or one is on PATH; otherwise CI proves the tool and its fixtures
# build and run whatever tests do not need celld.
run_migrate_tool() {
  local manifest=tools/organism-migrate/Cargo.toml
  cargo test --locked --manifest-path "$manifest"
  if [[ -n "${ORGANISM_MIGRATE_TEST_CELLD:-}" ]] || command -v celld > /dev/null; then
    cargo test --locked --manifest-path "$manifest" --test export -- --ignored --test-threads=1
  else
    echo "Not run: organism-migrate's celld fixtures need the pinned celld (set ORGANISM_MIGRATE_TEST_CELLD)."
  fi
}

main() {
  local shard=$1
  wait_for_seaweedfs
  case "$shard" in
    rust-1 | rust-2 | rust-3)
      if [[ "$shard" == rust-1 ]]; then
        cargo fmt --check
        cargo clippy --all-targets -- -D warnings
        cargo test --bins
        run_workerd_fixture
      fi
      run_rust "${shard#rust-}"
      # tools/ changes always run every shard, so a narrowed run skips the tool.
      if [[ "$shard" == rust-3 ]] && ! scoped; then run_migrate_tool; fi
      ;;
    stacks-1)
      checks
      if scoped && [[ "${ORGANISM_SCOPE_CHECKS_ONLY:-}" == 1 ]]; then return 0; fi
      # `alchemy dev` over the fixtures needs the package but no organismd.
      bun run --cwd packages/alchemy test:dev
      run_stacks 1
      ;;
    stacks-2 | stacks-3)
      run_stacks "${shard#stacks-}"
      ;;
    *)
      echo "unknown shard: $shard" >&2
      return 2
      ;;
  esac
}

# Sourced by changed-scope.sh for its helpers, without running a shard.
if [[ "${BASH_SOURCE[0]}" == "$0" ]]; then
  main "$@"
fi
