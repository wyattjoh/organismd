#!/usr/bin/env bash
set -euo pipefail

scope="$(dirname "$0")/changed-scope.sh"

# Prints one shard's decision on a single line, for the given event and files,
# in Forgejo's layout of three shards of each kind unless SHARDS says otherwise.
decide() {
  local shard=$1 event=$2 files=$3 package_diff=$4
  env -u BASE_SHA -u GITHUB_BASE_REF GITHUB_EVENT_NAME="$event" \
    ORGANISM_SHARDS_PER_KIND="${SHARDS:-3}" \
    ORGANISM_SCOPE_CHANGED_FILES="$files" ORGANISM_SCOPE_PACKAGE_JSON_DIFF="$package_diff" \
    bash "$scope" "$shard" 2>/dev/null | paste -sd' ' -
}

# check <name> <event> <files> <package.json diff> then the expected decision
# of rust-1, rust-2, rust-3, stacks-1, stacks-2 and stacks-3 in that order.
check() {
  local name=$1 event=$2 files=$3 package_diff=$4 shard want got
  shift 4
  for shard in rust-1 rust-2 rust-3 stacks-1 stacks-2 stacks-3; do
    want=$1
    shift
    got=$(decide "$shard" "$event" "$files" "$package_diff")
    if [[ "$got" != "$want" ]]; then
      echo "$name: $shard: expected [$want], got [$got]" >&2
      exit 1
    fi
  done
}

full='run=true narrowed=false'
skip='run=false narrowed=true rust_tests= stack_files= checks_only=false'
checks_only='run=true narrowed=true rust_tests= stack_files= checks_only=true'
version_diff='diff --git a/packages/alchemy/package.json b/packages/alchemy/package.json
--- a/packages/alchemy/package.json
+++ b/packages/alchemy/package.json
@@ -1,3 +1,3 @@
   "name": "organism-alchemy",
-  "version": "0.6.0",
+  "version": "0.7.0",
   "type": "module",'
dependency_diff='diff --git a/packages/alchemy/package.json b/packages/alchemy/package.json
--- a/packages/alchemy/package.json
+++ b/packages/alchemy/package.json
@@ -1,3 +1,3 @@
   "name": "organism-alchemy",
-  "version": "0.6.0",
+  "version": "0.7.0",
+  "effect": "4.0.0-rc.118",'
release_please=$'.release-please-manifest.json\npackages/alchemy/CHANGELOG.md\npackages/alchemy/package.json'

# rust-1 runs its lint and unit tests for any Rust change, with no binary.
lint='run=true narrowed=true rust_tests= stack_files= checks_only=false'

check src pull_request 'src/main.rs' '' \
  "$full" "$full" "$full" "$full" "$full" "$full"

check commit-only pull_request 'tests/commit.rs' '' \
  "$lint" "$skip" \
  'run=true narrowed=true rust_tests=--test commit stack_files= checks_only=false' \
  "$skip" "$skip" "$skip"

check commit-and-supervision pull_request $'tests/commit.rs\ntests/supervision.rs' '' \
  "$lint" \
  'run=true narrowed=true rust_tests=--test supervision stack_files= checks_only=false' \
  'run=true narrowed=true rust_tests=--test commit stack_files= checks_only=false' \
  "$skip" "$skip" "$skip"

check tailscale-only pull_request 'tests/tailscale.rs' '' \
  "$lint" "$skip" \
  'run=true narrowed=true rust_tests=--test tailscale stack_files= checks_only=false' \
  "$skip" "$skip" "$skip"

check alchemy-src pull_request 'packages/alchemy/src/x.ts' '' \
  "$skip" "$skip" "$skip" "$full" "$full" "$full"

check vite-stack pull_request 'packages/alchemy/test/stack/vite.test.ts' '' \
  "$skip" "$skip" "$skip" "$checks_only" \
  'run=true narrowed=true rust_tests= stack_files=test/stack/vite.test.ts checks_only=false' \
  "$skip"

check public-stack pull_request 'packages/alchemy/test/stack/public.test.ts' '' \
  "$skip" "$skip" "$skip" "$checks_only" \
  'run=true narrowed=true rust_tests= stack_files=test/stack/public.test.ts checks_only=false' \
  "$skip"

