{
  bifrostlink-pds2,
  callPackage,
  craneLib,
}:
let
  src = callPackage ./source.nix { inherit craneLib; };
  remowt-agents-bundle = callPackage ./remowt-agents-bundle.nix { inherit craneLib src; };
in
{
  inherit remowt-agents-bundle;
  remowt-agent-windows = callPackage ./remowt-agent-windows.nix { inherit craneLib src; };
  remowt-guest-rig = callPackage ./remowt-guest-rig.nix { };
  remowt-ssh = callPackage ./remowt-ssh.nix { inherit craneLib remowt-agents-bundle src; };
  remowt-ts = callPackage ./remowt-ts.nix { inherit bifrostlink-pds2; };
}
