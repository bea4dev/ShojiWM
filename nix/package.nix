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
  bash,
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
  # libdisplay-info-sys 0.3 only accepts libdisplay-info < 0.4; nixpkgs keeps 0.3
  # as libdisplay-info_0_3 since libdisplay-info moved to 0.4.
  libdisplay-info_0_3 ? libdisplay-info,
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
  version = "0.1.0";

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
    libdisplay-info_0_3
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

    install -Dm644 /dev/stdin "$out/share/wayland-sessions/shojiwm.desktop" <<EOF
[Desktop Entry]
Name=ShojiWM
Comment=Start the ShojiWM Wayland compositor
Exec=$out/bin/shoji_wm --tty
Type=Application
DesktopNames=ShojiWM
EOF

    install -Dm644 /dev/stdin "$out/share/xdg-desktop-portal/portals/shojiwm.portal" <<EOF
[portal]
DBusName=org.freedesktop.impl.portal.desktop.shojiwm
Interfaces=org.freedesktop.impl.portal.ScreenCast;org.freedesktop.impl.portal.Screenshot;
UseIn=ShojiWM
EOF

    install -Dm644 /dev/stdin "$out/share/dbus-1/services/org.freedesktop.impl.portal.desktop.shojiwm.service" <<EOF
[D-BUS Service]
Name=org.freedesktop.impl.portal.desktop.shojiwm
Exec=$out/bin/xdg-desktop-portal-shojiwm
SystemdService=xdg-desktop-portal-shojiwm.service
EOF

    install -Dm644 /dev/stdin "$out/share/systemd/user/xdg-desktop-portal-shojiwm.service" <<EOF
[Unit]
Description=Portal service (ShojiWM implementation)
PartOf=graphical-session.target
After=graphical-session.target

[Service]
Type=dbus
BusName=org.freedesktop.impl.portal.desktop.shojiwm
ExecStart=$out/bin/xdg-desktop-portal-shojiwm
Restart=always
RestartSec=500ms
TimeoutStopSec=10
EOF

    mkdir -p "$out/share/shojiwm/default-config"
    cp -R packages/config/. "$out/share/shojiwm/default-config/"

    install -Dm755 /dev/stdin "$out/bin/shojiwm-init-config" <<EOF
#!${bash}/bin/bash
set -euo pipefail

config_home="\''${XDG_CONFIG_HOME:-\''${HOME:?HOME is not set}/.config}"
user_config_dir="\$config_home/shojiwm"
created_config=0

if [ ! -e "\$user_config_dir/src/index.tsx" ]; then
  mkdir -p "\$user_config_dir"
  cp -R "$out/share/shojiwm/default-config/." "\$user_config_dir/"
  chmod -R u+w "\$user_config_dir"
  created_config=1
  echo "created ShojiWM config at \$user_config_dir"
else
  echo "keeping existing ShojiWM config at \$user_config_dir"
fi

mkdir -p "\$user_config_dir/node_modules"
if [ -e "\$user_config_dir/node_modules/shoji_wm" ] || [ -L "\$user_config_dir/node_modules/shoji_wm" ]; then
  rm -rf "\$user_config_dir/node_modules/shoji_wm"
fi
ln -s "$out/lib/shojiwm/packages/shoji_wm" "\$user_config_dir/node_modules/shoji_wm"

cat > "\$user_config_dir/package.json" <<'PACKAGE_JSON'
{
  "name": "shojiwm-user-config",
  "private": true,
  "type": "module",
  "dependencies": {
    "shoji_wm": "file:./node_modules/shoji_wm"
  }
}
PACKAGE_JSON

cat > "\$user_config_dir/tsconfig.json" <<'TSCONFIG_JSON'
{
  "compilerOptions": {
    "target": "ES2022",
    "module": "ESNext",
    "moduleResolution": "Bundler",
    "jsx": "react-jsx",
    "jsxImportSource": "shoji_wm",
    "strict": true,
    "verbatimModuleSyntax": true,
    "noEmit": true
  }
}
TSCONFIG_JSON

echo "ShojiWM config is ready."
EOF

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
