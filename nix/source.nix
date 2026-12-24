{ craneLib, lib }:
lib.cleanSourceWith {
  src = ../.;
  filter = path: type: craneLib.filterCargoSources path type || lib.hasSuffix ".pds" path || lib.hasSuffix ".xkb" path || lib.hasSuffix ".c" path;
  name = "source";
}
