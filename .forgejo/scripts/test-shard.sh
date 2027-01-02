#!/usr/bin/env bash
# Runs one shard of the full suite inside `devenv shell`, with SeaweedFS already
# up. The integration tests run one at a time (RUST_TEST_THREADS=1), so CI
# splits them across parallel jobs instead. A pull request's run can be
# narrowed to the files it changes by changed-scope.sh, which sets the
# ORGANISM_SCOPE_* variables this script honours; see integration-tests.md.
#
# GitHub runs six shards of each kind, rust-1..6 and stacks-1..6, one for each
# list below. Forgejo takes eight jobs at once, so it runs three of each
# (ORGANISM_SHARDS_PER_KIND=3) and leaves two slots free for a concurrent run:
# list i goes to shard (i - 1) % 3 + 1, so its shard 1 runs lists 1 and 4.
#
# The lists are balanced by measured duration. Shard rust-1 also runs the
# formatting check, clippy, the unit tests and the workerd fixture, rust-3 the
# organism-migrate tool, and stacks-1 the checks and `alchemy dev` test, so
# lists 1 and rust list 3 hold less. A Rust binary or stack file named in no
# list goes to a shard by a checksum of its own name, so adding one never moves
# another file. To add one, put it in a list once its duration is known.

# The lists are read by name, through shard_of.
# shellcheck disable=SC2034
set -euo pipefail

SHARDS_PER_KIND=${ORGANISM_SHARDS_PER_KIND:-6}
# How many RUST_SHARD_<n> and STACKS_SHARD_<n> lists there are.
LISTS_PER_KIND=6

