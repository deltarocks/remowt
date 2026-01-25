{
  craneLib,
  lib,
  pkgs,
}: let
  crateName = "remowt-agent";

  buildFor = {
    target,
    crossPkgs,
  }: let
    cc = crossPkgs.stdenv.cc;
    linkerEnv = "CARGO_TARGET_${lib.toUpper (builtins.replaceStrings ["-"] ["_"] target)}_LINKER";
  in
    craneLib.buildPackage ({
        src = craneLib.cleanCargoSource ../.;
        pname = "${crateName}-${target}";

        cargoExtraArgs = "--locked -p ${crateName}";

        CARGO_BUILD_TARGET = target;
        CARGO_BUILD_RUSTFLAGS = "-C target-feature=+crt-static";

        depsBuildBuild = [cc];
        doCheck = false;
      }
      // {
        ${linkerEnv} = "${cc}/bin/${cc.targetPrefix}cc";
      });
in {
  x86_64 = buildFor {
    target = "x86_64-unknown-linux-musl";
    crossPkgs = pkgs;
  };
  aarch64 = buildFor {
    target = "aarch64-unknown-linux-musl";
    crossPkgs = pkgs.pkgsCross.aarch64-multiplatform-musl;
  };
  armv7l = buildFor {
    target = "armv7-unknown-linux-musleabihf";
    crossPkgs = pkgs.pkgsCross.armv7l-hf-multiplatform.pkgsMusl;
  };
}
