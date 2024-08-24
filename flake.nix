{
  description = "Jrsonnet";
  inputs = {
    nixpkgs.url = "github:nixos/nixpkgs";
    flake-parts = {
      url = "github:hercules-ci/flake-parts";
      inputs.nixpkgs-lib.follows = "nixpkgs";
    };
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
    crane = {
      url = "github:ipetkov/crane";
      inputs.nixpkgs.follows = "nixpkgs";
    };
    shelly = {
      url = "github:CertainLach/shelly";
      inputs = {
        flake-parts.follows = "flake-parts";
        nixpkgs.follows = "nixpkgs";
      };
    };
  };
  outputs = inputs @ {
    nixpkgs,
    flake-parts,
    rust-overlay,
    crane,
    ...
  }:
    flake-parts.lib.mkFlake {inherit inputs;} {
      imports = [inputs.shelly.flakeModule ./nix/nixos-modules.nix];
      systems = nixpkgs.lib.systems.flakeExposed;
      perSystem = {
        config,
        system,
        pkgs,
        ...
      }: let
        rust = pkgs.rust-bin.fromRustupToolchainFile ./rust-toolchain.toml;
        craneLib = (crane.mkLib pkgs).overrideToolchain rust;
      in {
        _module.args.pkgs = import nixpkgs {
          inherit system;
          overlays = [rust-overlay.overlays.default];
        };
        packages.polkit-backend = pkgs.callPackage ./nix/polkit-backend.nix {
          inherit craneLib;
        };
        shelly.shells.default = {
          factory = craneLib.devShell;
          packages = with pkgs; [
            cargo-edit
            cargo-asm
            cargo-outdated
            lld
            hyperfine
            valgrind
            kcachegrind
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
