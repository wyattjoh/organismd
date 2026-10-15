# Execute the installed artifacts, not Cargo metadata or the development PATH.
{
  runCommand,
  jq,
  organismctl,
}:
runCommand "organism-package-versions" { nativeBuildInputs = [ jq ]; } ''
  test "$(${organismctl}/bin/organismctl --version)" = ${builtins.toJSON "organismctl ${organismctl.version}"}
  test "$(${organismctl.celld}/bin/celld version)" = ${builtins.toJSON "celld ${organismctl.celld.version}"}
  jq -e --arg version ${builtins.toJSON organismctl.version} \
    --arg celld ${builtins.toJSON organismctl.celld.version} \
    '.version == $version and .celldVersion == $celld and (.source | startswith("/nix/store/"))' \
    ${organismctl}/nix-support/source-info.json
  mkdir -p "$out"
  ${organismctl}/bin/organismctl --version > "$out/organismctl"
  ${organismctl.celld}/bin/celld version > "$out/celld"
''
