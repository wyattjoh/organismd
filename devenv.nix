{ pkgs, ... }:

{
  languages.rust.enable = true;

  packages = [
    (pkgs.callPackage ./nix/celld.nix { })
    pkgs.bun
  ];

  # Local bucket for the integration harness. Ports are allocated by devenv, so
  # read MINIO_PORT rather than assuming 9000. MinIO is not a celld-qualified
  # backend.
  services.minio.enable = true;

  enterTest = ''
    cargo fmt --check
    cargo clippy --all-targets -- -D warnings
    cargo test
  '';
}
