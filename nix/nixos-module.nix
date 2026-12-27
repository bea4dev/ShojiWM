{ self }:

{
  config,
  lib,
  pkgs,
  ...
}:

let
  cfg = config.programs.shojiwm;
  # Built from the system's nixpkgs, not the one pinned in ShojiWM's flake.lock: the
  # compositor loads the system graphics driver (/run/opengl-driver), and a driver from a
  # newer nixpkgs can need a newer glibc than a binary built from an older pin provides.
  defaultPackage = pkgs.callPackage ./package.nix {
    libgbm = pkgs.libgbm or pkgs.mesa;
  };
  defaultXwayland = pkgs.xwayland or (pkgs.xorg.xwayland or null);
  defaultSatellite = pkgs.xwayland-satellite or null;
  gtkPortal = pkgs.xdg-desktop-portal-gtk or null;
  initConfigUsers = cfg.initConfig.users;

  shojiPackage =
    if cfg.package ? override then
      cfg.package.override {
        xwayland = defaultXwayland;
        xwaylandSatellite =
          if cfg.xwaylandSatellite.enable then cfg.xwaylandSatellite.package else null;
      }
    else
      cfg.package;

  # The capability has to come from a wrapper: files in the store cannot carry one.
  # It has a name of its own, so that `shoji_wm` in a terminal stays the plain program.
  niceWrapper = "shoji_wm-nice";
  niceSession = pkgs.runCommand "shojiwm-nice-session" { passthru.providedSessions = [ "shojiwm" ]; } ''
    install -Dm755 ${../dist/shojiwm-session} "$out/bin/shojiwm-session"
    substituteInPlace "$out/bin/shojiwm-session" \
      --replace-fail "shoji_wm=/usr/bin/shoji_wm" "shoji_wm=${config.security.wrapperDir}/${niceWrapper}"
    patchShebangs "$out/bin"
    install -Dm644 ${shojiPackage}/share/wayland-sessions/shojiwm.desktop \
      "$out/share/wayland-sessions/shojiwm.desktop"
    substituteInPlace "$out/share/wayland-sessions/shojiwm.desktop" \
      --replace-fail "${shojiPackage}/bin/shoji_wm --tty" "$out/bin/shojiwm-session"
  '';
