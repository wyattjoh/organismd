{ pkgs, lib, config, inputs, ... }:

let
  rootHash = builtins.hashString "sha256" config.devenv.root;
  storeBasePort = 20000 + lib.mod (lib.fromHexString (builtins.substring 0 8 rootHash)) 10000;
  s3Override = builtins.getEnv "ORGANISM_TEST_S3_PORT";
  testPortRange = builtins.getEnv "ORGANISM_TEST_PORT_RANGE";
  s3Port = if s3Override != "" then lib.toInt s3Override else storeBasePort + 3;
  masterPort = s3Port - 3;
  volumePort = s3Port - 2;
  filerPort = s3Port - 1;
  storeAddress = port: "127.0.0.1:${toString port}";
  storeDir = "${config.devenv.state}/seaweedfs";
  storeConfig = pkgs.writeText "organism-test-seaweedfs-s3.json" (builtins.toJSON {
    identities = [
      {
        name = "organism-test-admin";
        credentials = [ { accessKey = "organism-test-admin"; secretKey = "organism-test-admin-secret"; } ];
        actions = [ "Read" "Write" "List" "Admin" ];
      }
      {
        name = "organism-test-object-only";
        credentials = [ { accessKey = "organism-test-object-only"; secretKey = "organism-test-object-only-secret"; } ];
        actions = [ "Read" "Write" "List" ];
      }
    ];
  });
  sccacheId = builtins.substring 0 12 (builtins.hashString "sha256" "${pkgs.sccache}");
  seaweedStart = pkgs.writeShellScript "seaweedfs-start" ''
    test_port_range=${lib.escapeShellArg testPortRange}
    if [[ -n "$test_port_range" ]]; then
      if [[ ! "$test_port_range" =~ ^([0-9]+)-([0-9]+)$ ]]; then
        echo "ORGANISM_TEST_PORT_RANGE must be <first>-<last>: $test_port_range" >&2
        exit 1
      fi
      test_port_first=''${BASH_REMATCH[1]}
      test_port_last=''${BASH_REMATCH[2]}
      for port in ${toString masterPort} ${toString volumePort} ${toString filerPort} ${toString s3Port}; do
        if ((port >= test_port_first && port <= test_port_last)); then
          echo "SeaweedFS port $port overlaps ORGANISM_TEST_PORT_RANGE=$test_port_range." >&2
          echo "Set ORGANISM_TEST_S3_PORT so its four ports are outside that range and retry." >&2
          exit 1
        fi
      done
    fi
    for port in ${toString masterPort} ${toString volumePort} ${toString filerPort} ${toString s3Port}; do
      if (exec 3<>"/dev/tcp/127.0.0.1/$port") 2>/dev/null; then
        echo "SeaweedFS cannot start: port $port on 127.0.0.1 is already in use." >&2
        echo "Set ORGANISM_TEST_S3_PORT to an available S3 port and retry." >&2
        exit 1
      fi
    done
    # Integration data is disposable; don't retain stale volumes between runs.
    rm -rf ${lib.escapeShellArg storeDir}
    mkdir -p ${lib.escapeShellArg storeDir}
    exec ${lib.escapeShellArgs [
      "${pkgs.seaweedfs}/bin/weed"
      "server"
      "-dir=${storeDir}"
      "-ip=127.0.0.1"
      "-ip.bind=127.0.0.1"
      "-master.port=${toString masterPort}"
      "-master.telemetry=false"
      "-master.volumeSizeLimitMB=128"
      "-volume.port=${toString volumePort}"
      "-volume.max=4096"
      "-filer"
      "-filer.port=${toString filerPort}"
      "-filer.localSocket=${storeDir}/filer.sock"
      "-s3"
      "-s3.port=${toString s3Port}"
      "-s3.config=${storeConfig}"
      "-s3.iam=true"
      "-s3.iam.readOnly=false"
    ]}
  '';
