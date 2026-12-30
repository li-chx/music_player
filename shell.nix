{ pkgs, qqmusic-lite }:
let
  # The unwrapped dev binary loads its tray library at runtime. The npm
  # binaries for the Tauri CLI and Rollup also need liblzma and libgcc.
  runtimeLibs = pkgs.lib.makeLibraryPath [
    pkgs.libayatana-appindicator
    pkgs.xz
    pkgs.stdenv.cc.cc
  ];
in
pkgs.mkShell {
  inputsFrom = [ qqmusic-lite ];
  packages = [
    pkgs.rustfmt
    pkgs.clippy
  ];

  shellHook = ''
    export LD_LIBRARY_PATH="${runtimeLibs}''${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
    if [[ -n "''${GSETTINGS_SCHEMAS_PATH:-}" ]]; then
      export XDG_DATA_DIRS="$GSETTINGS_SCHEMAS_PATH:''${XDG_DATA_DIRS:-/usr/local/share:/usr/share}"
    fi
  '';
}
