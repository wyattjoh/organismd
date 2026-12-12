{ flake }:
let
  system = "x86_64-linux";
  package = flake.packages.${system}.organismctl;
in
assert builtins.attrNames flake.packages == [ system ];
assert flake.packages.${system}.default.drvPath == package.drvPath;
assert flake.packages.${system}.celld.drvPath == package.celld.drvPath;
assert flake.packages.${system}.workerd.drvPath == package.workerd.drvPath;
assert flake.apps.${system}.default == flake.apps.${system}.organismctl;
assert flake.apps.${system}.organismctl.program == "${package}/bin/organismctl";
assert flake.formatter.${system}.type == "derivation";
assert flake.checks.${system}.package.drvPath == package.drvPath;
assert flake.checks.${system}.versions.type == "derivation";
assert flake.checks.${system}.workerd.drvPath == package.workerd.drvPath;
assert flake.nixosModules.default == flake.nixosModules.organism;
assert flake.checks.${system}.module-eval.type == "derivation";
assert flake.nixosTests.${system}.organism.type == "derivation";
assert flake.nixosTests.${system}.organism-oom.type == "derivation";
true
