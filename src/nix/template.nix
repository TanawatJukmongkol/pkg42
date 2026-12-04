{
  description = "pkg42 profile";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-26.05";
  # pkg42 itself; `pkg update pkg42` upgrades it. # @self
  inputs.pkg42.url = "@url@"; # @self
  inputs.pkg42.inputs.nixpkgs.follows = "nixpkgs"; # @self

  outputs =
    { self, nixpkgs, ... }@inputs:
    let
      system = "x86_64-linux";
      pkgs = nixpkgs.legacyPackages.${system};
      # For unfree packages use instead:
      # pkgs = import nixpkgs { inherit system; config.allowUnfree = true; };

      # `pkg add` and `pkg remove` edit this list; nothing else is generated.
      names = builtins.fromJSON (builtins.readFile ./packages.json);
      managed = builtins.listToAttrs (
        map (name: {
          inherit name;
          value = nixpkgs.lib.attrByPath (nixpkgs.lib.splitString "." name)
            (throw "nixpkgs has no package '${name}'") pkgs;
        }) names
      );
    in
    {
      # Every package here is installed by `pkg sync`.
      packages.${system} = managed // {
        inherit (inputs.pkg42.packages.${system}) pkg42; # @self
        # Your own derivations go here and are built locally without root:
        # hi = pkgs.writeShellScriptBin "hi" "echo hello from pkg42";
      };

      # Libraries for programs that were not built by Nix and need something the
      # host lacks, such as a newer glibc. An empty list turns this off.
      loader.${system} = map nixpkgs.lib.getLib (
        with pkgs;
        [ glibc stdenv.cc.cc zlib zstd bzip2 xz openssl curl libxml2 expat ]
        ++ [ attr acl util-linux libsodium libssh libffi ncurses ]
      );

      # Variables for your shells; `pkg env` keeps them up to date.
      # env.${system} = { EDITOR = "nvim"; };

      # Collect garbage after every sync (add, remove, update), keeping the
      # newest `keep` generations; `keep` is also what `pkg gc` keeps.
      # gc = { auto = true; keep = 3; };

      # What programs find in /run/opengl-driver, if a package uses OpenGL,
      # Vulkan or OpenCL. This is the default.
      # drivers.${system} = [ pkgs.mesa pkgs.mesa.opencl ];
      # The same for 32-bit programs such as Steam's, in /run/opengl-driver-32.
      # drivers32.${system} = [ pkgs.pkgsi686Linux.mesa ];
    };
}
