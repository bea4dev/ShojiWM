{
  lib,
  stdenvNoCC,
  callPackage,
  rustPlatform,
  makeBinaryWrapper,
  clang,
  llvmPackages,
  libclang ? llvmPackages.libclang,
  pkg-config,
  wayland,
  wayland-protocols,
  libxkbcommon,
  systemd,
  libinput,
  mesa,
  libglvnd,
  libgbm ? mesa,
  addDriverRunpath,
  pixman,
  seatd,
  pipewire,
  libdrm,
  lcms2,
  libdisplay-info,
  dbus,
  xorg ? { },
  libxcb ? xorg.libxcb,
  xcb-util-cursor ? xorg.xcbutilcursor,
  xwayland ? null,
  # xwayland-satellite is built into ShojiWM. Pass a package here only to run
  # a separate xwayland-satellite process instead (debugging, other branches).
  xwaylandSatellite ? null,
  rustyV8Archive ? callPackage ./rusty-v8.nix { },
}:

let
  version = "1.0.0-rc.1";

  src = lib.cleanSourceWith {
    src = ../.;
    filter =
      path: type:
      let
        name = baseNameOf path;
        rel = lib.removePrefix (toString ../. + "/") (toString path);
      in
      !(
        name == ".git"
        || name == "target"
        || name == "node_modules"
        || name == "build"
        || lib.hasPrefix "misc/" rel
        || lib.hasPrefix "docs/build/" rel
      );
  };

  runtime = stdenvNoCC.mkDerivation {
    pname = "shojiwm-typescript-runtime";
    inherit version src;

    dontConfigure = true;
    dontBuild = true;

    installPhase = ''
      runHook preInstall

      mkdir -p "$out/lib/shojiwm/packages" "$out/lib/shojiwm/tools"
      cp -R packages/shoji_wm "$out/lib/shojiwm/packages/"
      cp tools/decoration-runtime.ts "$out/lib/shojiwm/tools/"

      runHook postInstall
    '';
  };

  runtimeBinPath =
    [
      dbus
    ]
    ++ lib.optional (xwayland != null) xwayland
    ++ lib.optional (xwaylandSatellite != null) xwaylandSatellite;

  runtimeLibraryPath = lib.makeLibraryPath [
    wayland
    libxkbcommon
    systemd
    libinput
    mesa
    libglvnd
    libgbm
    pixman
    seatd
    pipewire
    libdrm
  ];

  # The system driver comes first: it matches the running kernel and covers proprietary
  # drivers. The bundled mesa is the fallback for when the system driver cannot be loaded
  # into this binary, e.g. a system built from a newer nixpkgs whose mesa needs a newer
  # glibc than ShojiWM was built against. The GBM and DRI loaders try each path in turn;
  # libglvnd skips EGL vendors whose library does not load.
  driverSearchPath =
    subdir:
    lib.concatStringsSep ":" [
      "${addDriverRunpath.driverLink}/${subdir}"
      "${mesa}/${subdir}"
    ];
  gbmBackendsPath = driverSearchPath "lib/gbm";
  driDriversPath = driverSearchPath "lib/dri";
  eglVendorLibraryDirs = driverSearchPath "share/glvnd/egl_vendor.d";
