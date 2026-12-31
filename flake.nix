{
  description = "Organism: organismctl and its matched stock workerd runtime";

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
      nixosModules = {
        organism = ./nix/module.nix;
        default = self.nixosModules.organism;
      };
      # Separate strict KVM lane: rootless container CI cannot execute this.
      nixosTests.${system} = {
        organism = import ./nix/tests/service-vm.nix { inherit pkgs; };
        # Not a test itself: the machine nix/tests/sandbox-vm.sh runs tests in.
        sandbox-vm = import ./nix/tests/sandbox-vm.nix { inherit pkgs; };
      };
      packages.${system} = {
        inherit organismctl;
        inherit (organismctl) workerd;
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
        module-eval =
          assert import ./nix/tests/module-eval.nix { inherit pkgs; };
          pkgs.runCommand "organism-module-eval" { } "touch $out";
        package = organismctl;
        workerd = organismctl.workerd;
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