check console-src pull_request 'packages/console/src/x.ts' '' \
  "$skip" "$skip" "$skip" \
  'run=true narrowed=true rust_tests= stack_files=test/stack/console.test.ts checks_only=false' \
  "$skip" "$skip"

docs=$'docs/guide.md\nREADME.md\nskills/organismd/SKILL.md\nskills/organismd/agents/openai.yaml\nwebsite/src/Docs.ts\n.claude/rules/tooling.md\nLICENSE'
for event in pull_request push; do
  check "docs-only $event" "$event" "$docs" '' \
    "$skip" "$skip" "$skip" "$skip" "$skip" "$skip"
  check "settings $event" "$event" $'README.md\nlefthook.yml' '' \
    "$skip" "$skip" "$skip" "$checks_only" "$skip" "$skip"
done

check package-readme pull_request 'packages/alchemy/README.md' '' \
  "$skip" "$skip" "$skip" "$checks_only" "$skip" "$skip"

check nested-readme pull_request 'tools/organism-migrate/README.md' '' \
  "$skip" "$skip" "$skip" "$skip" "$skip" "$skip"

check docs-and-src pull_request $'docs/guide.md\ntests/commit.rs' '' \
  "$lint" "$skip" \
  'run=true narrowed=true rust_tests=--test commit stack_files= checks_only=false' \
  "$skip" "$skip" "$skip"

check release-please-version pull_request "$release_please" "$version_diff" \
  "$skip" "$skip" "$skip" "$checks_only" "$skip" "$skip"

check release-please-dependency pull_request "$release_please" "$dependency_diff" \
  "$skip" "$skip" "$skip" "$full" "$full" "$full"

check unknown-path pull_request 'Makefile' '' \
  "$full" "$full" "$full" "$full" "$full" "$full"

check github-workflow pull_request '.github/workflows/test.yml' '' \
  "$full" "$full" "$full" "$full" "$full" "$full"

check github-config pull_request '.github/dependabot.yml' '' \
  "$skip" "$skip" "$skip" "$checks_only" "$skip" "$skip"

check empty-list pull_request '' '' \
  "$full" "$full" "$full" "$full" "$full" "$full"

# A push narrows for documentation alone: one test file runs everything.
check push-test-file push $'docs/guide.md\ntests/commit.rs' '' \
  "$full" "$full" "$full" "$full" "$full" "$full"

check dispatch workflow_dispatch 'docs/guide.md' '' \
  "$full" "$full" "$full" "$full" "$full" "$full"

check alchemy-harness pull_request 'packages/alchemy/test/stack/harness.ts' '' \
  "$skip" "$skip" "$skip" "$full" "$full" "$full"

check rust-and-stack pull_request $'tests/commit.rs\npackages/alchemy/test/stack/vite.test.ts' '' \
  "$lint" "$skip" \
  'run=true narrowed=true rust_tests=--test commit stack_files= checks_only=false' \
  "$checks_only" \
  'run=true narrowed=true rust_tests= stack_files=test/stack/vite.test.ts checks_only=false' \
  "$skip"

check alchemy-stacks-rs pull_request 'tests/alchemy_stacks.rs' '' \
  "$lint" "$skip" "$skip" "$full" "$full" "$full"

check alchemy-stacks-and-commit pull_request $'tests/alchemy_stacks.rs\ntests/commit.rs' '' \
  "$lint" "$skip" \
  'run=true narrowed=true rust_tests=--test commit stack_files= checks_only=false' \
  "$full" "$full" "$full"

check deleted-stack pull_request 'packages/alchemy/test/stack/gone.test.ts' '' \
  "$skip" "$skip" "$skip" "$checks_only" "$skip" "$skip"

# rust-1 owns a binary of its own, so it runs that binary with its lint and unit tests.
check public-only pull_request 'tests/public.rs' '' \
  'run=true narrowed=true rust_tests=--test public stack_files= checks_only=false' \
  "$skip" "$skip" "$skip" "$skip" "$skip"

check workerd-activation-only pull_request 'tests/workerd_activation.rs' '' \
  "$lint" \
  'run=true narrowed=true rust_tests=--test workerd_activation stack_files= checks_only=false' \
  "$skip" "$skip" "$skip" "$skip"

