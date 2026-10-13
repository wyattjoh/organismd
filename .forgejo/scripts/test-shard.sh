#!/usr/bin/env bash
# Runs one shard of the full suite inside `devenv shell`, with MinIO already
# up. The integration tests run one at a time (RUST_TEST_THREADS=1), so CI
# splits them across parallel jobs instead.
#
# RUST_FIRST names the Rust test binaries of rust-1; every other binary runs
# in rust-2. STACKS_FIRST (stacks-1) and STACKS_REST (stacks-2) together name
# every Alchemy stack file, balanced by their measured durations; stacks-1 also
# runs the checks, so its list is about a minute shorter. A stack file in
# neither list goes to a shard by a checksum of its own name, so adding one
# never moves another file. Add a new stack file to a list once its duration
# is known, and keep the two lists close in duration.
set -euo pipefail

RUST_FIRST=(tailscale state_service commit_secrets supervision)
STACKS_FIRST=(
  test/stack/member-bindings.test.ts
  test/stack/queues.test.ts
  test/stack/state.test.ts
  test/stack/bindings.test.ts
  test/stack/component.test.ts
  test/stack/secrets.test.ts
  test/stack/websockets.test.ts
)
STACKS_REST=(
  test/stack/worker.test.ts
  test/stack/console.test.ts
  test/stack/plain.test.ts
  test/stack/roll.test.ts
  test/stack/vite.test.ts
  test/stack/assets-only.test.ts
  test/stack/astro.test.ts
  test/stack/tailscale.test.ts
  test/stack/app.test.ts
  test/stack/public.test.ts
  test/stack/roots.test.ts
  test/stack/containers.test.ts
  test/stack/adopt.test.ts
  test/stack/recovery.test.ts
  test/stack/replacement.test.ts
  test/stack/assets.test.ts
)

contains() {
  local needle=$1 item
  shift
  for item in "$@"; do
    [[ "$item" == "$needle" ]] && return 0
  done
  return 1
}

# Prints `--test <name>` for each integration test binary in the chosen half.
rust_args() {
  local half=$1 file name
  for file in tests/*.rs; do
    name=$(basename "$file" .rs)
    [[ "$name" == alchemy_stacks ]] && continue
    if contains "$name" "${RUST_FIRST[@]}"; then
      [[ "$half" == first ]] && printf -- '--test %s ' "$name"
    else
      [[ "$half" == rest ]] && printf -- '--test %s ' "$name"
    fi
  done
}

# Prints which half runs the Alchemy stack file named relative to the package.
stack_half() {
  local file=$1
  if contains "$file" "${STACKS_FIRST[@]}"; then
    echo first
  elif contains "$file" "${STACKS_REST[@]}"; then
    echo rest
  elif (( $(cksum <<< "$file" | cut -d' ' -f1) % 2 )); then
    echo rest
  else
    echo first
  fi
}

# Prints the Alchemy stack files in the chosen half, relative to the package.
stack_files() {
  local half=$1 file
  for file in packages/alchemy/test/stack/*.test.ts; do
    file=${file#packages/alchemy/}
    if [[ "$(stack_half "$file")" == "$half" ]]; then printf '%s ' "$file"; fi
  done
}

# The formatting and package checks, which need neither MinIO nor a build.
checks() {
  cargo fmt --check
  bun install --cwd packages --frozen-lockfile
  bash .forgejo/scripts/publish-alchemy-test.sh
  local package
  for package in alchemy console; do
    bun run --cwd "packages/$package" format:check
    bun run --cwd "packages/$package" lint
    bun run --cwd "packages/$package" typecheck
    bun run --cwd "packages/$package" test
  done
  bun run --cwd packages/console build
}

wait_for_minio() {
  local deadline=$((SECONDS + 60))
  until curl -sf "http://127.0.0.1:${MINIO_PORT}/minio/health/live" > /dev/null; do
    if ((SECONDS >= deadline)); then
      echo "MinIO did not become ready on port ${MINIO_PORT} within 60s" >&2
      return 1
    fi
    sleep 1
  done
}

main() {
  local shard=$1
  wait_for_minio
  case "$shard" in
    rust-1)
      cargo clippy --all-targets -- -D warnings
      # shellcheck disable=SC2046
      cargo test $(rust_args first)
      ;;
    rust-2)
      # shellcheck disable=SC2046
      cargo test --bins $(rust_args rest)
      ;;
    stacks-1)
      checks
      ORGANISM_STACK_TESTS=$(stack_files first) cargo test --test alchemy_stacks -- --nocapture
      ;;
    stacks-2)
      ORGANISM_STACK_TESTS=$(stack_files rest) cargo test --test alchemy_stacks -- --nocapture
      ;;
    *)
      echo "unknown shard: $shard" >&2
      return 2
      ;;
  esac
}

main "$@"
