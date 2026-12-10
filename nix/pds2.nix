{
  inputs,
  lib,
  rustPlatform,
}:
rustPlatform.buildRustPackage {
  pname = "pds2";
  version = (lib.importTOML "${inputs.pds2}/crates/pds2/Cargo.toml").package.version;
  src = inputs.pds2;
  cargoLock.lockFile = "${inputs.pds2}/Cargo.lock";
  cargoBuildFlags = [
    "-p"
    "pds2"
  ];
  doCheck = false;
  meta.mainProgram = "pds2";
}
