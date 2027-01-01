#!/usr/bin/env bash
# Builds the workerd that nix/workerd.nix installs on x86_64-linux: the release
# of src/workerd-version with workerd-connect-tls.patch, built as Cloudflare
# builds its own, and tested. Needs Nix, about 25 GB of disk and
# 12 GB of memory (Bazel may plan for up to 26 GB). Uploads nothing.
#
#   nix/workerd-build.sh <work directory>
#
# The work directory keeps the downloads and the compiled objects, so a second
# run is short. JOBS (default 8) bounds the processes at once.
set -euo pipefail

# The commit of the release's tag.
commit=8163594ee5ed57aa893f56ef5609473600e993f0
nix=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
version=$(<"$nix/../src/workerd-version")
mkdir -p "${1:?usage: workerd-build.sh <work directory>}"
work=$(cd "$1" && pwd)
jobs=${JOBS:-8}

if [[ "$(uname -sm)" != "Linux x86_64" ]]; then
  echo "workerd-build.sh builds on x86_64 Linux only" >&2
  exit 1
fi

if [[ ! -d "$work/src/.git" ]]; then
  git clone --depth 1 --branch "v$version" https://github.com/cloudflare/workerd "$work/src"
fi
cd "$work/src"
if [[ "$(git rev-parse HEAD)" != "$commit" ]]; then
  echo "$work/src is not workerd v$version at $commit" >&2
  exit 1
fi
git reset --quiet --hard
git clean --quiet -fd src
git apply "$nix/workerd-connect-tls.patch"

locked="(builtins.fromJSON (builtins.readFile $nix/../flake.lock)).nodes.nixpkgs.locked"
nixpkgs=$(nix eval --raw --impure --expr "(builtins.fetchTree $locked).outPath")
nix build --out-link "$work/env" --impure --expr \
  "(import $nixpkgs { system = \"x86_64-linux\"; }).callPackage $nix/workerd-build-env.nix { }"

tests=//src/workerd/api/tests
# --strip=always and release_linux_x64 are upstream's release job
# (.github/workflows/release.yml). The linker runs its own threads, so JOBS
# bounds them too.
BAZELISK_HOME="$work/bazelisk" PATH=/usr/bin:/bin \
  "$work/env/bin/workerd-build-env" -c 'exec bazelisk "$@"' bazelisk \
  --output_user_root="$work/root" test \
  --config=release_linux_x64 --strip=always \
  --jobs="$jobs" --local_resources=cpu="$jobs" --local_resources=memory=26000 \
  --linkopt="-Wl,--thinlto-jobs=$jobs" \
  --color=no --curses=no --show_progress_rate_limit=60 --test_output=errors \
  //src/workerd/server:workerd \
  //src/rust/cxx/kj-hyper:kj-hyper_test \
  "$tests:external-connect-tls-test@" \
  "$tests:external-connect-tls-test@all-compat-flags" \
  "$tests:external-connect-tls-test@all-autogates" \
  "$tests:connect-handler-test@" \
  "$tests:connect-handler-starttls-close-test@" \
  "$tests:sockets-connect-error-test@"

asset=$work/workerd-linux-64
install -m 0755 "$work/src/bazel-bin/src/workerd/server/workerd" "$asset"
"$asset" --version
nix hash file "$asset"
sha256sum "$asset"
