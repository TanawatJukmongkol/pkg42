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

  # The `homeless` output (homeless-mgr's mkHome, or the same by hand): files
  # mounted read-only under / and in home, and which packages keep their
  # dotfiles in an overlay of their own. Its store paths become outputs, so that
  # they are realised and kept like packages.
  homeless =
    h:
    let
      fail = msg: throw "homeless: ${msg}";
      comps = p: builtins.filter builtins.isString (builtins.split "/" p);
      clean = p: builtins.all (c: c != "" && c != "." && c != "..") (comps p);
      starts = pre: s: builtins.substring 0 (builtins.stringLength pre) s == pre;
      tail = s: n: builtins.substring n (builtins.stringLength s) s;
      # Where the view has mounts of its own, or the host has many.
      denied = [ "nix" "home" "proc" "sys" "dev" "run" "tmp" "var" ];
      rootKey =
        k:
        if !(starts "/" k) || k == "/" || !(clean (tail k 1)) then
          fail "root.\"${k}\" must be a clean absolute path, such as \"/etc/foo.conf\""
        else if builtins.elem (builtins.head (comps (tail k 1))) denied then
          fail "root.\"${k}\": nothing can be put under /${builtins.head (comps (tail k 1))}"
        else
          k;
      # pkg42's own directories stay real, and so does whatever holds them.
      own = [ ".config/pkg42" ".local/share/pkg42" ];
      fileKey =
        k:
        if starts "/" k || !(clean k) then
          fail "files.\"${k}\" must be a clean path relative to home, such as \".config/nvim\""
        else if builtins.any (d: k == d || starts "${d}/" k || starts "${k}/" d) own then
          fail "files.\"${k}\": pkg42's own directories cannot be replaced"
        else
          k;
      content =
        where: v:
        let
          s =
            if builtins.isAttrs v && v ? text && !(v ? outPath) then
              builtins.toFile "homeless" v.text
            else if builtins.isPath v || builtins.isString v || (builtins.isAttrs v && v ? outPath) then
              "${v}"
            else
              fail "${where} must be a path, a package, a store path or { text = ...; }";
        in
        if starts "/nix/store/" (discard s) then
          discard s
        else
          fail "${where} is not in the store: ${discard s}";
      entries =
        what: key: set:
        builtins.listToAttrs (
          map (k: {
            name = key k;
            value = content "${what}.\"${k}\"" set.${k};
          }) (builtins.attrNames set)
        );
      names =
        what: v:
        if builtins.isList v && builtins.all builtins.isString v then
          v
        else
          fail "${what} must be a list of package names";
      root = entries "root" rootKey (h.root or { });
      files = entries "files" fileKey (h.files or { });
      r = h.redirect or "all";
      redirect =
        if r == "all" then
          { all = true; only = [ ]; except = names "except" (h.except or [ ]); }
        else
          { all = false; only = names "redirect" r; except = [ ]; };
      # /nix/store/<hash>-<name>, of a path that may be inside one.
      top = p: "/nix/store/${builtins.head (comps (tail p 11))}";
      paths = builtins.attrNames (
        builtins.listToAttrs (
          map (p: { name = top p; value = null; }) (builtins.attrValues root ++ builtins.attrValues files)
        )
      );
      outputs = builtins.listToAttrs (
        builtins.genList (i: { name = "p${toString i}"; value = builtins.elemAt paths i; }) (
          builtins.length paths
        )
      );
    in
    if !(builtins.isAttrs h) then
      fail "homeless.<system> must be an attribute set, such as homeless-mgr's mkHome { ... }"
    else
      {
        attr = "homeless";
        name = "homeless";
        drvPath = "";
        inherit outputs;
        install = builtins.attrNames outputs;
        main = "";
        homeless = { inherit root files redirect; };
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
      home = flake.outputs.homeless.${system} or null;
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
    ++ (if home == null then [ ] else [ (homeless home) ])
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
