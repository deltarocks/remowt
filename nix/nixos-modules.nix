{config, ...}: {
  flake.nixosModules = rec {
    default = polkit-backend;
    polkit-backend = {pkgs, ...}: {
      services.dbus.packages = [
        config.flake.packages.${pkgs.stdenv.system}.polkit-backend
      ];
      systemd.packages = [
        config.flake.packages.${pkgs.stdenv.system}.polkit-backend
      ];
    };
  };
}