in
{
  options.programs.shojiwm = {
    enable = lib.mkEnableOption "ShojiWM";

    package = lib.mkOption {
      type = lib.types.package;
      default = defaultPackage;
      defaultText = lib.literalExpression "pkgs.callPackage \"\${shojiwm}/nix/package.nix\" { }";
      description = ''
        ShojiWM package to install. The default builds ShojiWM from the system's nixpkgs so
        that it can load the system graphics driver. Setting this to the flake's
        `packages.''${system}.default` uses the nixpkgs pinned by ShojiWM instead; that package
        falls back to its own mesa when the system driver cannot be loaded.
      '';
    };

    capSysNice = lib.mkOption {
      type = lib.types.bool;
      default = true;
      description = ''
        Whether to start the ShojiWM session with the CAP_SYS_NICE capability, which lets
        its GPU work go ahead of its clients' and gives the threads that draw a frame
        real-time CPU priority. Without it a busy client can make ShojiWM drop frames. Programs started from ShojiWM do not get the capability.
      '';
    };

    portal.enable = lib.mkOption {
      type = lib.types.bool;
      default = true;
      description = "Whether to enable xdg-desktop-portal-shojiwm for screen capture.";
    };

    portal.gtkFallback = lib.mkOption {
      type = lib.types.bool;
      default = true;
      description = "Whether to install xdg-desktop-portal-gtk as the fallback portal backend.";
    };

    initConfig.enable = lib.mkOption {
      type = lib.types.bool;
      default = false;
      description = ''
        Whether to initialize ShojiWM TypeScript config for selected users
        during system activation. Existing src/index.tsx files are kept, while
        the shoji_wm package symlink is refreshed on every activation.
      '';
    };

    initConfig.users = lib.mkOption {
      type = lib.types.listOf lib.types.str;
      default = [ ];
      example = [ "bea4dev" ];
      description = "Users whose ~/.config/shojiwm directory should be initialized.";
    };

    xwaylandSatellite.enable = lib.mkOption {
      type = lib.types.bool;
      default = false;
      description = ''
        Whether to run a separately packaged xwayland-satellite as its own
        process instead of the one built into ShojiWM. Useful for debugging or
        for trying another xwayland-satellite branch.
      '';
    };

    xwaylandSatellite.package = lib.mkOption {
      type = lib.types.nullOr lib.types.package;
      default = defaultSatellite;
      defaultText = lib.literalExpression "pkgs.xwayland-satellite or null";
      description = ''
        xwayland-satellite package run as a separate process when
        `xwaylandSatellite.enable` is set. ShojiWM's built-in xwayland-satellite
        is used otherwise.
      '';
    };
  };

  config = lib.mkIf cfg.enable {
    assertions = [
      {
        assertion = !cfg.xwaylandSatellite.enable || cfg.xwaylandSatellite.package != null;
        message = ''
          programs.shojiwm.xwaylandSatellite.enable is true, but pkgs.xwayland-satellite
          is not available. Set programs.shojiwm.xwaylandSatellite.package explicitly,
          or disable xwaylandSatellite.
        '';
      }
      {
        assertion = !cfg.portal.enable || !cfg.portal.gtkFallback || gtkPortal != null;
        message = ''
          programs.shojiwm.portal.gtkFallback is true, but xdg-desktop-portal-gtk
          is not available in this nixpkgs. Disable gtkFallback or provide a newer nixpkgs.
        '';
      }
      {
        assertion = !cfg.initConfig.enable || initConfigUsers != [ ];
        message = ''
          programs.shojiwm.initConfig.enable is true, but initConfig.users is empty.
          Set programs.shojiwm.initConfig.users to the user accounts that should
          receive ~/.config/shojiwm.
        '';
      }
      {
        assertion =
          !cfg.initConfig.enable
          || lib.all (user: builtins.hasAttr user config.users.users) initConfigUsers;
        message = ''
          programs.shojiwm.initConfig.users contains a user that is not declared
          in users.users. Declare the user in users.users or remove it from the
          initConfig.users list.
        '';
      }
    ];

    environment.systemPackages =
      # The session's own desktop entry comes first, since both packages have one.
      lib.optional cfg.capSysNice (lib.hiPrio niceSession)
      ++ [
        shojiPackage
      ]
      ++ lib.optional (defaultXwayland != null) defaultXwayland
      ++ lib.optional (cfg.xwaylandSatellite.enable && cfg.xwaylandSatellite.package != null)
        cfg.xwaylandSatellite.package
      ++ lib.optional (cfg.portal.enable && cfg.portal.gtkFallback && gtkPortal != null) gtkPortal;

    services.displayManager.sessionPackages = [
      (if cfg.capSysNice then niceSession else shojiPackage)
    ];

    security.wrappers = lib.mkIf cfg.capSysNice {
      ${niceWrapper} = {
        owner = "root";
        group = "root";
        capabilities = "cap_sys_nice+ep";
        source = "${shojiPackage}/bin/shoji_wm";
      };
    };

    hardware.graphics.enable = true;

    system.activationScripts.shojiwm-init-config = lib.mkIf cfg.initConfig.enable (
      lib.stringAfter [ "users" ] (
        lib.concatMapStringsSep "\n" (
          user:
          let
            userConfig = config.users.users.${user};
            home = userConfig.home or "/home/${user}";
            group = userConfig.group or "users";
            quotedUser = lib.escapeShellArg user;
            quotedGroup = lib.escapeShellArg group;
            quotedHome = lib.escapeShellArg home;
            quotedConfigHome = lib.escapeShellArg "${home}/.config";
          in
          ''
            echo "initializing ShojiWM config for ${user}"
            install -d -m 0755 -o ${quotedUser} -g ${quotedGroup} ${quotedHome}
            ${pkgs.util-linux}/bin/runuser -u ${quotedUser} -- \
              env HOME=${quotedHome} XDG_CONFIG_HOME=${quotedConfigHome} \
              ${shojiPackage}/bin/shojiwm-init-config
          ''
        ) initConfigUsers
      )
    );

    xdg.portal = lib.mkIf cfg.portal.enable {
      enable = true;
      extraPortals =
        [ shojiPackage ]
        ++ lib.optional (cfg.portal.gtkFallback && gtkPortal != null) gtkPortal;
      # xdg-desktop-portal reads <desktop>-portals.conf with the desktop name
      # in lowercase, so this is shojiwm-portals.conf.
      config.shojiwm =
        {
          "org.freedesktop.impl.portal.ScreenCast" = [ "shojiwm" ];
          "org.freedesktop.impl.portal.Screenshot" = [ "shojiwm" ];
        }
        // lib.optionalAttrs cfg.portal.gtkFallback {
          default = [ "gtk" ];
        };
    };

    # shojiPackage already installs xdg-desktop-portal-shojiwm.service, so the service is
    # not defined again here. These two options only shape what a user's own settings for it
    # (e.g. environment.SHOJIWM_PORTAL_PICKER) turn into:
    systemd.user.services.xdg-desktop-portal-shojiwm = lib.mkIf cfg.portal.enable {
      # A drop-in for the packaged unit. NixOS would otherwise write a unit of its own, which
      # hides the packaged one and has no ExecStart.
      overrideStrategy = "asDropin";
      # Keep the PATH of the user's session, which programs started by the portal need.
      # NixOS would otherwise replace it with a minimal one.
      enableDefaultPath = false;
    };
  };
}
