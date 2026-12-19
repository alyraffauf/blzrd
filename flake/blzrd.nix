{
  config,
  lib,
  ...
}: let
  cfg = config.blzrd;
  blzrdLib = import ./lib.nix {inherit lib;};
in {
  options.blzrd = {
    nodes = lib.mkOption {
      default = {};
      description = "Nodes managed by blzrd.";
      type = lib.types.attrsOf (lib.types.submodule {
        freeformType = lib.types.attrsOf lib.types.raw;

        options = {
          output = lib.mkOption {
            description = "The system derivation to deploy.";
            type = lib.types.raw;
          };

          hostname = lib.mkOption {
            default = null;
            description = "The SSH hostname; defaults to the node name in blzrd.";
            type = lib.types.nullOr lib.types.str;
          };

          type = lib.mkOption {
            default = null;
            description = "The activation backend: nixos, darwin, or system-manager. System-manager must be specified explicitly.";
            type = lib.types.nullOr (lib.types.enum ["darwin" "nixos" "system-manager"]);
          };

          user = lib.mkOption {
            description = "The SSH and deployment user.";
            type = lib.types.str;
          };
        };
      });
    };

    checks = {
      enable =
        lib.mkEnableOption "the blzrd node flake check"
        // {
          default = true;
        };

      validateOutputs = lib.mkOption {
        default = false;
        description = "Whether to evaluate matching-platform node outputs and verify they are derivations in checks.blzrd-nodes.";
        type = lib.types.bool;
      };
    };
  };

  config = {
    flake.blzrd.nodes = cfg.nodes;

    perSystem = {
      pkgs,
      system,
      ...
    }:
      lib.mkIf cfg.checks.enable {
        checks.blzrd-nodes = blzrdLib.checkNodes {
          inherit pkgs system;
          inherit (cfg) nodes;
          inherit (cfg.checks) validateOutputs;
        };
      };
  };
}
