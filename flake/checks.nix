{inputs, ...}: {
  perSystem = {
    lib,
    pkgs,
    ...
  }: let
    blzrdLib = import ./lib.nix {inherit lib;};

    fakeDerivation = {
      type = "derivation";
      name = "fake-system";
    };

    darwinPkgs =
      pkgs
      // {
        stdenv = {
          hostPlatform.system = "aarch64-darwin";
        };
      };

    linuxPkgs =
      pkgs
      // {
        stdenv = {
          hostPlatform.system = "x86_64-linux";
        };
      };

    mkTestFlake = blzrdConfig:
      inputs.flake-parts.lib.mkFlake {inherit inputs;} {
        systems = [
          "aarch64-darwin"
          "aarch64-linux"
          "x86_64-darwin"
          "x86_64-linux"
        ];

        imports = [./blzrd.nix];

        perSystem._module.args.pkgs = pkgs;

        blzrd = blzrdConfig;
      };

    isOk = expr: (builtins.tryEval expr).success;

    tests = {
      # Metadata-only validation (validateOutputs = false) does not force outputs.
      metadataOnlySkipsAllOutputs =
        blzrdLib.validateNodesWith {
          system = "x86_64-linux";
          validateOutputs = false;
        } {
          linuxNode = {
            output = throw "nixos output must not be evaluated when validateOutputs = false";
            type = "nixos";
            user = "root";
          };
          darwinNode = {
            output = throw "darwin output must not be evaluated when validateOutputs = false";
            type = "darwin";
            user = "aly";
          };
          smNode = {
            output = throw "system-manager output must not be evaluated when validateOutputs = false";
            type = "system-manager";
            user = "deploy";
          };
          untypedNode = {
            output = throw "untyped output must not be evaluated when validateOutputs = false";
            hostname = "custom.example.com";
            user = "root";
          };
        }
        == [];

      # Metadata-only validation still checks output attribute presence and metadata fields.
      metadataOnlyCatchesMissingOutputAndBadMetadata =
        blzrdLib.validateNodesWith {
          system = "x86_64-linux";
          validateOutputs = false;
        } {
          broken = {
            hostname = "";
            type = "freebsd";
            user = "";
          };
        }
        == [
          "node 'broken': output must be set"
          "node 'broken': user must be a non-empty string"
          "node 'broken': hostname must be null or a non-empty string"
          "node 'broken': type must be null, darwin, nixos, or system-manager"
        ];

      metadataOnlyRejectsNonAttrsetNodes =
        blzrdLib.validateNodesWith {validateOutputs = false;} "not-an-attrset"
        == ["blzrd.nodes must be an attribute set"];

      metadataOnlyRejectsNonAttrsetNode =
        blzrdLib.validateNodesWith {validateOutputs = false;} {
          bad = "not-an-attrset";
        }
        == ["node 'bad': must be an attribute set"];

      # Cross-system skipping on *-linux when validateOutputs = true.
      linuxSkipsDarwinOutput =
        blzrdLib.validateNodesWith {
          system = "x86_64-linux";
          validateOutputs = true;
        } {
          nixosNode = {
            output = fakeDerivation;
            type = "nixos";
            user = "root";
          };
          smNode = {
            output = fakeDerivation;
            type = "system-manager";
            user = "deploy";
          };
          darwinNode = {
            output = throw "darwin output must not be evaluated on x86_64-linux";
            type = "darwin";
            user = "aly";
          };
          untypedNode = {
            output = fakeDerivation;
            user = "root";
          };
        }
        == [];

      aarch64LinuxSkipsDarwinOutput =
        blzrdLib.validateNodesWith {
          system = "aarch64-linux";
          validateOutputs = true;
        } {
          darwinNode = {
            output = throw "darwin output must not be evaluated on aarch64-linux";
            type = "darwin";
            user = "aly";
          };
        }
        == [];

      linuxStillChecksDarwinOutputPresence =
        blzrdLib.validateNodesWith {
          system = "x86_64-linux";
          validateOutputs = true;
        } {
          darwinNode = {
            type = "darwin";
            user = "aly";
          };
        }
        == ["node 'darwinNode': output must be set"];

      linuxRejectsNonDerivationNixosOutput =
        blzrdLib.validateNodesWith {
          system = "x86_64-linux";
          validateOutputs = true;
        } {
          nixosNode = {
            output = "not-a-derivation";
            type = "nixos";
            user = "root";
          };
          smNode = {
            output = null;
            type = "system-manager";
            user = "deploy";
          };
        }
        == [
          "node 'nixosNode': output must be a derivation"
          "node 'smNode': output must be a derivation"
        ];

      # Cross-system skipping on *-darwin when validateOutputs = true.
      darwinSkipsLinuxOutputs =
        blzrdLib.validateNodesWith {
          system = "aarch64-darwin";
          validateOutputs = true;
        } {
          nixosNode = {
            output = throw "nixos output must not be evaluated on aarch64-darwin";
            type = "nixos";
            user = "root";
          };
          smNode = {
            output = throw "system-manager output must not be evaluated on aarch64-darwin";
            type = "system-manager";
            user = "deploy";
          };
          darwinNode = {
            output = fakeDerivation;
            type = "darwin";
            user = "aly";
          };
          untypedNode = {
            output = fakeDerivation;
            user = "aly";
          };
        }
        == [];

      x86DarwinSkipsLinuxOutputs =
        blzrdLib.validateNodesWith {
          system = "x86_64-darwin";
          validateOutputs = true;
        } {
          nixosNode = {
            output = throw "nixos output must not be evaluated on x86_64-darwin";
            type = "nixos";
            user = "root";
          };
          smNode = {
            output = throw "system-manager output must not be evaluated on x86_64-darwin";
            type = "system-manager";
            user = "deploy";
          };
        }
        == [];

      darwinStillChecksLinuxOutputPresence =
        blzrdLib.validateNodesWith {
          system = "aarch64-darwin";
          validateOutputs = true;
        } {
          nixosNode = {
            type = "nixos";
            user = "root";
          };
        }
        == ["node 'nixosNode': output must be set"];

      darwinRejectsNonDerivationDarwinOutput =
        blzrdLib.validateNodesWith {
          system = "aarch64-darwin";
          validateOutputs = true;
        } {
          darwinNode = {
            output = {};
            type = "darwin";
            user = "aly";
          };
        }
        == ["node 'darwinNode': output must be a derivation"];

      # Backwards compatibility of validateNodes and assertValidNodes.
      legacyValidateNodesValidatesAllPlatforms =
        blzrdLib.validateNodes {
          nixosNode = {
            output = fakeDerivation;
            type = "nixos";
            user = "root";
          };
          darwinNode = {
            output = fakeDerivation;
            type = "darwin";
            user = "aly";
          };
          smNode = {
            output = fakeDerivation;
            type = "system-manager";
            user = "deploy";
          };
        }
        == [];

      legacyValidateNodesRejectsBadOutputs =
        blzrdLib.validateNodes {
          missingOutput = {
            type = "nixos";
            user = "root";
          };
          badDarwin = {
            output = "not-a-drv";
            type = "darwin";
            user = "aly";
          };
        }
        == [
          "node 'badDarwin': output must be a derivation"
          "node 'missingOutput': output must be a derivation"
        ];

      legacyAssertValidNodesReturnsNodes = let
        nodes = {
          server = {
            output = fakeDerivation;
            type = "nixos";
            user = "root";
          };
        };
      in
        blzrdLib.assertValidNodes nodes == nodes;

      legacyAssertValidNodesThrowsOnInvalid =
        !isOk (blzrdLib.assertValidNodes {
          server = {
            output = "not-a-drv";
            type = "nixos";
            user = "root";
          };
        });

      # checkNodes default behavior (metadata-only) and opt-in validateOutputs with inferred system.
      checkNodesDefaultsToMetadataOnly = isOk (blzrdLib.checkNodes {
        pkgs = linuxPkgs;
        nodes = {
          nixosNode = {
            output = throw "checkNodes default must not force nixos output";
            type = "nixos";
            user = "root";
          };
          darwinNode = {
            output = throw "checkNodes default must not force darwin output";
            type = "darwin";
            user = "aly";
          };
        };
      });

      checkNodesRejectsInvalidMetadataByDefault =
        !isOk (blzrdLib.checkNodes {
          pkgs = linuxPkgs;
          nodes = {
            broken = {
              output = throw "must not force output";
              type = "nixos";
              user = "";
            };
          };
        });

      checkNodesWithValidateOutputsInfersLinuxSystem = isOk (blzrdLib.checkNodes {
        pkgs = linuxPkgs;
        validateOutputs = true;
        nodes = {
          nixosNode = {
            output = fakeDerivation;
            type = "nixos";
            user = "root";
          };
          darwinNode = {
            output = throw "must not force darwin output on linux pkgs";
            type = "darwin";
            user = "aly";
          };
        };
      });

      checkNodesWithValidateOutputsInfersDarwinSystem = isOk (blzrdLib.checkNodes {
        pkgs = darwinPkgs;
        validateOutputs = true;
        nodes = {
          nixosNode = {
            output = throw "must not force nixos output on darwin pkgs";
            type = "nixos";
            user = "root";
          };
          smNode = {
            output = throw "must not force system-manager output on darwin pkgs";
            type = "system-manager";
            user = "deploy";
          };
          darwinNode = {
            output = fakeDerivation;
            type = "darwin";
            user = "aly";
          };
        };
      });

      # Flake-parts module integration tests.
      moduleDefaultSkipsAllOutputs = let
        testFlake = mkTestFlake {
          nodes = {
            nixosNode = {
              output = throw "module default must not force nixos output";
              type = "nixos";
              user = "root";
            };
            darwinNode = {
              output = throw "module default must not force darwin output";
              type = "darwin";
              user = "aly";
            };
            smNode = {
              output = throw "module default must not force system-manager output";
              type = "system-manager";
              user = "deploy";
            };
          };
        };
      in
        isOk testFlake.checks.x86_64-linux.blzrd-nodes
        && isOk testFlake.checks.aarch64-darwin.blzrd-nodes;

      moduleDefaultRejectsBadMetadata = let
        testFlake = mkTestFlake {
          nodes.broken = {
            output = throw "must not force output";
            type = "nixos";
            user = "";
          };
        };
      in
        !isOk testFlake.checks.x86_64-linux.blzrd-nodes;

      moduleValidateOutputsSkipsCrossPlatform = let
        linuxFlake = mkTestFlake {
          checks.validateOutputs = true;
          nodes = {
            nixosNode = {
              output = fakeDerivation;
              type = "nixos";
              user = "root";
            };
            smNode = {
              output = fakeDerivation;
              type = "system-manager";
              user = "deploy";
            };
            darwinNode = {
              output = throw "module validateOutputs must skip darwin on linux";
              type = "darwin";
              user = "aly";
            };
          };
        };

        darwinFlake = mkTestFlake {
          checks.validateOutputs = true;
          nodes = {
            nixosNode = {
              output = throw "module validateOutputs must skip nixos on darwin";
              type = "nixos";
              user = "root";
            };
            smNode = {
              output = throw "module validateOutputs must skip system-manager on darwin";
              type = "system-manager";
              user = "deploy";
            };
            darwinNode = {
              output = fakeDerivation;
              type = "darwin";
              user = "aly";
            };
          };
        };

        badLinuxFlake = mkTestFlake {
          checks.validateOutputs = true;
          nodes.nixosNode = {
            output = "not-a-drv";
            type = "nixos";
            user = "root";
          };
        };

        badDarwinFlake = mkTestFlake {
          checks.validateOutputs = true;
          nodes.darwinNode = {
            output = "not-a-drv";
            type = "darwin";
            user = "aly";
          };
        };
      in
        isOk linuxFlake.checks.x86_64-linux.blzrd-nodes
        && isOk darwinFlake.checks.aarch64-darwin.blzrd-nodes
        && !isOk badLinuxFlake.checks.x86_64-linux.blzrd-nodes
        && !isOk badDarwinFlake.checks.aarch64-darwin.blzrd-nodes;

      moduleDisableCheckOmitsCheck = let
        testFlake = mkTestFlake {
          checks.enable = false;
          nodes.nixosNode = {
            output = fakeDerivation;
            type = "nixos";
            user = "root";
          };
        };
      in
        !(testFlake.checks.x86_64-linux ? blzrd-nodes);
    };

    failedTests = lib.attrNames (lib.filterAttrs (_: passed: !passed) tests);
  in {
    checks.blzrd-lib-tests =
      if failedTests == []
      then
        pkgs.runCommand "blzrd-lib-tests" {} ''
          touch "$out"
        ''
      else throw "blzrd-lib-tests failed: ${lib.concatStringsSep ", " failedTests}";
  };
}
