{
  remowt-pds2,
  runCommandLocal,
}:
runCommandLocal "remowt-ts" { nativeBuildInputs = [ remowt-pds2 ]; } ''
  cp -r ${../ts/remowt} $out
  chmod u+w $out
  remowt-pds2 compile ${../crates/remowt-link-shared/schema/remowt.pds} typescript --to $out/generated
''
