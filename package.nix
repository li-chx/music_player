{
  lib,
  rustPlatform,
  nodejs,
  importNpmLock,
  pkg-config,
  wrapGAppsHook3,
  copyDesktopItems,
  makeDesktopItem,
  alsa-lib,
  dbus,
  glib-networking,
  gtk3,
  libayatana-appindicator,
  sqlite,
  webkitgtk_4_1,
}:

rustPlatform.buildRustPackage (finalAttrs: {
  pname = "qqmusic-lite";
  version = (lib.importTOML ./src-tauri/Cargo.toml).package.version;

  src = lib.fileset.toSource {
    root = ./.;
    fileset = lib.fileset.unions [
      ./index.html
      ./package.json
      ./package-lock.json
      ./tsconfig.json
      ./tsconfig.node.json
      ./vite.config.ts
      ./src
      ./src-tauri/Cargo.toml
      ./src-tauri/Cargo.lock
      ./src-tauri/build.rs
      ./src-tauri/capabilities
      ./src-tauri/icons
      ./src-tauri/src
      ./src-tauri/tauri.conf.json
    ];
  };

  cargoRoot = "src-tauri";
  buildAndTestSubdir = finalAttrs.cargoRoot;
  cargoLock.lockFile = ./src-tauri/Cargo.lock;
  npmDeps = importNpmLock { npmRoot = ./.; };

  nativeBuildInputs = [
    nodejs
    importNpmLock.npmConfigHook
    pkg-config
    wrapGAppsHook3
    copyDesktopItems
  ];

  buildInputs = [
    alsa-lib
    dbus
    glib-networking
    gtk3
    libayatana-appindicator
    sqlite
    webkitgtk_4_1
  ];

  # Match Tauri's production build without creating a distribution-specific bundle.
  preBuild = "npm run build";
  buildFeatures = [ "tauri/custom-protocol" ];
  cargoBuildFlags = [
    "--locked"
    "--bin"
    finalAttrs.pname
  ];
  cargoTestFlags = [
    "--locked"
    "--lib"
  ];

  desktopItems = [
    (makeDesktopItem {
      name = finalAttrs.pname;
      desktopName = "QQMusic Lite";
      genericName = "Music Player";
      exec = finalAttrs.pname;
      icon = finalAttrs.pname;
      startupWMClass = finalAttrs.pname;
      categories = [
        "AudioVideo"
        "Audio"
        "Music"
        "Player"
      ];
      keywords = [
        "QQ"
        "Music"
        "QQ音乐"
      ];
    })
  ];

  postInstall = ''
    icons="$out/share/icons/hicolor"
    install -Dm644 src-tauri/icons/32x32.png "$icons/32x32/apps/qqmusic-lite.png"
    install -Dm644 src-tauri/icons/128x128.png "$icons/128x128/apps/qqmusic-lite.png"
    install -Dm644 src-tauri/icons/128x128@2x.png "$icons/256x256/apps/qqmusic-lite.png"
  '';

  # The tray loads AppIndicator with dlopen, so it is absent from the ELF dependencies.
  preFixup = ''
    gappsWrapperArgs+=(--prefix LD_LIBRARY_PATH : "${lib.makeLibraryPath [ libayatana-appindicator ]}")
  '';
  postFixup = ''
    ln -s qqmusic-lite "$out/bin/qqmusic"
  '';

  meta = {
    description = "Personal QQ Music desktop player with Linux media controls and synchronized lyrics";
    mainProgram = finalAttrs.pname;
    platforms = [ "x86_64-linux" ];
  };
})
