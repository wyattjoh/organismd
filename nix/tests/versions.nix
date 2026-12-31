# Execute the installed artifacts, not Cargo metadata or the development PATH.
{
  runCommand,
  jq,
  organismctl,
}:
runCommand "organism-package-versions" { nativeBuildInputs = [ jq ]; } ''
  test "$(${organismctl}/bin/organismctl --version)" = ${builtins.toJSON "organismctl ${organismctl.version}"}
  # workerd names its V8 on a second line.
  test "$(${organismctl.workerd}/bin/workerd --version | head -n 1)" = ${builtins.toJSON "workerd 2026-12-29"}
  jq -e --arg version ${builtins.toJSON organismctl.version} \
    --arg workerd ${builtins.toJSON organismctl.workerd.version} \
    '.version == $version and .workerdVersion == $workerd and (.source | startswith("/nix/store/"))' \
    ${organismctl}/nix-support/source-info.json
  mkdir -p "$out"
  ${organismctl}/bin/organismctl --version > "$out/organismctl"
  ${organismctl.workerd}/bin/workerd --version > "$out/workerd"
''
