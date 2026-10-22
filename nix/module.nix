# Shared module options for the NixOS and Home Manager modules.
#
# The two platform modules differ only in where they put the configuration
# file. Everything else, including the systemd user unit, lives here.
{
  config,
  lib,
  pkgs,
  ...
}:
let
  cfg = config.programs.lwp;
  tomlFormat = pkgs.formats.toml { };

  # The user manager does not always have the session environment, so the
  # display can be named explicitly. The same goes for the config path of a
  # system-wide configuration.
  environment = lib.filter (line: line != "") [
    (lib.optionalString (cfg.waylandDisplay != "") "WAYLAND_DISPLAY=${cfg.waylandDisplay}")
    (lib.optionalString (cfg.configPath != "") "LWP_CONFIG=${cfg.configPath}")
  ];

  # The user manager does not always have the session environment, so the
  # display can be named explicitly. The same goes for the config path of a
  # system-wide configuration. The user's own settings win over the defaults.
  serviceConfig = {
    ExecStart = "${cfg.package}/bin/lwp daemon --foreground";
    Restart = "on-failure";
    RestartSec = 2;
    Slice = "session.slice";
    # The daemon waits for the display instead of failing, so the service
    # starts with the session even when the compositor is still coming up.
  }
  // lib.optionalAttrs (environment != [ ]) {
    Environment = lib.concatStringsSep " " environment;
  }
  // cfg.systemd.serviceConfig;
in
{
  options.programs.lwp = {
    enable = lib.mkEnableOption "the lwp live wallpaper daemon";

    package = lib.mkOption {
      type = lib.types.package;
      default = pkgs.lwp;
      defaultText = lib.literalExpression "pkgs.lwp" config;
      description = ''
        The lwp package to run. Use the zero-copy package to get the dmabuf
        video path, which needs FFmpeg and libva at runtime.
      '';
    };

    waylandDisplay = lib.mkOption {
      type = lib.types.str;
      default = "";
      example = "wayland-1";
      description = ''
        The Wayland display to connect to. Empty inherits it from the
        session, which is the normal case.
      '';
    };

    configPath = lib.mkOption {
      type = lib.types.str;
      default = "";
      example = "/etc/lwp/config.toml";
      description = ''
        The configuration file the daemon reads, as an absolute path. Empty
        keeps the default of `~/.config/lwp/config.toml`.
      '';
    };

    config = lib.mkOption {
      type = lib.types.attrs;
      default = { };
      example = lib.literalExpression ''
        {
          daemon.default_fps = 30;
          rule = [ { source = "/home/user/pictures/forest.png"; fit = "cover"; } ];
        }
      '' config;
      description = ''
        The contents of the configuration file, as attributes. The shape
        follows the TOML file: a `daemon` table, a list of `rule` tables,
        and `playlist` tables.
      '';
    };

    systemd = {
      enable = lib.mkEnableOption "the systemd user service" // {
        default = true;
      };

      wantedBy = lib.mkOption {
        type = lib.types.listOf lib.types.str;
        default = [ "graphical-session.target" ];
        description = "The targets that want the user service.";
      };

      unitConfig = lib.mkOption {
        type = lib.types.attrs;
        default = { };
        example = lib.literalExpression "{ RequiresMountsFor = \"/data\"; }" config;
        description = "Extra options for the [Unit] section of the unit.";
      };

      serviceConfig = lib.mkOption {
        type = lib.types.attrs;
        default = { };
        example = lib.literalExpression "{ MemoryMax = \"256M\"; }" config;
        description = "Extra options for the [Service] section of the unit.";
      };
    };

    configFile = lib.mkOption {
      type = lib.types.path;
      internal = true;
      readOnly = true;
      description = "The generated configuration file.";
    };
  };

  config = lib.mkIf cfg.enable {
    programs.lwp.configFile = tomlFormat.generate "lwp-config.toml" cfg.config;

    systemd.user.services.lwp = lib.mkIf cfg.systemd.enable {
      description = "lwp live wallpaper daemon";
      after = [ "graphical-session.target" ];
      partOf = [ "graphical-session.target" ];
      wantedBy = cfg.systemd.wantedBy;
      unitConfig = lib.mkMerge [ cfg.systemd.unitConfig ];
      # The user unit starts with a minimal PATH, so the ffmpeg and ffprobe
      # binaries that video wallpapers call would not be found without this.
      path = [ pkgs.ffmpeg ];
      serviceConfig = serviceConfig;
    };
  };
}
