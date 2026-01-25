{
  description = "Remowt";
  inputs = {
    nixpkgs.url = "github:nixos/nixpkgs/release-25.11";
    flake-parts = {
      url = "github:hercules-ci/flake-parts";
      inputs.nixpkgs-lib.follows = "nixpkgs";
    };
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
    crane.url = "github:ipetkov/crane";
    shelly.url = "github:CertainLach/shelly";
  };
  outputs =
    inputs@{
      nixpkgs,
      flake-parts,
      rust-overlay,
      crane,
      ...
    }:
    flake-parts.lib.mkFlake { inherit inputs; } {
      imports = [
        inputs.shelly.flakeModule
        ./nix/nixos-modules.nix
      ];
      systems = nixpkgs.lib.systems.flakeExposed;
      perSystem =
        {
          config,
          self',
          system,
          pkgs,
          ...
        }:
        let
          rust = pkgs.rust-bin.fromRustupToolchainFile ./rust-toolchain.toml;
          craneLib = (crane.mkLib pkgs).overrideToolchain rust;
        in
        {
          _module.args.pkgs = import nixpkgs {
            inherit system;
            overlays = [ rust-overlay.overlays.default ];
          };
          packages = let
            remowtAgent = pkgs.callPackage ./nix/remowt-agent.nix {
              inherit craneLib;
            };
          in {
            polkit-backend = pkgs.callPackage ./nix/polkit-backend.nix {
              inherit craneLib;
            };
            remowt-agent = remowtAgent.x86_64;
            remowt-agent-aarch64 = remowtAgent.aarch64;
            remowt-agent-armv7l = remowtAgent.armv7l;
            remowt-agents = pkgs.callPackage ./nix/remowt-agents-bundle.nix {
              agents = remowtAgent;
            };
            remowt-ssh = pkgs.callPackage ./nix/remowt-ssh.nix {
              inherit craneLib;
              agents = self'.packages.remowt-agents;
            };
          };
          shelly.shells.default = {
            factory = craneLib.devShell;
            packages = with pkgs; [
              cargo-edit
              cargo-outdated
              lld
              hyperfine
              valgrind
              graphviz
              cargo-release
              rustPlatform.bindgenHook
              pam
              just
            ];
          };
          formatter = pkgs.alejandra;
        };
    };
}
