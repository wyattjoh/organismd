# celld is not in nixpkgs, so package the upstream release binary. Bump the
# version and every hash together; the reference submodule and the pin in
# tests/harness must move with it.
{
  lib,
  stdenv,
  fetchurl,
  autoPatchelfHook,
}:

let
  version = "0.6.0";
  targets = {
    x86_64-linux = {
      triple = "x86_64-unknown-linux-gnu";
      sha256 = "1am8pqlmi65zhqh7g974lclrpg6f2d611nnlb5abfji35h3ih7lg";
    };
    aarch64-linux = {
      triple = "aarch64-unknown-linux-gnu";
      sha256 = "15pz9v8hwb6l8d4954bp1dmf89iwxswpiabzdqmq7imw7bglaj9x";
    };
    aarch64-darwin = {
      triple = "aarch64-apple-darwin";
      sha256 = "1k95qkx2pngxfnzl7mp3dgvxp81m14s41bk1vz6yw5gqqh30qvxz";
    };
  };
  target =
    targets.${stdenv.hostPlatform.system}
      or (throw "celld ${version} has no release binary for ${stdenv.hostPlatform.system}");
in
stdenv.mkDerivation {
  pname = "celld";
  inherit version;

  src = fetchurl {
    url = "https://github.com/denoland/celld/releases/download/v${version}/celld-${target.triple}.gz";
    inherit (target) sha256;
  };

  nativeBuildInputs = lib.optionals stdenv.hostPlatform.isLinux [ autoPatchelfHook ];
  buildInputs = lib.optionals stdenv.hostPlatform.isLinux [ stdenv.cc.cc.lib ];

  dontUnpack = true;

  installPhase = ''
    runHook preInstall
    install -d $out/bin
    gzip -dc $src > $out/bin/celld
    chmod 0755 $out/bin/celld
    runHook postInstall
  '';

  meta = {
    description = "Self-hosted, distributed Durable Objects";
    homepage = "https://github.com/denoland/celld";
    license = lib.licenses.asl20;
    mainProgram = "celld";
    platforms = builtins.attrNames targets;
    sourceProvenance = [ lib.sourceTypes.binaryNativeCode ];
  };
}
