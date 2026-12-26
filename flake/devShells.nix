_: {
  perSystem = {
    config,
    lib,
    pkgs,
    ...
  }: {
    devShells.default = pkgs.mkShell {
      env.RUST_SRC_PATH = "${pkgs.rustPlatform.rustLibSrc}";

      shellHook = ''
        # Resolve profile symlinks and put the optional mbx shim before pinned Cargo.
        if mbxBin=$(type -P mbx) && mbxBin=$(${pkgs.coreutils}/bin/realpath "$mbxBin"); then
          mbxShim="''${mbxBin%/bin/mbx}/libexec/mbx"
          if [[ -f "$mbxShim/cargo" && -x "$mbxShim/cargo" ]]; then
            # Move an inherited entry to the front on shell reentry.
            mbxPath=":$PATH:"
            while [[ "$mbxPath" == *":$mbxShim:"* ]]; do
              mbxPath=''${mbxPath/":$mbxShim:"/:}
            done
            export PATH="$mbxShim''${mbxPath%:}"
          fi
        fi
        unset mbxBin mbxShim mbxPath
      '';

      packages = with pkgs;
        [
          cargo
          clippy
          nixd
          rust-analyzer
          rustc
          rustfmt
        ]
        ++ lib.attrValues config.treefmt.build.programs;
    };
  };
}
