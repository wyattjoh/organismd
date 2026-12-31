#!/usr/bin/env bash
# Decides which parts of one CI shard, or whether the nix-package job, a change
# needs, from the files it changes. Prints run= and narrowed= and, when narrowed, rust_tests=,
# stack_files= and checks_only= as $GITHUB_OUTPUT lines; reasons go to stderr.
# `changed-scope.sh jobs` prints which of those jobs run at all, as shards= (a
# JSON list) and nix_package=, so that GitHub starts only them.
# A path that no narrower rule places widens its shard back to the full run,
# so a shard only skips what is proven out of scope. A pull request narrows to
# its files. A push narrows only when it changes nothing but documentation,
# the website and repository settings; any other push runs everything.
set -euo pipefail

# shellcheck source=.forgejo/scripts/test-shard.sh
source "$(dirname "$0")/test-shard.sh"

base=""

log() { echo "scope: $*" >&2; }

# Prints a full run of the shard.
full() {
  log "full run: $1"
  printf 'run=true\nnarrowed=false\n'
}

# Prints a narrowed run: run, rust_tests, stack_files, checks_only.
narrow() {
  printf 'run=%s\nnarrowed=true\nrust_tests=%s\nstack_files=%s\nchecks_only=%s\n' "$@"
}

# Prints the merge base of the base ref and HEAD. The ref is ORGANISM_SCOPE_BASE
# when set, else origin/$GITHUB_BASE_REF; BASE_SHA is the fallback.
merge_base() {
  local ref=${ORGANISM_SCOPE_BASE:-}
  if [[ -z "$ref" && -n "${GITHUB_BASE_REF:-}" ]]; then ref=origin/$GITHUB_BASE_REF; fi
  if [[ -n "$ref" ]] && git merge-base "$ref" HEAD 2>/dev/null; then return 0; fi
  if [[ -n "${BASE_SHA:-}" ]] && git merge-base "$BASE_SHA" HEAD 2>/dev/null; then return 0; fi
  return 1
}

# Prints the commit a push moved the branch from, which BASE_SHA names. It must
# be an ancestor: a new or rewritten branch has no such base.
push_base() {
  [[ -n "${BASE_SHA:-}" ]] && git merge-base --is-ancestor "$BASE_SHA" HEAD 2>/dev/null || return 1
  echo "$BASE_SHA"
}

# Prints the changed paths: the ORGANISM_SCOPE_CHANGED_FILES override when set,
# else the diff from the merge base. --no-renames lists both sides of a rename.
changed_files() {
  if [[ -n ${ORGANISM_SCOPE_CHANGED_FILES+x} ]]; then
    printf '%s\n' "$ORGANISM_SCOPE_CHANGED_FILES"
  else
    git diff --name-only --no-renames "$base" HEAD
  fi | sed '/^$/d'
}

# Prints checks when packages/alchemy/package.json changes only its version
# line, else alchemy. Without a diff to read, it is alchemy.
package_json_scope() {
  local diff changed
  if [[ -n ${ORGANISM_SCOPE_PACKAGE_JSON_DIFF+x} ]]; then
    diff=$ORGANISM_SCOPE_PACKAGE_JSON_DIFF
  else
    diff=$(git diff "$base" HEAD -- packages/alchemy/package.json 2>/dev/null) || diff=""
  fi
  changed=$(grep -E '^[+-]' <<< "$diff" | grep -vE '^(\+\+\+|---)' || true)
  if [[ -n "$changed" ]] && ! grep -qvE '"version":' <<< "$changed"; then
    echo checks
  else
    echo alchemy
  fi
}