in
rustPlatform.buildRustPackage {
  pname = "shojiwm";
  inherit version src;

  cargoLock = {
    lockFile = ../Cargo.lock;

    outputHashes = {
      "smithay-0.7.0" = "sha256-nPo/subMCvUNxsnVvcLQ58wKQI0MMUg4rkRqHpAeF9U=";
      "smithay-drm-extras-0.1.0" = "sha256-nPo/subMCvUNxsnVvcLQ58wKQI0MMUg4rkRqHpAeF9U=";
      "rustyscript-0.12.3" = "sha256-04yZws8aY6NpyQc0F6fg7CAwYYXer7r+eFABwafP+kU=";
      # The embedded xwayland-satellite and its workspace crates (one checkout).
      "xwayland-satellite-0.8.2" = "sha256-844gZMJs14lbedTdXlaZR2E0uk5AoJHPA6Pzp3GSg6U=";
      "macros-0.1.0" = "sha256-844gZMJs14lbedTdXlaZR2E0uk5AoJHPA6Pzp3GSg6U=";
      "wl_drm-0.1.0" = "sha256-844gZMJs14lbedTdXlaZR2E0uk5AoJHPA6Pzp3GSg6U=";
    };
  };

  nativeBuildInputs = [
    clang
    # Compiled wrappers: the NixOS module starts bin/shoji_wm with a capability, and
    # security.wrappers refuses scripts, which environment variables can hijack.
    makeBinaryWrapper
    pkg-config
  ];

  LIBCLANG_PATH = "${libclang.lib or libclang}/lib";
  RUSTY_V8_ARCHIVE = rustyV8Archive;

  buildInputs = [
    wayland
    wayland-protocols
    libxcb
    xcb-util-cursor
    libxkbcommon
    systemd
    libinput
    mesa
    libglvnd
    libgbm
    pixman
    seatd
    pipewire
    libdrm
    lcms2
    libdisplay-info
  ];

  cargoBuildFlags = [
    "-p"
    "shoji_wm"
    "-p"
    "xdg-desktop-portal-shojiwm"
  ];

  doCheck = false;

  installPhase = ''
    runHook preInstall

    shoji_bin="$(find target -path '*/release/shoji_wm' -type f -perm -0100 | head -n1)"
    portal_bin="$(find target -path '*/release/xdg-desktop-portal-shojiwm' -type f -perm -0100 | head -n1)"
    if [ -z "$shoji_bin" ] || [ -z "$portal_bin" ]; then
      echo "failed to locate built ShojiWM binaries" >&2
      exit 1
    fi

    install -Dm755 "$shoji_bin" "$out/bin/.shoji_wm-unwrapped"
    install -Dm755 "$portal_bin" "$out/bin/xdg-desktop-portal-shojiwm"

    mkdir -p "$out/lib"
    ln -s "${runtime}/lib/shojiwm" "$out/lib/shojiwm"

    shoji_wrapper_args=(
      --set-default SHOJI_RUNTIME_DIR "$out/lib/shojiwm"
      --prefix PATH : "${lib.makeBinPath runtimeBinPath}"
      --prefix LD_LIBRARY_PATH : "${runtimeLibraryPath}"
      --suffix GBM_BACKENDS_PATH : "${gbmBackendsPath}"
      --suffix LIBGL_DRIVERS_PATH : "${driDriversPath}"
      --suffix __EGL_VENDOR_LIBRARY_DIRS : "${eglVendorLibraryDirs}"
      --set-default SHOJI_DECORATION_RUNTIME "$out/lib/shojiwm/tools/decoration-runtime.ts"
    )
    ${lib.optionalString (xwaylandSatellite != null) ''
      shoji_wrapper_args+=(
        --set-default SHOJI_XWAYLAND_SATELLITE_PATH "${xwaylandSatellite}/bin/xwayland-satellite"
      )
    ''}
    makeWrapper "$out/bin/.shoji_wm-unwrapped" "$out/bin/shoji_wm" "''${shoji_wrapper_args[@]}"

    wrapProgram "$out/bin/xdg-desktop-portal-shojiwm" \
      --prefix LD_LIBRARY_PATH : "${runtimeLibraryPath}" \
      --suffix GBM_BACKENDS_PATH : "${gbmBackendsPath}" \
      --suffix LIBGL_DRIVERS_PATH : "${driDriversPath}" \
      --suffix __EGL_VENDOR_LIBRARY_DIRS : "${eglVendorLibraryDirs}"

    install -Dm755 dist/shojiwm-session -t "$out/bin"
    install -Dm644 dist/shojiwm.desktop -t "$out/share/wayland-sessions"
    install -Dm644 dist/shojiwm.portal -t "$out/share/xdg-desktop-portal/portals"
    install -Dm644 dist/shojiwm-portals.conf -t "$out/share/xdg-desktop-portal"
    install -Dm644 dist/org.freedesktop.impl.portal.desktop.shojiwm.service \
      -t "$out/share/dbus-1/services"
    install -Dm644 dist/xdg-desktop-portal-shojiwm.service -t "$out/share/systemd/user"
    substituteInPlace \
      "$out/bin/shojiwm-session" \
      "$out/share/wayland-sessions/shojiwm.desktop" \
      "$out/share/dbus-1/services/org.freedesktop.impl.portal.desktop.shojiwm.service" \
      "$out/share/systemd/user/xdg-desktop-portal-shojiwm.service" \
      --replace-fail /usr/bin "$out/bin"

    # shoji_wm copies this to ~/.config/shojiwm on the first start.
    mkdir -p "$out/share/shojiwm/default-config"
    cp -R packages/config/. "$out/share/shojiwm/default-config/"

    # The same without starting it.
    makeWrapper "$out/bin/shoji_wm" "$out/bin/shojiwm-init-config" --add-flags --init-config

    runHook postInstall
  '';

  meta = {
    description = "A highly customizable Wayland compositor configured with TypeScript/TSX";
    homepage = "https://github.com/bea4dev/ShojiWM";
    license = lib.licenses.mit;
    platforms = lib.platforms.linux;
    mainProgram = "shoji_wm";
  };

  passthru.providedSessions = [ "shojiwm" ];
}
