# Relocatable: consumers may callPackage this file from an unpacked source release.
{
  lib,
  rustPlatform,
  callPackage,
  aws-lc,
  cacert,
  cmake,
  perl,
  pkg-config,
  capnproto,
  sourceRevision ? null,
}:
let
  manifest = builtins.fromTOML (builtins.readFile ../Cargo.toml);
  celld = callPackage ./celld.nix { };
  workerd = callPackage ./workerd.nix { };
  src = lib.cleanSourceWith {
    src = ../.;
    # Include the unit-test fixture closure, but no developer inputs, reference
    # submodules, JavaScript, checkout metadata, or integration-test targets.
    filter =
      path: _type:
      let
        relative = lib.removePrefix (toString ../. + "/") (toString path);
      in
      relative == "Cargo.toml"
      || relative == "Cargo.lock"
      || relative == "build.rs"
      || relative == "src"
      || lib.hasPrefix "src/" relative
      || relative == "tests"
      || relative == "tests/fixtures"
      || relative == "tests/fixtures/container-rules.json";
  };
  sourceInfo = {
    revision = sourceRevision;
    source = toString src;
    inherit (manifest.package) version;
    celldVersion = celld.version;
    workerdVersion = workerd.version;
  };
in
rustPlatform.buildRustPackage {
  pname = "organismctl";
  inherit (manifest.package) version;
  inherit src;
  cargoLock.lockFile = ../Cargo.lock;

  # Current nixpkgs Cargo hooks require system AWS-LC; pkg-config discovers it.
  # Keep CMake/Perl for consumers whose hooks allow the vendored crypto build.
  nativeBuildInputs = [
    cmake
    perl
    pkg-config
    capnproto
  ];
  buildInputs = [ aws-lc ];

  # Unit tests use temporary files/processes; full integration tests need
  # storage, kernel facilities and Bun and remain in the existing CI lane.
  cargoTestFlags = [
    "--bin"
    "organismctl"
  ];

  # HTTP clients initialize their system roots even for loopback HTTP fakes.
  # The build sandbox has no host trust store; keep this input check-local.
  preCheck = ''
    export SSL_CERT_FILE=${cacert}/etc/ssl/certs/ca-bundle.crt
    test -s "$SSL_CERT_FILE"
  '';

  postInstall = ''
    mkdir -p "$out/nix-support"
    printf '%s\n' ${lib.escapeShellArg (builtins.toJSON sourceInfo)} > "$out/nix-support/source-info.json"
  '';

  passthru = {
    inherit celld workerd sourceRevision sourceInfo;
  };
  meta = {
    description = "Run several celld applications side by side on one host";
    license = lib.licenses.mit;
    mainProgram = "organismctl";
    platforms = [ "x86_64-linux" ];
  };
}