# Changes to the producer, test harness, build inputs, or runtime package select
# the full shard; the full selection must actually contain the App API test.
for dependency in src/workerd/config.rs tests/harness/daemon.rs build.rs Cargo.lock nix/workerd.nix devenv.nix; do
  check "workerd dependency: $dependency" pull_request "$dependency" '' \
    "$full" "$full" "$full" "$full" "$full" "$full"
done
for count in 3 6; do
  (
    export ORGANISM_SHARDS_PER_KIND=$count
    source "$(dirname "$scope")/test-shard.sh"
    unset ORGANISM_SCOPE_NARROWED
    for ((shard = 1; shard <= count; shard++)); do
      args=$(rust_test_args "$shard")
      selected=$(grep -oE -- '--test workerd_activation( |$)' <<< "$args" || true)
      expected=''
      if [[ "$shard" == 2 ]]; then expected='--test workerd_activation '; fi
      if [[ "$selected" != "$expected" ]]; then
        echo "full rust-$shard of $count: expected [$expected], got [$selected]" >&2
        exit 1
      fi
    done
  )
done

# Stack files owned by different shards each run only where they are owned.
check queues-and-worker pull_request $'packages/alchemy/test/stack/queues.test.ts\npackages/alchemy/test/stack/worker.test.ts' '' \
  "$skip" "$skip" "$skip" \
  'run=true narrowed=true rust_tests= stack_files=test/stack/queues.test.ts checks_only=false' \
  'run=true narrowed=true rust_tests= stack_files=test/stack/worker.test.ts checks_only=false' \
  "$skip"

# The console override keeps console.test.ts in stacks-1 even when that file itself changed.
check console-src-and-test pull_request $'packages/console/src/x.ts\npackages/alchemy/test/stack/console.test.ts' '' \
  "$skip" "$skip" "$skip" \
  'run=true narrowed=true rust_tests= stack_files=test/stack/console.test.ts checks_only=false' \
  "$skip" "$skip"

# check_nix <name> <event> <files> <decision of the nix-package job>
check_nix() {
  local got
  got=$(decide nix-package "$2" "$3" '')
  if [[ "$got" != "$4" ]]; then
    echo "$1: nix-package: expected [$4], got [$got]" >&2
    exit 1
  fi
}

for input in Cargo.toml Cargo.lock build.rs src/main.rs nix/workerd.nix flake.nix flake.lock \
  .github/workflows/test.yml .forgejo/workflows/test.yml .forgejo/scripts/changed-scope.sh \
  '"src/\303\251.rs"'; do
  check_nix "input: $input" pull_request $'README.md\n'"$input" "$full"
done
check_nix no-input pull_request $'docs/nix.md\ntests/commit.rs\npackages/alchemy/src/x.ts\ndevenv.nix\nMakefile' "$skip"
check_nix empty-list pull_request '' "$full"
check_nix push-docs push 'docs/guide.md' "$skip"
check_nix push-tests push 'tests/commit.rs' "$full"
nix_unknown_base=$(env -u BASE_SHA -u GITHUB_BASE_REF -u ORGANISM_SCOPE_CHANGED_FILES \
  GITHUB_EVENT_NAME=pull_request ORGANISM_SCOPE_BASE=no-such-ref-for-scope \
  bash "$scope" nix-package 2>/dev/null | paste -sd' ' -)
if [[ "$nix_unknown_base" != "$full" ]]; then
  echo "unknown base: nix-package: expected [$full], got [$nix_unknown_base]" >&2
  exit 1
fi

# check_jobs <name> <event> <files> <the jobs that start, in GitHub's layout>
check_jobs() {
  local got
  got=$(SHARDS=6 decide jobs "$2" "$3" '')
  if [[ "$got" != "$4" ]]; then
    echo "$1: jobs: expected [$4], got [$got]" >&2
    exit 1
  fi
}

every='shards=["rust-1","rust-2","rust-3","rust-4","rust-5","rust-6","stacks-1","stacks-2","stacks-3","stacks-4","stacks-5","stacks-6"] nix_package=true'
check_jobs docs pull_request "$docs" 'shards=[] nix_package=false'
check_jobs push-docs push "$docs" 'shards=[] nix_package=false'
check_jobs one-test pull_request 'tests/commit.rs' 'shards=["rust-1","rust-6"] nix_package=false'
check_jobs src pull_request 'src/main.rs' "$every"
check_jobs push-test push 'tests/commit.rs' "$every"
check_jobs dispatch workflow_dispatch 'docs/guide.md' "$every"

