# The environment of a flake's devShell, as a derivation that writes it down.
let
  discard = builtins.unsafeDiscardStringContext;
  script = builtins.toFile "get-env.sh" ''
    if [ -e "''${NIX_ATTRS_SH_FILE-}" ]; then . "$NIX_ATTRS_SH_FILE"; fi
    source "$stdenv/setup"
    export shellHook="''${shellHook-}"
    env -0 > "$out"
  '';
  unwanted = [
    "allowedReferences"
    "allowedRequisites"
    "disallowedReferences"
    "disallowedRequisites"
    "outputChecks"
    "outputHash"
    "outputHashAlgo"
    "outputHashMode"
    "__contentAddressed"
  ];
in
flake: system:
let
  d = flake.outputs.devShells.${system}.default or flake.outputs.devShell.${system} or null;
  env = derivation (
    removeAttrs d.drvAttrs unwanted
    // {
      name = "${d.name}-env";
      outputs = [ "out" ];
      args = [ script ];
    }
  );
in
if d == null then
  null
else
  {
    out = discard env.outPath;
    drvPath = discard env.drvPath;
    # Plain tools that every Linux has; the host's do.
    common = map (p: discard p.outPath) (d.stdenv.initialPath or [ ]);
  }
