{
  description = "Remote agent and its client over bifrostlink";

  inputs = {
    nixpkgs.url = "github:nixos/nixpkgs/release-26.05";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
    flake-parts = {
      url = "github:hercules-ci/flake-parts";
      inputs.nixpkgs-lib.follows = "nixpkgs";
    };
    crane.url = "github:ipetkov/crane";
    shelly.url = "github:CertainLach/shelly";
    treefmt-nix = {
      url = "github:numtide/treefmt-nix";
      inputs.nixpkgs.follows = "nixpkgs";
    };
    sbx-gvisor.url = "git+file:///home/lach/Projects/deltarocks/sbx-gvisor?ref=HEAD";
    pds2 = {
      url = "github:deltarocks/pds2/0a928b708a288737dfa542d9d6dfd70a2c850551";
      flake = false;
    };
  };
  outputs =
    inputs:
    inputs.flake-parts.lib.mkFlake
      {
        inherit inputs;
      }
      {
        imports = [ inputs.shelly.flakeModule ];
        systems = [
          "x86_64-linux"
          "aarch64-linux"
        ];
        perSystem =
          {
            system,
            pkgs,
            self',
            inputs',
            ...
          }:
          let
            rust = (pkgs.rust-bin.fromRustupToolchainFile ./rust-toolchain.toml).override {
              enableLibsecret = false;
            };
            craneLib = (inputs.crane.mkLib pkgs).overrideToolchain rust;
            treefmt = (inputs.treefmt-nix.lib.evalModule pkgs ./treefmt.nix).config.build;
          in
          {
            _module.args.pkgs = import inputs.nixpkgs {
              inherit system;
              overlays = [ inputs.rust-overlay.overlays.default ];
            };
            packages =
              pkgs.callPackages ./nix {
                inherit craneLib inputs;
              }
              // {
                inherit (inputs'.sbx-gvisor.packages) sbx-share sbx-guestfs sbx-guestfs-windows;
              };
            checks.formatting = treefmt.check inputs.self;
            shelly.shells.default = {
              factory = craneLib.devShell;
              packages = with pkgs; [
                rust
                pkg-config
                just
              ];
              environment.REMOWT_AGENTS_DIR = "${self'.packages.remowt-agents-bundle}";
            };
            formatter = treefmt.wrapper;
          };
      };
}
