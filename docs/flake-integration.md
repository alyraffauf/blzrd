# Flake integration

blzrd exposes two ways to validate a `blzrd.nodes` definition through
`nix flake check`:

- a flake-parts module that wires the check automatically;
- a reusable Nix library for flakes that want to wire the check themselves.

Validation happens during Nix evaluation. It does not build system closures,
connect to nodes, or deploy anything.

## Flake-parts module

Import `inputs.blzrd.flakeModule` and define `blzrd.nodes` in the flake-parts
configuration:

```nix
{
  inputs.blzrd.url = "github:alyraffauf/blzrd";

  outputs = inputs @ { self, flake-parts, ... }:
    flake-parts.lib.mkFlake { inherit inputs; } {
      imports = [ inputs.blzrd.flakeModule ];

      blzrd.nodes = {
        server = {
          output = self.nixosConfigurations.server.config.system.build.toplevel;
          user = "root";
          type = "nixos";
        };
      };
    };
}
```

The module exposes `blzrd.nodes` as a flake output and adds
`checks.<system>.blzrd-nodes`. The public node output stays lazy, so listing
nodes or reading deployment metadata does not evaluate their system
derivations. By default, the check validates node metadata (`user`, `hostname`,
`type`, and presence of `output`) without forcing system derivations or their
module assertion closures. To also verify that matching-platform node outputs
evaluate to derivations (skipping `darwin` nodes on `*-linux` and
`nixos`/`system-manager` nodes on `*-darwin`):

```nix
blzrd.checks.validateOutputs = true;
```

To disable the check altogether:

```nix
blzrd.checks.enable = false;
```

## Library API

Flakes that do not use flake-parts can use `inputs.blzrd.lib` directly:

```nix
{
  inputs = {
    blzrd.url = "github:alyraffauf/blzrd";
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
  };

  outputs = { self, blzrd, nixpkgs, ... }:
    let
      systems = [ "x86_64-linux" "aarch64-linux" ];
      nodes = {
        server = {
          output = self.nixosConfigurations.server.config.system.build.toplevel;
          user = "root";
          type = "nixos";
        };
      };

      forAllSystems = nixpkgs.lib.genAttrs systems;
    in {
      blzrd.nodes = nodes;

      checks = forAllSystems (system: {
        blzrd-nodes = blzrd.lib.checkNodes {
          pkgs = nixpkgs.legacyPackages.${system};
          inherit nodes;
        };
      });
    };
}
```

The library provides five functions:

- `validateNodes nodes` returns a list of validation error strings, including
  checking that every node's `output` evaluates to a derivation.
- `validateNodesWith { system ? null, validateOutputs ? true } nodes` validates
  `nodes` with optional output evaluation (`validateOutputs`) and platform
  filtering (`system`). When `validateOutputs` is `true`, `darwin` outputs are
  skipped on `*-linux` systems and `nixos`/`system-manager` outputs are skipped
  on `*-darwin` systems.
- `assertValidNodes nodes` returns `nodes` or throws with all validation errors.
- `assertValidNodesWith options nodes` asserts validity using `validateNodesWith`.
- `checkNodes { pkgs, nodes, system ? pkgs.stdenv.hostPlatform.system, validateOutputs ? false }`
  returns a derivation suitable for `checks.<system>.<name>`. By default it
  validates node metadata and `output` presence without forcing derivations; set
  `validateOutputs = true` to also validate matching-platform derivation outputs.

Each node must provide a derivation-valued `output` and a non-empty `user`.
`hostname` is optional and may be null; `type` is optional and may be null,
`"nixos"`, `"darwin"`, or `"system-manager"`. System-manager nodes must set
their type explicitly and use the derivation returned by `makeSystemConfig`
as their output. They support `switch` only.
