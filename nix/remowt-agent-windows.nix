{
  craneLib,
  pkgsCross,
}:
let
  target = "x86_64-pc-windows-gnu";
  cc = pkgsCross.mingwW64.stdenv.cc;
  pthreads = pkgsCross.mingwW64.windows.pthreads;
  ccBin = "${cc}/bin/${cc.targetPrefix}";
  common = {
    src = craneLib.cleanCargoSource ../.;
    CARGO_BUILD_TARGET = target;
    CARGO_BUILD_RUSTFLAGS = "-C target-feature=+crt-static -L ${pthreads}/lib";
    CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER = "${ccBin}cc";
    CC_x86_64_pc_windows_gnu = "${ccBin}cc";
    CXX_x86_64_pc_windows_gnu = "${ccBin}c++";
    AR_x86_64_pc_windows_gnu = "${ccBin}ar";
    depsBuildBuild = [ cc ];
    doCheck = false;
  };
  cargoArtifacts = craneLib.buildDepsOnly (
    common
    // {
      pname = "remowt-agent-${target}";
      cargoExtraArgs = "--locked -p remowt-agent";
    }
  );
in
craneLib.buildPackage (
  common
  // {
    pname = "remowt-agent-${target}";
    cargoExtraArgs = "--locked -p remowt-agent";
    inherit cargoArtifacts;
    passthru.pipeRelay = craneLib.buildPackage (
      common
      // {
        pname = "remowt-pipe-relay-${target}";
        inherit cargoArtifacts;
        cargoExtraArgs = "--locked -p remowt-agent --example pipe_relay";
      }
    );
  }
)
