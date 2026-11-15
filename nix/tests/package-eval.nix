# Public ordinary-import contract; evaluable without a checkout or flake arguments.
{ pkgs }:
let
  package = pkgs.callPackage ../package.nix { };
in
assert package.pname == "organismctl";
assert package.version == (builtins.fromTOML (builtins.readFile ../../Cargo.toml)).package.version;
assert package.meta.platforms == [ "x86_64-linux" ];
assert package.sourceInfo.revision == null;
assert
  (package.override { sourceRevision = "0123456789abcdef"; }).sourceInfo.revision
  == "0123456789abcdef";
assert package.celld.version == "0.6.3";
assert package.celld.meta.sourceProvenance == [ pkgs.lib.sourceTypes.binaryNativeCode ];
assert builtins.pathExists "${package.src}/tests/fixtures/container-rules.json";
assert !(builtins.pathExists "${package.src}/.git");
assert !(builtins.pathExists "${package.src}/.claude");
assert !(builtins.pathExists "${package.src}/packages");
package.drvPath
