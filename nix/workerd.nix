# workerd is not in nixpkgs. Repackage Cloudflare's per-platform npm binary;
# hashes are the npm registry integrity values of the matching
# @cloudflare/workerd-* package. Keep the runtime version and every hash together here.
{
  lib,
  stdenv,
  fetchurl,
  autoPatchelfHook,
  gnutar,
}:

let
  version = lib.trim (builtins.readFile ../src/workerd-version);
  targets = {
    x86_64-linux = {
      package = "workerd-linux-64";
      sha512 = "Y+ON1Pd7EFHZXu82kSHC+8/+tcBuSxGPEW0jGU6YC0xk4iY3iieHcDYe9vQDD/NulBZDNqN4eOKJHj8SVR5plQ==";
    };
    aarch64-darwin = {
      package = "workerd-darwin-arm64";
      sha512 = "oc6uK56CE/VktpEU+cCIKg/o25GwWXPgJjzab7kKUss23Gu3Xqw1y5XKoXnozx40rDmceF4dPXslFGH4dTEtRw==";
    };
  };
  target =
    targets.${stdenv.hostPlatform.system}
      or (throw "workerd ${version} has no release binary for ${stdenv.hostPlatform.system}");
in
stdenv.mkDerivation {
  pname = "workerd";
  inherit version;

  src = fetchurl {
    url = "https://registry.npmjs.org/@cloudflare/${target.package}/-/${target.package}-${version}.tgz";
    hash = "sha512-${target.sha512}";
  };

  nativeBuildInputs = [ gnutar ] ++ lib.optionals stdenv.hostPlatform.isLinux [ autoPatchelfHook ];
  buildInputs = lib.optionals stdenv.hostPlatform.isLinux [ stdenv.cc.cc.lib ];

  dontUnpack = true;

  installPhase = ''
    runHook preInstall
    install -d $out/bin
    tar -xzf $src --to-stdout package/bin/workerd > $out/bin/workerd
    chmod 0755 $out/bin/workerd
    runHook postInstall
  '';

  meta = {
    description = "Cloudflare's JavaScript runtime for Workers";
    homepage = "https://github.com/cloudflare/workerd";
    license = lib.licenses.asl20;
    mainProgram = "workerd";
    platforms = builtins.attrNames targets;
    sourceProvenance = [ lib.sourceTypes.binaryNativeCode ];
  };
}
