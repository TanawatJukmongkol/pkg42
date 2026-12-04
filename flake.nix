{
  description = "Rootless, flake-based package manager for 42 workstations";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-26.05";

  outputs =
    { self, nixpkgs }:
    let
      system = "x86_64-linux";
      pkgs = nixpkgs.legacyPackages.${system};
      inherit (pkgs) lib;
      manifest = (lib.importTOML ./Cargo.toml).package;
    in
    {
      # For `use flake` (direnv) and `pkg develop`. Without it they would take
      # the package's build environment, whose RUSTFLAGS are for that build only.
      devShells.${system}.default = pkgs.mkShell {
        packages = with pkgs; [ cargo rustc clippy rustfmt rust-analyzer ];
        # `pkg` here is the one built from this checkout (`make` or `cargo
        # build --release`), not the installed one. Same target as the Makefile:
        # build output stays on goinfre.
        shellHook = ''
          export CARGO_TARGET_DIR=''${CARGO_TARGET_DIR:-$HOME/goinfre/.pkg42-build/target}
          export PATH=$CARGO_TARGET_DIR/release:$PATH
        '';
      };

      packages.${system} = rec {
        default = pkg42;

        # Static, because pkg42 has to start before there is a /nix.
        pkg42 = pkgs.rustPlatform.buildRustPackage {
          pname = manifest.name;
          inherit (manifest) version;
          # Only what matters, so that editing the README does not rebuild it.
          src = lib.fileset.toSource {
            root = ./.;
            fileset = lib.fileset.unions [
              ./Cargo.toml
              ./Cargo.lock
              ./build.rs
              ./loader
              ./src
              ./vendor
            ];
          };
          cargoLock = {
            lockFile = ./Cargo.lock;
            # From git.snix.dev; changes with `rev` in Cargo.toml.
            outputHashes."nix-compat-0.1.0" = "sha256-fCs4pe+/3YmfIXPB+On/YwJF7Y/OeaprMEMG5+Ut5hg=";
          };
          nativeBuildInputs = [ pkgs.nukeReferences ];
          # Not buildInputs: build scripts are dynamic.
          env.RUSTFLAGS = "-C target-feature=+crt-static -L native=${pkgs.glibc.static}/lib";
          # The tests look at the host.
          doCheck = false;
          # Nothing at run time: the copy in home must work on its own.
          stripAllList = [ "bin" ];
          postFixup = ''
            shell=$(grep -o '/nix/store/[^"]*-busybox-[^"]*' src/realise.rs)
            nuke-refs -e "$shell" $out/bin/pkg
            grep -qaF "$shell" $out/bin/pkg
            if readelf -l $out/bin/pkg | grep -q INTERP; then
              echo "pkg42 is not static"
              exit 1
            fi
          '';
          meta = {
            inherit (manifest) description;
            license = lib.licenses.gpl3Only;
            platforms = [ system ];
            mainProgram = "pkg";
          };
        };
      };
    };
}
