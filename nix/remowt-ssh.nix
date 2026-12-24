{
  craneLib,
  libvpx,
  pkg-config,
  remowt-agents-bundle,
  src,
}:
let
  pname = "remowt-ssh";
in
craneLib.buildPackage {
  inherit pname src;

  cargoExtraArgs = "--locked -p ${pname}";

  nativeBuildInputs = [ pkg-config ];
  buildInputs = [ libvpx ];

  REMOWT_AGENTS_DIR = "${remowt-agents-bundle}";
}
