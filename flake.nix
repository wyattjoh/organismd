{
  description = "Organism: organismctl and its matched stock celld runtime";

  # Distribution is independent of devenv and its private development inputs.
  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";

  outputs =
    { self, nixpkgs }:
    let
      system = "x86_64-linux";
      pkgs = import nixpkgs { inherit system; };
      organismctl = pkgs.callPackage ./nix/package.nix {
        sourceRevision = self.rev or self.dirtyRev or null;
      };
    in
    {
      packages.${system} = {
        inherit organismctl;
        inherit (organismctl) celld;
        default = organismctl;
      };
      apps.${system} = {
        organismctl = {
          type = "app";
          program = "${organismctl}/bin/organismctl";
          meta.description = organismctl.meta.description;
        };
        default = self.apps.${system}.organismctl;
      };
      formatter.${system} = pkgs.nixfmt;
      checks.${system} = {
        package = organismctl;
        package-import =
          assert import ./nix/tests/package-eval.nix { inherit pkgs; } != "";
          pkgs.callPackage ./nix/package.nix { };
        flake-exports =
          assert import ./nix/tests/flake-eval.nix { flake = self; };
          pkgs.runCommand "organism-flake-exports" { } "touch $out";
        versions = pkgs.callPackage ./nix/tests/versions.nix { inherit organismctl; };
      };
    };
}
