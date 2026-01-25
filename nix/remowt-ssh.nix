{
  craneLib,
  agents,
  rofi,
}:
let
  crateName = "remowt-ssh";
in
craneLib.buildPackage {
  src = craneLib.cleanCargoSource ../.;

  pname = crateName;

  cargoExtraArgs = "--locked -p ${crateName}";

  REMOWT_AGENTS_DIR = "${agents}";
  ROFI = "${rofi}/bin/rofi";
}