# Prints the scope one changed path needs: docs (no shard), full, checks, alchemy, alchemy-lint
# (tests/alchemy_stacks.rs, which rust-1 still lints), console, stack (an Alchemy
# stack test file) or rust (a tests/<name>.rs binary). The order matters: the
# first matching rule wins.
classify() {
  case "$1" in
    src/* | Cargo.toml | Cargo.lock | build.rs | tests/harness/* | tests/fixtures/* | tests/*/* | nix/* | devenv.nix | devenv.yaml | devenv.lock | .forgejo/* | .github/workflows/* | .github/actions/* | packages/bun.lock | packages/package.json | packages/bunfig.toml | rust-toolchain* | .cargo/*)
      echo full ;;
    # The release-please changelog joins its trio as checks-only.
    packages/alchemy/CHANGELOG.md) echo checks ;;
    # The packages' format check covers their README files.
    packages/alchemy/README.md | packages/console/README.md) echo checks ;;
    packages/alchemy/test/stack/*/* | packages/alchemy/test/stack/harness.ts) echo alchemy ;;
    packages/alchemy/test/stack/*.test.ts) echo stack ;;
    tests/alchemy_stacks.rs) echo alchemy-lint ;;
    tests/*.rs) echo rust ;;
    packages/alchemy/package.json) package_json_scope ;;
    packages/alchemy/*) echo alchemy ;;
    packages/console/*) echo console ;;
    # No shard reads these. website.yml checks and deploys the website, and
    # test.yml scans every tracked file for real host names in a job of its own.
    website/* | docs/* | .claude/* | skills/*) echo docs ;;
    # The rest of .github configures GitHub, not a test.
    .github/*) echo checks ;;
    *.md | LICENSE) echo docs ;;
    .gitignore | .editorconfig | lefthook.yml | .release-please-manifest.json | release-please-config.json)
      echo checks ;;
    *) echo full ;;
  esac
}

# Prints whether the nix-package job runs: its inputs are what its `git archive`
# unpacks, and this decision and the workflows that run it.
nix_package() {
  local path
  while IFS= read -r path; do
    case "$path" in
      # git quotes a path with unusual characters, which no rule below matches.
      \"* | Cargo.toml | Cargo.lock | build.rs | src/* | nix/* | flake.nix | flake.lock | .github/workflows/test.yml | .forgejo/workflows/test.yml | .forgejo/scripts/changed-scope.sh)
        full "$path is an input of nix-package"
        return 0
        ;;
    esac
  done <<< "$1"
  log "no input of nix-package changed"
  narrow false "" "" false
}

# Succeeds when every path changed is documentation or a repository setting.
only_docs_or_checks() {
  local path
  while IFS= read -r path; do
    case "$(classify "$path")" in
      docs | checks) ;;
      *)
        log "$path needs the full run on a push"
        return 1
        ;;
    esac
  done <<< "$1"
}

# Prints which jobs run at all.
jobs() {
  local kind n shard decision shards="" nix
  for kind in rust stacks; do
    for ((n = 1; n <= SHARDS_PER_KIND; n++)); do
      shard=$kind-$n
      decision=$(decide "$shard")
      if [[ "$decision" == run=true* ]]; then shards="$shards,\"$shard\""; fi
    done
  done
  decision=$(decide nix-package)
  if [[ "$decision" == run=true* ]]; then nix=true; else nix=false; fi
  printf 'shards=[%s]\nnix_package=%s\n' "${shards#,}" "$nix"
}

decide() {
  local shard=$1 changed path scope name file owner n
  local alchemy=0 checks=0 console=0 lint=0
  local stack_changed="" rust_changed="" stack_files="" rust_tests=""

  if [[ "$shard" != nix-package ]] && ! known_shard "$shard"; then
    echo "unknown shard: $shard" >&2
    return 2
  fi
  n=${shard#*-}
  case "${GITHUB_EVENT_NAME:-}" in
    pull_request) base=$(merge_base) || base="" ;;
    push) base=$(push_base) || base="" ;;
    *)
      full "event is ${GITHUB_EVENT_NAME:-unset}, not pull_request or push"
      return 0
      ;;
  esac
  if [[ -z ${ORGANISM_SCOPE_CHANGED_FILES+x} && -z "$base" ]]; then
    full "the base of this change is unknown"
    return 0
  fi
  changed=$(changed_files) || {
    full "the changed files cannot be listed"
    return 0
  }
  if [[ -z "$changed" ]]; then
    full "no files changed"
    return 0
  fi
  if [[ "$GITHUB_EVENT_NAME" == push ]] && ! only_docs_or_checks "$changed"; then
    full "a push that changes more than documentation runs everything"
    return 0
  fi

  if [[ "$shard" == nix-package ]]; then
    nix_package "$changed"
    return 0
  fi

  while IFS= read -r path; do
    # Paths are split and globbed below, so anything unusual widens the run.
    case "$path" in
      *[[:space:]]* | *\** | *\?* | *\[*)
        full "$path has characters this script does not handle"
        return 0
        ;;
    esac
    scope=$(classify "$path")
    log "$path -> $scope"
    case "$scope" in
      full)
        full "$path is outside every narrower scope"
        return 0
        ;;
      alchemy) alchemy=1 ;;
      alchemy-lint)
        alchemy=1
        lint=1
        ;;
      docs) ;;
      checks) checks=1 ;;
      console) console=1 ;;
      stack) stack_changed="$stack_changed ${path#packages/alchemy/}" ;;
      rust) rust_changed="$rust_changed $path" ;;
    esac
  done <<< "$changed"

  case "$shard" in
    rust-*)
      for path in $rust_changed; do
        name=$(basename "$path" .rs)
        [[ -f "$path" && "$(rust_shard_of "$name")" == "$n" ]] || continue
        rust_tests="$rust_tests --test $name"
      done
      # rust-1 runs its lint and unit tests for any Rust change, since clippy
      # lints tests/alchemy_stacks.rs too; the other shards run only their binaries.
      if [[ "$shard" == rust-1 ]]; then
        if [[ -z "$rust_changed" ]] && (( ! lint )); then
          narrow false "" "" false
          return 0
        fi
      elif [[ -z "$rust_tests" ]]; then
        narrow false "" "" false
        return 0
      fi
      narrow true "${rust_tests# }" "" false
      ;;
    stacks-*)
      if (( alchemy )); then
        full "packages/alchemy changed, so every stack file runs"
        return 0
      fi
      # packages/console runs its stack test in stacks-1, whichever shard owns it.
      if (( console )); then stack_changed="$stack_changed test/stack/console.test.ts"; fi
      for file in $stack_changed; do
        [[ -f "packages/alchemy/$file" ]] || continue
        owner=$(stack_shard_of "$file")
        if [[ "$file" == test/stack/console.test.ts ]] && (( console )); then owner=1; fi
        [[ "$owner" == "$n" ]] || continue
        case " $stack_files " in *" $file "*) continue ;; esac
        stack_files="$stack_files $file"
      done
      if [[ "$shard" == stacks-1 ]]; then
        # Checks run for any change here; stack files only when this shard owns one.
        if (( checks == 0 )) && [[ -z "$stack_changed" ]]; then
          narrow false "" "" false
          return 0
        fi
        if [[ -z "$stack_files" ]]; then
          narrow true "" "" true
        else
          narrow true "" "${stack_files# }" false
        fi
      else
        if [[ -z "$stack_files" ]]; then
          narrow false "" "" false
          return 0
        fi
        narrow true "" "${stack_files# }" false
      fi
      ;;
  esac
}

if [[ "${1:-}" == jobs ]]; then jobs; else decide "$@"; fi
