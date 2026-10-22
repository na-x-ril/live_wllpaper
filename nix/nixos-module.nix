# NixOS module for the lwp live wallpaper daemon.
#
# The configuration file is system-wide, because a system daemon has no way to
# know where a per-user file would be. The daemon reads it through the
# LWP_CONFIG environment variable, which the service sets.
{ config, lib, pkgs, ... }:
let
  cfg = config.programs.lwp;
in
{
  imports = [ ./module.nix ];

  config = lib.mkIf cfg.enable {
    programs.lwp.configPath = "/etc/lwp/config.toml";

    environment.etc."lwp/config.toml".source = cfg.configFile;

    # The daemon is controlled through the CLI, so enabling the service
    # installs the matching package as well.
    environment.systemPackages = [ cfg.package ];
  };
}
