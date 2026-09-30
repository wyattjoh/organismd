{ pkgs, lib, config, ... }:

let
  # Each checkout gets its own MinIO ports so several worktrees can run
  # `devenv test` or `devenv up` at once. The API port is derived from the
  # checkout path (an even port in 20000-39998) and the console takes the next
  # one; ORGANISM_MINIO_PORT overrides the API port. devenv still moves either
  # port up if it is already taken, and MINIO_PORT always reports the result.
  minioOverride = builtins.getEnv "ORGANISM_MINIO_PORT";
  rootHash = builtins.hashString "sha256" config.devenv.root;
  minioPort =
    if minioOverride != "" then
      lib.toInt minioOverride
    else
      20000 + 2 * lib.mod (lib.fromHexString (builtins.substring 0 8 rootHash)) 10000;
in
{
  languages.rust.enable = true;

  packages = [
    (pkgs.callPackage ./nix/celld.nix { })
    pkgs.bun
  ];

  # Local bucket for the integration harness. The service, MINIO_PORT and the
  # `local` alias of the `mc` wrapper all follow listenAddress. MinIO is not a
  # celld-qualified backend.
  services.minio = {
    enable = true;
    listenAddress = "127.0.0.1:${toString minioPort}";
    consoleAddress = "127.0.0.1:${toString (minioPort + 1)}";
  };

  enterTest = ''
    cargo fmt --check
    cargo clippy --all-targets -- -D warnings
    cargo test
  '';
}