# A push whose base is missing, all zeros (a new branch) or not an ancestor
# runs everything.
for before in '' 0000000000000000000000000000000000000000 no-such-commit; do
  got=$(env -u GITHUB_BASE_REF -u ORGANISM_SCOPE_CHANGED_FILES GITHUB_EVENT_NAME=push \
    BASE_SHA="$before" bash "$scope" stacks-1 2>/dev/null | paste -sd' ' -)
  if [[ "$got" != "$full" ]]; then
    echo "push from [$before]: expected [$full], got [$got]" >&2
    exit 1
  fi
done

# An unknown base must widen the run rather than skip it.
unknown_base=$(env -u BASE_SHA -u GITHUB_BASE_REF -u ORGANISM_SCOPE_CHANGED_FILES \
  GITHUB_EVENT_NAME=pull_request ORGANISM_SCOPE_BASE=no-such-ref-for-scope \
  bash "$scope" stacks-1 2>/dev/null | paste -sd' ' -)
if [[ "$unknown_base" != "$full" ]]; then
  echo "unknown base: expected [$full], got [$unknown_base]" >&2
  exit 1
fi

if bash "$scope" no-such-shard >/dev/null 2>&1; then
  echo 'an unknown shard must fail' >&2
  exit 1
fi

# A full run's shards together select every test binary and stack file exactly
# once, in Forgejo's layout and in GitHub's.
for count in 3 6; do
  (
    export ORGANISM_SHARDS_PER_KIND=$count
    source "$(dirname "$scope")/test-shard.sh"
    unset ORGANISM_SCOPE_NARROWED
    want=$(ls tests/*.rs | sed 's|^tests/||; s|\.rs$||' | grep -vx alchemy_stacks | sort)
    got=$(for ((n = 1; n <= count; n++)); do rust_args "$n"; done | sed 's/--test //g' | tr ' ' '\n' | sed '/^$/d' | sort)
    [[ "$got" == "$want" ]] || { echo "$count rust shards do not select every binary once" >&2; exit 1; }
    want=$(cd packages/alchemy && ls test/stack/*.test.ts | sort)
    got=$(for ((n = 1; n <= count; n++)); do stack_files "$n"; done | tr ' ' '\n' | sed '/^$/d' | sort)
    [[ "$got" == "$want" ]] || { echo "$count stacks shards do not select every file once" >&2; exit 1; }
  )
done

# GitHub's six shards of each kind narrow by the same rules.
check_github() {
  local shard=$1 files=$2 want=$3 got
  got=$(SHARDS=6 decide "$shard" pull_request "$files" '')
  if [[ "$got" != "$want" ]]; then
    echo "github $files: $shard: expected [$want], got [$got]" >&2
    exit 1
  fi
}

check_github rust-6 'tests/commit.rs' \
  'run=true narrowed=true rust_tests=--test commit stack_files= checks_only=false'
check_github rust-3 'tests/commit.rs' "$skip"
check_github rust-1 'tests/commit.rs' "$lint"
check_github stacks-5 'packages/alchemy/test/stack/vite.test.ts' \
  'run=true narrowed=true rust_tests= stack_files=test/stack/vite.test.ts checks_only=false'
check_github stacks-2 'packages/alchemy/test/stack/vite.test.ts' "$skip"
check_github stacks-1 'packages/console/src/x.ts' \
  'run=true narrowed=true rust_tests= stack_files=test/stack/console.test.ts checks_only=false'
check_github stacks-6 'packages/console/src/x.ts' "$skip"
for shard in rust-{1..6} stacks-{1..6}; do check_github "$shard" 'src/main.rs' "$full"; done
for shard in rust-7 stacks-0; do
  if SHARDS=6 decide "$shard" pull_request 'src/main.rs' '' >/dev/null; then
    echo "an unknown shard must fail: $shard" >&2
    exit 1
  fi
done
if decide rust-4 pull_request 'src/main.rs' '' >/dev/null; then
  echo 'rust-4 is not a shard of three' >&2
  exit 1
fi

echo 'change-scoped shard decisions passed'
