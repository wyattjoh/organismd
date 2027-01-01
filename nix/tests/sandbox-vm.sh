#!/usr/bin/env bash
# Runs Rust test binaries under the Landlock sandbox in the virtual machine of
# sandbox-vm.nix, for a host whose kernel is too old for it. Run it from the
# checkout, inside the devenv shell:
#
#   bash nix/tests/sandbox-vm.sh [test binary...]
#
# organismctl names the unit tests. Without a name it runs the binaries that
# lean on the sandbox and the cgroups.
# ORGANISM_VM_TIMEOUT limits the machine's life, in the form timeout(1) takes.
set -euo pipefail

cd "$(dirname "$0")/../.."
tests=("$@")
if ((${#tests[@]} == 0)); then tests=(organismctl sandbox outbound workerd_activation commit supervision status tailscale conversion way_back metrics_api); fi

# Before the build, so a host without KVM fails at once.
if [[ ! -r /dev/kvm || ! -w /dev/kvm ]]; then
  echo "The sandbox tests need KVM, and /dev/kvm is missing or not accessible:" >&2
  ls -l /dev/kvm >&2 || true
  exit 1
fi

job=$(mktemp -d)
trap 'rm -rf "$job"' EXIT
# The machine's test user is none of the host's.
chmod 0755 "$job"

args=()
for name in "${tests[@]}"; do
  if [[ "$name" == organismctl ]]; then args+=(--bin organismctl); else args+=(--test "$name"); fi
done
cargo test --no-run "${args[@]}"
mapfile -t binaries < <(cargo test --no-run --message-format=json "${args[@]}" 2> /dev/null |
  jq -r 'select(.reason == "compiler-artifact" and .profile.test and .executable) | .executable')
if ((${#binaries[@]} != ${#tests[@]})); then
  echo "Expected ${#tests[@]} test binaries, found ${#binaries[@]}" >&2
  exit 1
fi

seaweedfs=$(devenv eval processes.seaweedfs.exec | jq -r '."processes.seaweedfs.exec"')
if [[ ! -x "$seaweedfs" ]]; then
  echo "SeaweedFS's start script is not built: $seaweedfs" >&2
  exit 1
fi

# Only named variables reach the machine, never the caller's whole environment.
checkout=$PWD
export ORGANISM_REQUIRE_SANDBOX=1
export ORGANISM_TEST_SANDBOX=landlock
export ORGANISM_TEST_CGROUP=1
export ORGANISM_TEST_MEMORY_MB=${ORGANISM_TEST_MEMORY_MB:-4096}
export RUST_TEST_THREADS=1
declare -p checkout seaweedfs binaries PATH RUST_TEST_THREADS \
  "${!ORGANISM_TEST_@}" "${!ORGANISM_REQUIRE_@}" > "$job/job.env"

vm=$(nix build --no-link --print-out-paths ".#nixosTests.x86_64-linux.sandbox-vm")
mkdir -p .devenv/state
status=0
# The machine's own temporary files go with the job directory.
TMPDIR=$job ORGANISM_VM_JOB=$job ORGANISM_VM_CHECKOUT=$checkout \
  timeout --kill-after=30s "${ORGANISM_VM_TIMEOUT:-60m}" \
  "$vm/bin/run-sandbox-vm-vm" < /dev/null || status=$?

if ((status != 0)); then
  echo "The machine ended with status $status (124: it ran out of time)" >&2
  exit 1
fi
result=$(cat "$job/result" 2> /dev/null || true)
if [[ "$result" != "success 0" ]]; then
  echo "The sandbox tests failed: ${result:-the machine ended without a result}" >&2
  exit 1
fi
echo "The sandbox tests passed"
