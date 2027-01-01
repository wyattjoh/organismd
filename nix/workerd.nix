# workerd is not in nixpkgs. Repackage Cloudflare's per-platform npm binary;
# the sha512 hashes are the npm registry integrity values of the matching
# @cloudflare/workerd-* package. A platform under `patched` takes our own build
# of the release instead (workerd-build.sh), from organismd's GitHub releases:
# `build` counts the builds of one release, so that an asset is never replaced.
# Keep the pinned release's version and every hash together here;
# `workerdRelease` takes another release (workerd-previous.nix).
{
  lib,
  stdenv,
  fetchurl,
  autoPatchelfHook,
  gnutar,
  workerdRelease ? {
    version = lib.trim (builtins.readFile ../src/workerd-version);
    patched.x86_64-linux = {
      build = 1;
      hash = "sha256-mscMuh5XgF0DBAbVMrY5Q/qHz/CJtVmW5KPwNIjXVY4=";
    };
    sha512 = {
      aarch64-darwin = "qmB2NurL7/3CyN3KfWPTZrxVpb9LFiC58CsPEaM8DRui17j2X+9BOoV6ZcZWA0Z4XyLq6FLMK2ZyxgbGnoXloA==";
    };
  },
}:

let
  inherit (workerdRelease) version;
  packages = {
    x86_64-linux = "workerd-linux-64";
    aarch64-darwin = "workerd-darwin-arm64";
  };
  inherit (stdenv.hostPlatform) system;
  package = packages.${system} or (throw "workerd ${version} has no release binary for ${system}");
  patched = workerdRelease.patched.${system} or null;
in
stdenv.mkDerivation {
  pname = "workerd";
  inherit version;

  src =
    if patched != null then
      fetchurl {
        url = "https://github.com/wyattjoh/organismd/releases/download/workerd-v${version}-organism.${toString patched.build}/${package}";
        inherit (patched) hash;
      }
    else
      fetchurl {
        url = "https://registry.npmjs.org/@cloudflare/${package}/-/${package}-${version}.tgz";
        hash = "sha512-${workerdRelease.sha512.${system}}";
      };

  nativeBuildInputs = [ gnutar ] ++ lib.optionals stdenv.hostPlatform.isLinux [ autoPatchelfHook ];
  buildInputs = lib.optionals stdenv.hostPlatform.isLinux [ stdenv.cc.cc.lib ];

  dontUnpack = true;

  installPhase = ''
    runHook preInstall
    install -d $out/bin
    ${
      if patched != null then
        "cp $src $out/bin/workerd"
      else
        "tar -xzf $src --to-stdout package/bin/workerd > $out/bin/workerd"
    }
    chmod 0755 $out/bin/workerd
    runHook postInstall
  '';

  meta = {
    description = "Cloudflare's JavaScript runtime for Workers";
    homepage = "https://github.com/cloudflare/workerd";
    license = lib.licenses.asl20;
    mainProgram = "workerd";
    platforms = builtins.attrNames packages;
    sourceProvenance = [ lib.sourceTypes.binaryNativeCode ];
  };
}
