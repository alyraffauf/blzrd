{
  description = "A Flake deployment tool for NixOS, Darwin, and system-manager clusters.";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

    treefmt-nix = {
      url = "github:numtide/treefmt-nix";
      inputs.nixpkgs.follows = "nixpkgs";
    };

    flake-parts.url = "github:hercules-ci/flake-parts";
  };

  outputs = inputs @ {flake-parts, ...}:
    flake-parts.lib.mkFlake {inherit inputs;} {
      systems = [
        "aarch64-darwin"
        "aarch64-linux"
        "x86_64-linux"
      ];

      imports = [
        ./flake/checks.nix
        ./flake/devShells.nix
        ./flake/packages.nix
        ./flake/treefmt.nix
        inputs.treefmt-nix.flakeModule
      ];

      flake = {
        flakeModule = ./flake/blzrd.nix;
        lib = import ./flake/lib.nix {lib = inputs.nixpkgs.lib;};
      };
    };
}
