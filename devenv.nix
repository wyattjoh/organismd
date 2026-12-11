{ pkgs, lib, config, inputs, ... }:

let
  # MinIO and its client, from the pinned nixpkgs-minio input (devenv.yaml),
  # which flags them insecure since upstream stopped maintaining them.
  minioPkgs = import inputs.nixpkgs-minio {
    system = pkgs.stdenv.system;
    config.permittedInsecurePackages = [
      "minio-2025-10-15T17-29-55Z"
      "minio-client-2025-08-13T08-35-41Z"
    ];
  };
  # Each checkout gets its own MinIO ports so several worktrees can run
  # `devenv test` or `devenv up` at once. The API port is derived from the
  # checkout path (an even port in 20000-32764) and the console takes the next
  # one; ORGANISM_MINIO_PORT overrides the API port.
  #
  # Both stay below Linux's ephemeral range (32768-60999). A port inside it can
  # be handed to a client connecting to it while MinIO is down, so the client
  # connects to itself, and the stuck socket then keeps MinIO from binding.
  #
  # The ports are strict: devenv's allocator never moves them, so the service,
  # MINIO_PORT, the `mc` alias and a shell entered before startup always agree.
  # If either port is taken, MinIO refuses to start and says so.
  minioOverride = builtins.getEnv "ORGANISM_MINIO_PORT";
  rootHash = builtins.hashString "sha256" config.devenv.root;
  minioPort =
    if minioOverride != "" then
      lib.toInt minioOverride
    else
      20000 + 2 * lib.mod (lib.fromHexString (builtins.substring 0 8 rootHash)) 6383;
  minioConsolePort = minioPort + 1;
  minioAddress = port: "127.0.0.1:${toString port}";

  sccacheId = builtins.substring 0 12 (builtins.hashString "sha256" "${pkgs.sccache}");

  minioStart = pkgs.writeShellScript "minio-start" ''
    for port in ${toString minioPort} ${toString minioConsolePort}; do
      if (exec 3<>"/dev/tcp/127.0.0.1/$port") 2>/dev/null; then
        echo "MinIO cannot start: port $port on 127.0.0.1 is already in use." >&2
        echo "Set ORGANISM_MINIO_PORT to a free API port (the console uses the next one) and retry." >&2
        exit 1
      fi
    done
    mkdir -p "$MINIO_DATA_DIR" "$MINIO_CONFIG_DIR"
    exec ${lib.escapeShellArgs [
      "${config.services.minio.package}/bin/minio"
      "server"
      "--json"
      "--address"
      (minioAddress minioPort)
      "--console-address"
      (minioAddress minioConsolePort)
      "--config-dir=${config.env.MINIO_CONFIG_DIR}"
      config.env.MINIO_DATA_DIR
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

  # Local bucket for the integration harness. MinIO is not a celld-qualified
  # backend.
  services.minio = {
    enable = true;
    package = minioPkgs.minio;
    clientPackage = minioPkgs.minio-client;
    listenAddress = minioAddress minioPort;
    consoleAddress = minioAddress minioConsolePort;
    clientConfig = lib.mkForce {
      version = "10";
      aliases.local = {
        url = "http://${minioAddress minioPort}";
        inherit (config.services.minio) accessKey secretKey;
        api = "S3v4";
        path = "auto";
      };
    };
  };

  # Ignore devenv's port allocator, which would move MinIO to the next free port
  # without telling a shell that is already open. The module still asks it for
  # ports, but nothing below uses the answer.
  #
  # That includes readiness. Without a probe, devenv counts MinIO ready once
  # its allocated ports accept connections, and the allocator moves them when
  # the fixed ports are busy while devenv evaluates (say, MinIO is still up for
  # another command in this checkout). MinIO then never looked ready, and since
  # devenv waits for a process to become ready before stopping it, `devenv test`
  # hung after its steps until something killed it. The probe checks the port
  # MinIO really binds, so the steps also start only once MinIO serves, and its
  # deadline turns a MinIO that never comes up into a prompt failure.
  processes.minio.exec = lib.mkForce "${minioStart}";
  processes.minio.ready = {
    http.get = {
      port = minioPort;
      path = "/minio/health/live";
    };
    period = 1;
    timeout = 30;
  };
  env.MINIO_PORT = lib.mkForce minioPort;
  env.MINIO_CONSOLE_PORT = lib.mkForce minioConsolePort;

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
    # Show each stack test as it finishes instead of buffering the entire suite.
    cargo test --test alchemy_stacks -- --nocapture
  '';
}
