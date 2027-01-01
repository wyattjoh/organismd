# What workerd's own build expects to find at /usr/bin, for workerd-build.sh.
# Bazelisk fetches the Bazel release workerd pins, which fetches every compiler.
{ buildFHSEnv }:
buildFHSEnv {
  name = "workerd-build-env";
  targetPkgs =
    pkgs: with pkgs; [
      bazelisk
      cacert
      coreutils
      file
      git
      gnumake
      gnutar
      gzip
      libxml2
      ncurses
      nodejs
      openssl
      patch
      perl
      python3
      stdenv.cc.cc.lib
      unzip
      which
      xz
      zip
      zlib
    ];
  runScript = "bash";
}
