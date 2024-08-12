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
      systemd.services.remowt-polkit-helper = {
        aliases = ["dbus-lach.polkit.helper1.service"];
        # Restarting can kill in-progress auth requests.
        # It is good to have it restarted for security, but I didn't decided on the flow yet, graceful shutdown?..
        unitConfig.X-RestartIfChanged = false;
      };
    };
  };
}
