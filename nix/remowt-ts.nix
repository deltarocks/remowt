{
  bifrostlink-pds2,
  runCommandLocal,
}:
runCommandLocal "remowt-ts" { nativeBuildInputs = [ bifrostlink-pds2 ]; } ''
  cp -r ${../ts/remowt} $out
  chmod u+w $out
  bifrostlink-pds2 compile ${../crates/remowt-link-shared/schema/remowt.pds} typescript --to $out/generated
''
