{ pkgs, ... }:

{
  languages.rust.enable = true;

  enterTest = ''
    cargo fmt --check
    cargo clippy --all-targets -- -D warnings
    cargo test
  '';
}