in
{
  languages.rust = {
    enable = true;
    channel = "stable";
    version = "1.100.0";
  };

  # Checkouts share compiled dependencies through one sccache daemon and disk
  # cache of their own, so a new worktree doesn't rebuild every crate. Client-side
  # mode compiles in the calling process and uses the daemon only for storage,
  # so the daemon never holds on to a rustc path that a GC or a removed worktree
  # can take away. Incremental compilation can't be cached and costs about as
  # much disk as the dependencies, so it's off.
  #
  # Rust cache keys need no base directories: dependencies build with their
  # registry directory as cwd, and paths under target/ stay out of the key.
  env.RUSTC_WRAPPER = "${pkgs.sccache}/bin/sccache";
  env.SCCACHE_CLIENT_SIDE = "1";
  env.CARGO_INCREMENTAL = "0";

  # The daemon listens on its own socket, not the default port a daemon from
  # outside this project may hold. Each sccache build gets its own socket, since
  # another build's daemon may not speak its protocol, so checkouts on different
  # sccache builds never stop each other's daemon mid-build; an unused one exits
  # at its idle timeout. They all share the disk cache.
  enterShell = ''
    organism_cache="''${XDG_CACHE_HOME:-$HOME/.cache}/organismctl"
    export SCCACHE_DIR="$organism_cache/sccache"
    export SCCACHE_SERVER_UDS="$organism_cache/sccache-${sccacheId}.sock"
    mkdir -p "$SCCACHE_DIR"
  '';

  packages = [
    pkgs.capnproto
    pkgs.sccache
    (pkgs.callPackage ./nix/celld.nix { })
    (pkgs.callPackage ./nix/workerd.nix { })
    pkgs.bun
    # Alchemy's Vite/Astro children need Node's module.registerHooks, absent in Bun.
    pkgs.nodejs
    pkgs.lefthook
    # celld deploy pulls and saves container images with the docker CLI. The
    # engine itself is the host's.
    pkgs.docker-client
    # organismd runs its own tailscaled (1.98.9 or newer, for the Serve and
    # Services fixes in TS-2026-005, -007 and -008) when its config has a
    # `tailscale` section. Tests use a fake one instead.
    pkgs.tailscale
  ];

  # SeaweedFS test service with writable embedded IAM for the production
  # prefix-policy backend.

  # Ignore devenv's port allocator, which would move SeaweedFS to the next free
  # port without telling a shell that is already open. The module still asks it for
  # ports, but nothing below uses the answer.
  #
  # That includes readiness. Without a probe, devenv counts SeaweedFS ready once
  # its allocated ports accept connections, and the allocator moves them when
  # the fixed ports are busy while devenv evaluates. The probe checks the filer
  # port SeaweedFS really binds, so test steps start only after it serves, and
  # its deadline turns a SeaweedFS that never comes up into a prompt failure.
  processes.seaweedfs.exec = lib.mkForce "${seaweedStart}";
  processes.seaweedfs.ready = {
    http.get = {
      port = filerPort;
      path = "/";
    };
    period = 1;
    timeout = 60;
  };
  env.ORGANISM_TEST_S3_PORT = lib.mkForce s3Port;
  env.ORGANISM_TEST_S3_ENDPOINT = lib.mkForce "http://${storeAddress s3Port}";
  env.ORGANISM_TEST_S3_REGION = lib.mkForce "us-east-1";
  env.ORGANISM_TEST_S3_ACCESS_KEY_ID = lib.mkForce "organism-test-admin";
  env.ORGANISM_TEST_S3_SECRET_ACCESS_KEY = lib.mkForce "organism-test-admin-secret";
  env.ORGANISM_TEST_S3_OBJECT_ACCESS_KEY_ID = lib.mkForce "organism-test-object-only";
  env.ORGANISM_TEST_S3_OBJECT_SECRET_ACCESS_KEY = lib.mkForce "organism-test-object-only-secret";
  env.ORGANISM_TEST_STORE_MASTER = lib.mkForce "${storeAddress masterPort}";
  env.ORGANISM_TEST_WEED = lib.mkForce "${pkgs.seaweedfs}/bin/weed";

  enterTest = ''
    cargo fmt --check
    cargo clippy --all-targets -- -D warnings
    bun install --cwd packages --frozen-lockfile
    bun run --cwd packages/alchemy format:check
    bun run --cwd packages/alchemy lint
    bun run --cwd packages/alchemy typecheck
    bun run --cwd packages/alchemy test
    bun run --cwd packages/console format:check
    bun run --cwd packages/console lint
    bun run --cwd packages/console typecheck
    bun run --cwd packages/console test
    bun run --cwd packages/console build
    cargo test -- --skip alchemy_stacks_deploy_through_organismd
    if [ "$(uname -s)" = Linux ]; then
      if ! output=$(ORGANISM_TEST_PORT_RANGE="''${ORGANISM_TEST_PORT_RANGE:-30000-32767}" \
        cargo test --bin organismctl \
          workerd::launcher::tests::generated_app_config_runs_worker_durable_objects_and_bundled_services \
          -- --ignored --exact --nocapture 2>&1); then
        printf '%s\n' "$output"
        exit 1
      fi
      printf '%s\n' "$output"
      if ! grep -Eq '1 passed; 0 failed' <<< "$output"; then
        echo "workerd launcher fixture did not execute exactly once" >&2
        exit 1
      fi
    else
      echo "Not run: actual workerd launcher fixture requires Linux."
    fi
    # Show each stack test as it finishes instead of buffering the entire suite.
    cargo test --test alchemy_stacks -- --nocapture
  '';
}
