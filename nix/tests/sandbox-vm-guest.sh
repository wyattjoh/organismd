#!/usr/bin/env bash
# Runs the test binaries inside the machine of sandbox-vm.nix, as its
# unprivileged user, with the variables sandbox-vm.sh wrote to job.env.
# shellcheck disable=SC2154
set -euo pipefail

# The console may be in the middle of a line.
printf '\nKernel: %s\n' "$(uname -r)"
# landlock_create_ruleset(NULL, 0, LANDLOCK_CREATE_RULESET_VERSION)
perl -e 'my $abi = syscall(444, 0, 0, 1);
  $abi >= 9 or die "Landlock: ABI $abi, but the sandbox needs 9\n";
  print "Landlock: ABI $abi\n";'

"$seaweedfs" > "$HOME/seaweedfs.log" 2>&1 &
deadline=$((SECONDS + 60))
until curl -sS --max-time 2 -o /dev/null "$ORGANISM_TEST_S3_ENDPOINT/" 2> /dev/null; do
  if ((SECONDS >= deadline)); then
    echo "SeaweedFS did not become ready at $ORGANISM_TEST_S3_ENDPOINT within 60s" >&2
    tail -n 50 "$HOME/seaweedfs.log" >&2
    exit 1
  fi
  sleep 1
done

# Run every binary, as cargo test --no-fail-fast does, and fail at the end.
failed=()
for binary in "${binaries[@]}"; do
  name=$(basename "$binary")
  name=${name%-*}
  started=$SECONDS
  # One at a time, but for a suite that mostly waits: alone it takes longer
  # than the rest together.
  threads=$RUST_TEST_THREADS
  if [[ "$name" == tailscale ]]; then threads=4; fi
  echo "::group::$name"
  RUST_TEST_THREADS=$threads "$binary" || failed+=("$name")
  echo "::endgroup::"
  echo "$name took $((SECONDS - started))s"
done

free -m
df -h /
service=/sys/fs/cgroup$(dirname "$(cut -d: -f3 /proc/self/cgroup)")
echo "Peak memory of the tests, page cache included: $(($(< "$service/memory.peak") / 1048576)) MiB"
if ((${#failed[@]})); then
  echo "Failed: ${failed[*]}" >&2
  exit 1
fi
