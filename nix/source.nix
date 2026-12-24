{ craneLib, lib }:
lib.cleanSourceWith {
  src = ../.;
  filter = path: type: craneLib.filterCargoSources path type || lib.hasSuffix ".pds" path;
  name = "source";
}
