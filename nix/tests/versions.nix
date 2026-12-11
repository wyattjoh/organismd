# Execute the installed artifacts, not Cargo metadata or the development PATH.
{
  runCommand,
  jq,
  organismctl,
}:
runCommand "organism-package-versions" { nativeBuildInputs = [ jq ]; } ''
  test "$(${organismctl}/bin/organismctl --version)" = ${builtins.toJSON "organismctl ${organismctl.version}"}
  test "$(${organismctl.celld}/bin/celld version)" = ${builtins.toJSON "celld ${organismctl.celld.version}"}
  test "$(${organismctl.workerd}/bin/workerd --version)" = ${builtins.toJSON "workerd 2026-11-17"}
  jq -e --arg version ${builtins.toJSON organismctl.version} \
    --arg celld ${builtins.toJSON organismctl.celld.version} \
    --arg workerd ${builtins.toJSON organismctl.workerd.version} \
    '.version == $version and .celldVersion == $celld and .workerdVersion == $workerd and (.source | startswith("/nix/store/"))' \
    ${organismctl}/nix-support/source-info.json
  mkdir -p "$out"
  ${organismctl}/bin/organismctl --version > "$out/organismctl"
  ${organismctl.celld}/bin/celld version > "$out/celld"
  ${organismctl.workerd}/bin/workerd --version > "$out/workerd"
''
