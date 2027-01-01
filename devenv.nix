{ pkgs, lib, config, inputs, ... }:

let
  rootHash = builtins.hashString "sha256" config.devenv.root;
  # SeaweedFS's eight ports, a block of 10000-17999 picked by the checkout path:
  # below organismd's default `portRange` (20000-29999), the test harness's ports
  # (30000-32767) and the kernel's ephemeral range (from 32768), any of which could
  # otherwise share a port with it, and below the gRPC ports a SeaweedFS on its
  # default ports takes (18080-19333).
  storeBasePort = 10000 + 8 * lib.mod (lib.fromHexString (builtins.substring 0 8 rootHash)) 1000;
  s3Override = builtins.getEnv "ORGANISM_TEST_S3_PORT";
  testPortRange = builtins.getEnv "ORGANISM_TEST_PORT_RANGE";
  s3Port = if s3Override != "" then lib.toInt s3Override else storeBasePort + 3;
  masterPort = s3Port - 3;
  volumePort = s3Port - 2;
  filerPort = s3Port - 1;
  # Named explicitly, since SeaweedFS otherwise adds 10000 to each HTTP port.
  grpcPort = port: port + 4;
  httpPorts = [ masterPort volumePort filerPort s3Port ];
  storePorts = lib.concatMapStringsSep " " toString (httpPorts ++ map grpcPort httpPorts);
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
  # Tests run organismd on the pinned workerd and on the last one that reads layout 1.
  workerd = pkgs.callPackage ./nix/workerd.nix { };
  previousRelease = import ./nix/workerd-previous.nix;
  previousWorkerd = pkgs.callPackage ./nix/workerd.nix { workerdRelease = previousRelease; };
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
      for port in ${storePorts}; do
        if ((port >= test_port_first && port <= test_port_last)); then
          echo "SeaweedFS port $port overlaps ORGANISM_TEST_PORT_RANGE=$test_port_range." >&2
          echo "Set ORGANISM_TEST_S3_PORT so its eight ports (three before it to four after) are outside that range and retry." >&2
          exit 1
        fi
      done
    fi
    for port in ${storePorts}; do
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
      "-master.port.grpc=${toString (grpcPort masterPort)}"
      "-master.telemetry=false"
      "-master.volumeSizeLimitMB=128"
      "-volume.port=${toString volumePort}"
      "-volume.port.grpc=${toString (grpcPort volumePort)}"
      "-volume.max=4096"
      "-filer"
      "-filer.port=${toString filerPort}"
      "-filer.port.grpc=${toString (grpcPort filerPort)}"
      "-filer.localSocket=${storeDir}/filer.sock"
      "-s3"
      "-s3.port=${toString s3Port}"
      "-s3.port.grpc=${toString (grpcPort s3Port)}"
      # Unused, and on fixed ports every checkout would share.
      "-s3.port.iceberg=0"
      "-s3.port.lance=0"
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
    workerd
    pkgs.bun
    # The outbound filter's tests make a CA and certificates of their own.
    pkgs.openssl
    # Alchemy's Vite/Astro children need Node's module.registerHooks, absent in Bun.
    pkgs.nodejs
    pkgs.lefthook
    # `tests/app_cli.rs` serves https with `openssl s_server`.
    pkgs.openssl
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
  env.ORGANISM_TEST_PREVIOUS_WORKERD = "${previousWorkerd}/bin";
  env.ORGANISM_TEST_PREVIOUS_WORKERD_VERSION = previousRelease.version;

  env.ORGANISM_TEST_S3_PORT = lib.mkForce s3Port;
  env.ORGANISM_TEST_S3_ENDPOINT = lib.mkForce "http://${storeAddress s3Port}";
  env.ORGANISM_TEST_S3_REGION = lib.mkForce "us-east-1";
  env.ORGANISM_TEST_S3_ACCESS_KEY_ID = lib.mkForce "organism-test-admin";
  env.ORGANISM_TEST_S3_SECRET_ACCESS_KEY = lib.mkForce "organism-test-admin-secret";
  env.ORGANISM_TEST_S3_OBJECT_ACCESS_KEY_ID = lib.mkForce "organism-test-object-only";
  env.ORGANISM_TEST_S3_OBJECT_SECRET_ACCESS_KEY = lib.mkForce "organism-test-object-only-secret";
  env.ORGANISM_TEST_STORE_MASTER = lib.mkForce "${storeAddress masterPort}.${toString (grpcPort masterPort)}";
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
    bash -c 'source .forgejo/scripts/test-shard.sh; run_workerd_fixture'
    bash -c 'source .forgejo/scripts/test-shard.sh; run_migrate_tool'
    cargo test -- --skip alchemy_stacks_deploy_through_organismd
    # Show each stack test as it finishes instead of buffering the entire suite.
    cargo test --test alchemy_stacks -- --nocapture
  '';
}
