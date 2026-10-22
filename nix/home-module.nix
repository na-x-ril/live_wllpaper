# Home Manager module for the lwp live wallpaper daemon.
#
# The configuration file goes to the default location, so the daemon finds
# it without an environment variable.
{
  config,
  lib,
  pkgs,
  ...
}:
let
  cfg = config.programs.lwp;
in
{
  imports = [ ./module.nix ];

  config = lib.mkIf cfg.enable {
    xdg.configFile."lwp/config.toml".source = cfg.configFile;

    # The daemon is controlled through the CLI, so enabling the service
    # installs the matching package as well.
    home.packages = [ cfg.package ];
  };
}
