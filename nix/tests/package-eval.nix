# Public ordinary-import contract; evaluable without a checkout or flake arguments.
{ pkgs }:
let
  package = pkgs.callPackage ../package.nix { };
in
assert package.pname == "organismctl";
assert package.version == (builtins.fromTOML (builtins.readFile ../../Cargo.toml)).package.version;
assert package.meta.platforms == [ "x86_64-linux" ];
# Current consumers force system AWS-LC through the Cargo setup hook. Verify
# actual derivation dependencies, not package source spelling or a build bypass.
assert builtins.elem (toString (pkgs.lib.getDev pkgs.aws-lc)) (map toString package.buildInputs);
assert builtins.elem (toString pkgs.pkg-config) (map toString package.nativeBuildInputs);
assert package.sourceInfo.revision == null;
assert
  (package.override { sourceRevision = "0123456789abcdef"; }).sourceInfo.revision
  == "0123456789abcdef";
assert package.workerd.version == "1.20261229.1";
assert
  package.workerd.src.url
  == "https://github.com/wyattjoh/organismd/releases/download/workerd-v1.20261229.1-organism.1/workerd-linux-64";
assert
  (pkgs.callPackage ../workerd.nix { workerdRelease = import ../workerd-previous.nix; }).src.url
  == "https://registry.npmjs.org/@cloudflare/workerd-linux-64/-/workerd-linux-64-1.20261201.1.tgz";
assert package.workerd.meta.sourceProvenance == [ pkgs.lib.sourceTypes.binaryNativeCode ];
assert
  package.workerd.meta.platforms == [
    "aarch64-darwin"
    "x86_64-linux"
  ];
assert !(builtins.pathExists "${package.src}/.git");
assert !(builtins.pathExists "${package.src}/.claude");
assert !(builtins.pathExists "${package.src}/packages");
package.drvPath
