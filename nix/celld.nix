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
  version = "0.6.3";
  targets = {
    x86_64-linux = {
      triple = "x86_64-unknown-linux-gnu";
      sha256 = "0irhg094qwh56bv1gi93cfjvjayj4kx67b3y39akdw1c8y1s112h";
    };
    aarch64-linux = {
      triple = "aarch64-unknown-linux-gnu";
      sha256 = "1x9vh1yvlcjdk0f3fsz8r2am7qyqwp6c8dsfdb5477h4kzgpqqbd";
    };
    aarch64-darwin = {
      triple = "aarch64-apple-darwin";
      sha256 = "0w93q8ldy5yvlrsqargl6pxsdjnf68wwzvd5z70vhp9ld61v1xid";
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