RUST_SHARD_1=(public)
RUST_SHARD_2=(workerd_activation events harness_smoke static_assets app_cli layout cloudflare_export)
RUST_SHARD_3=(tailscale status conversion convert_restore way_back)
RUST_SHARD_4=(storage_credentials state_service daemon_apps metrics_counts)
RUST_SHARD_5=(registry_lease supervision d1_migrations d1_import state_seal)
RUST_SHARD_6=(commit token_revocation stack_lease_apps state_read_bench commit_race api_scopes logs workerd_r2 app_management sandbox remote_api)
STACKS_SHARD_1=(
  test/stack/queues.test.ts
  test/stack/recovery.test.ts
  test/stack/warnings.test.ts
  test/stack/websockets.test.ts
  test/stack/worker-access.test.ts
)
STACKS_SHARD_2=(
  test/stack/app-members.test.ts
  test/stack/tailscale.test.ts
  test/stack/machines.test.ts
  test/stack/astro.test.ts
  test/stack/containers.test.ts
)
STACKS_SHARD_3=(
  test/stack/retire.test.ts
  test/stack/member-bindings.test.ts
  test/stack/state.test.ts
  test/stack/effect-ui.test.ts
)
STACKS_SHARD_4=(
  test/stack/bindings.test.ts
  test/stack/workflows.test.ts
  test/stack/secrets.test.ts
  test/stack/assets.test.ts
  test/stack/d1.test.ts
)
STACKS_SHARD_5=(
  test/stack/worker.test.ts
  test/stack/component.test.ts
  test/stack/vite.test.ts
  test/stack/ownership.test.ts
  test/stack/public.test.ts
)
STACKS_SHARD_6=(
  test/stack/roots.test.ts
  test/stack/plain.test.ts
  test/stack/assets-only.test.ts
  test/stack/console.test.ts
  test/stack/app.test.ts
  test/stack/domain.test.ts
  test/stack/roll.test.ts
  test/stack/scopes.test.ts
  test/stack/outbound.test.ts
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

# Prints the number of the shard that runs a file, from the lists with the
# prefix given (RUST_SHARD or STACKS_SHARD).
shard_of() {
  local prefix=$1 name=$2 i list
  for ((i = 1; i <= LISTS_PER_KIND; i++)); do
    list="${prefix}_${i}[@]"
    if contains "$name" "${!list}"; then
      echo $(((i - 1) % SHARDS_PER_KIND + 1))
      return 0
    fi
  done
  echo $(($(cksum <<< "$name" | cut -d' ' -f1) % SHARDS_PER_KIND + 1))
}

# Prints the number of the rust-N shard that runs the test binary named.
rust_shard_of() {
  shard_of RUST_SHARD "$1"
}

# Prints the number of the stacks-N shard that runs the Alchemy stack file named
# relative to the package.
stack_shard_of() {
  shard_of STACKS_SHARD "$1"
}

# Succeeds for the name of a shard in this layout.
known_shard() {
  [[ "$1" =~ ^(rust|stacks)-([1-9][0-9]*)$ ]] && ((BASH_REMATCH[2] <= SHARDS_PER_KIND))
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

# The distribution suite ignores these fixtures. Linux CI and devenv must run
# the same generated Configs against real workerd and SeaweedFS exactly once.
run_workerd_fixture() {
  if [[ "$(uname -s)" != Linux ]]; then
    echo "Not run: generated workerd Config fixtures require Linux (CI runs them on Linux)."
    return 0
  fi
  local fixture output
  for fixture in \
    generated_app_config_runs_worker_durable_objects_and_bundled_services \
    copier::the_copier_reads_a_class_and_leaves_it_as_it_was \
    copier::write::the_copier_writes_what_it_read_into_another_prefix \
    copier::write::a_refused_import_changes_nothing_in_the_bucket \
    copier::write::a_cleared_object_keeps_nothing_and_its_alarm_never_runs \
    copier::write::the_requests_of_a_file_write_all_of_it \
    copier::write::an_import_stays_under_the_least_ceiling \
    client::cloudflare::modules::tests::the_copier_exports_a_class_and_leaves_every_object_and_alarm_to_the_app \
    client::cloudflare::modules::tests::only_a_signed_request_reaches_an_object_and_only_one_that_runs_this_copier \
    client::cloudflare::modules::tests::another_worker_bound_to_the_class_reads_no_object_without_a_signature \
    client::cloudflare::modules::tests::a_large_object_is_streamed_as_fast_as_it_is_read \
    client::cloudflare::modules::tests::a_worker_with_an_old_compatibility_date_is_copied_too; do
    # The others are named from the launcher's tests.
    local name="workerd::launcher::tests::$fixture"
    if [[ "$fixture" == client::* ]]; then name="$fixture"; fi
    if ! output=$(ORGANISM_TEST_PORT_RANGE="${ORGANISM_TEST_PORT_RANGE:-30000-32767}" \
      cargo test --bin organismctl "$name" \
        -- --ignored --exact --nocapture 2>&1); then
      printf '%s\n' "$output"
      return 1
    fi
    printf '%s\n' "$output"
    grep -Eq '1 passed; 0 failed' <<< "$output" || {
      echo "Generated workerd Config fixture $fixture did not execute exactly once" >&2
      return 1
    }
  done
}

# tools/organism-migrate is a standalone workspace (its own Cargo.lock), so
# `cargo test` at the root never builds it. Build it and run its tests here.
# The tests/export.rs fixtures are `#[ignore]`d: they need the pinned celld,
# which devenv and CI do not provide. They run too when ORGANISM_MIGRATE_TEST_CELLD
# names a celld, or one is on PATH; otherwise CI proves the tool and its fixtures
# build and run whatever tests do not need celld. They read the data back with
# the last workerd that reads layout 1, which is what the tool writes.
run_migrate_tool() {
  local manifest=tools/organism-migrate/Cargo.toml
  export ORGANISM_MIGRATE_TEST_WORKERD="${ORGANISM_MIGRATE_TEST_WORKERD:-$ORGANISM_TEST_PREVIOUS_WORKERD/workerd}"
  cargo test --locked --manifest-path "$manifest"
  if [[ -n "${ORGANISM_MIGRATE_TEST_CELLD:-}" ]] || command -v celld > /dev/null; then
    cargo test --locked --manifest-path "$manifest" --test export -- --ignored --test-threads=1
  else
    echo "Not run: organism-migrate's celld fixtures need the pinned celld (set ORGANISM_MIGRATE_TEST_CELLD)."
  fi
}

main() {
  local shard=$1
  if ! known_shard "$shard"; then
    echo "unknown shard: $shard" >&2
    return 2
  fi
  wait_for_seaweedfs
  case "$shard" in
    rust-*)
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
    stacks-*)
      run_stacks "${shard#stacks-}"
      ;;
  esac
}

# Sourced by changed-scope.sh for its helpers, without running a shard.
if [[ "${BASH_SOURCE[0]}" == "$0" ]]; then
  main "$@"
fi
