{ pkgs, lib, config, ... }:

let
  # Each checkout gets its own MinIO ports so several worktrees can run
  # `devenv test` or `devenv up` at once. The API port is derived from the
  # checkout path (an even port in 20000-39998) and the console takes the next
  # one; ORGANISM_MINIO_PORT overrides the API port.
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
      20000 + 2 * lib.mod (lib.fromHexString (builtins.substring 0 8 rootHash)) 10000;
  minioConsolePort = minioPort + 1;
  minioAddress = port: "127.0.0.1:${toString port}";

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
  languages.rust.enable = true;

  packages = [
    (pkgs.callPackage ./nix/celld.nix { })
    pkgs.bun
    pkgs.biome
  ];

  # Local bucket for the integration harness. MinIO is not a celld-qualified
  # backend.
  services.minio = {
    enable = true;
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
  processes.minio.exec = lib.mkForce "${minioStart}";
  env.MINIO_PORT = lib.mkForce minioPort;
  env.MINIO_CONSOLE_PORT = lib.mkForce minioConsolePort;

  enterTest = ''
    cargo fmt --check
    cargo clippy --all-targets -- -D warnings
    bun install --cwd packages/alchemy --frozen-lockfile
    bun run --cwd packages/alchemy lint
    bun run --cwd packages/alchemy typecheck
    bun run --cwd packages/alchemy test
    # Includes the Alchemy stack tests (tests/alchemy_stacks.rs).
    cargo test
  '';
}
