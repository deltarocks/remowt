{
  craneLib,
  remowt-agents-bundle,
  src,
}:
let
  pname = "remowt-ssh";
in
craneLib.buildPackage {
  inherit pname src;

  cargoExtraArgs = "--locked -p ${pname}";

  REMOWT_AGENTS_DIR = "${remowt-agents-bundle}";
}
