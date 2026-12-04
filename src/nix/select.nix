# Selects installables out of a flake and describes them as plain data.
let
  discard = builtins.unsafeDiscardStringContext;
  isDrv = v: builtins.isAttrs v && (v.type or null) == "derivation";
  lookup =
    path: set:
    if path == [ ] then
      { found = true; value = set; }
    else if builtins.isAttrs set && set ? ${builtins.head path} then
      lookup (builtins.tail path) set.${builtins.head path}
    else
      { found = false; };
  describe =
    attr: d:
    if !(isDrv d) then
      throw "'${attr}' is not a package"
    else
      {
        inherit attr;
        name = d.name;
        drvPath = discard d.drvPath;
        outputs = builtins.listToAttrs (
          map (o: { name = o; value = discard d.${o}.outPath; }) (d.outputs or [ "out" ])
        );
        install = d.meta.outputsToInstall or [ (d.outputName or "out") ];
        main = d.meta.mainProgram or d.pname or (builtins.parseDrvName d.name).name;
      };
in
{
  # One attribute, tried under the usual flake output prefixes.
  one =
    flake: system: path:
    let
      attr = builtins.concatStringsSep "." path;
      full = if path == [ ] then [ "default" ] else path;
      hits = builtins.filter (r: r.found) (
        map (p: lookup (p ++ full) flake.outputs) [
          [ "packages" system ]
          [ "legacyPackages" system ]
          [ ]
        ]
      );
    in
    if hits == [ ] then
      throw "flake does not provide '${attr}' for ${system}"
    else
      [ (describe attr (builtins.head hits).value) ];

  # Everything under packages.<system>, the profile, and loader.<system>, the
  # libraries for programs that were not built by Nix. drivers.<system> is what
  # appears in /run/opengl-driver, if anything uses OpenGL, Vulkan or OpenCL;
  # drivers32.<system> appears in /run/opengl-driver-32, if anything 32-bit does.
  # env.<system> are variables for shells. gc = { auto; keep; } makes every
  # sync collect garbage, keeping that many generations.
  all =
    flake: system:
    let
      ps = flake.outputs.packages.${system} or { };
      ls = flake.outputs.loader.${system} or [ ];
      vars = flake.outputs.env.${system} or { };
      gc = flake.outputs.gc or null;
      keep = gc.keep or 3;
      mesa = flake.inputs.nixpkgs.legacyPackages.${system}.mesa or null;
      ds = flake.outputs.drivers.${system} or (if mesa == null then [ ] else [ mesa ]);
      # With the default drivers, Mesa's OpenCL (rusticl): etc/OpenCL/vendors, as
      # Nix's ocl-icd reads it. Nearly 1 GiB, so only for programs that use OpenCL.
      cls =
        if flake.outputs ? drivers || mesa == null || !(mesa ? opencl) then [ ] else [ mesa.opencl ];
      mesa32 =
        if system == "x86_64-linux" then
          flake.inputs.nixpkgs.legacyPackages.${system}.pkgsi686Linux.mesa or null
        else
          null;
      ds32 = flake.outputs.drivers32.${system} or (if mesa32 == null then [ ] else [ mesa32 ]);
      out = d: { install = [ (d.outputName or "out") ]; };
    in
    map (n: describe n ps.${n}) (builtins.attrNames ps)
    ++ map (d: describe "loader" d // out d // { loader = true; }) ls
    ++ map (d: describe "drivers" d // out d // { driver = true; }) ds
    ++ map (d: describe "drivers" d // out d // { driver = true; opencl = true; }) cls
    ++ map (d: describe "drivers32" d // out d // { driver32 = true; }) ds32
    ++ (
      if gc == null then
        [ ]
      else if !(builtins.isBool (gc.auto or false)) then
        throw "gc.auto must be true or false"
      else if !(builtins.isInt keep) || keep < 1 then
        throw "gc.keep must be a whole number of generations, at least 1"
      else
        [
          {
            attr = "gc";
            name = "gc";
            drvPath = "";
            outputs = { };
            install = [ ];
            main = "";
            gc = {
              auto = gc.auto or false;
              inherit keep;
            };
          }
        ]
    )
    ++ (
      if vars == { } then
        [ ]
      else
        [
          {
            attr = "env";
            name = "env";
            drvPath = "";
            outputs = { };
            install = [ ];
            main = "";
            vars = builtins.mapAttrs (_: v: discard (toString v)) vars;
          }
        ]
    );
}
