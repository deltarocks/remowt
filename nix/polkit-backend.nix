{
  lib,
  craneLib,
  rustPlatform,
  pam,
  coreutils,
}: let
  crateName = "polkit-backend";
in
  craneLib.buildPackage {
    src = lib.cleanSourceWith {
      src = ../.;
      filter = path: type:
        (lib.hasSuffix "\.conf" path)
        || (lib.hasSuffix "\.service" path)
        || (craneLib.filterCargoSources path type);
    };

    pname = crateName;
    installPhase = ''
      mkdir -p $out/libexec
      cp -ar $src/cmds/${crateName}/share $out/
      cp -ar $src/cmds/${crateName}/etc $out/
      # Reference stripper hook wants write access to that.
      chmod a+w -R $out/share
      cp target/release/${crateName} $out/libexec/

      substituteInPlace $out/share/dbus-1/system-services/lach.polkit.helper1.conf \
        --replace-fail /bin/false ${coreutils}/bin/false
      substituteInPlace $out/etc/systemd/system/remowt-polkit-helper.service \
        --replace-fail @libexecdir@ ${placeholder "out"}/libexec
    '';

    cargoExtraArgs = "--locked -p ${crateName}";

    buildInputs = [
      rustPlatform.bindgenHook
      pam
    ];
  }
