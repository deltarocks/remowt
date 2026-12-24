{ craneLib, src }:
let
  pname = "remowt-pds2";
in
craneLib.buildPackage {
  inherit pname src;

  cargoExtraArgs = "--locked -p ${pname}";

  meta.mainProgram = pname;
}
