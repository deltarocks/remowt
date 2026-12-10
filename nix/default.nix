{
  callPackage,
  craneLib,
  inputs,
}:
let
  remowt-agents-bundle = callPackage ./remowt-agents-bundle.nix { inherit craneLib; };
in
{
  inherit remowt-agents-bundle;
  remowt-agent-windows = callPackage ./remowt-agent-windows.nix { inherit craneLib; };
  remowt-guest-rig = callPackage ./remowt-guest-rig.nix { };
  remowt-ssh = callPackage ./remowt-ssh.nix { inherit craneLib remowt-agents-bundle; };
  pds2 = callPackage ./pds2.nix { inherit inputs; };
}
