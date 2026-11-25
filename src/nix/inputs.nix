# Extracts the declared inputs of a flake.nix as JSON-able data.
file:
let
  flake = import file;
  norm =
    v:
    builtins.mapAttrs (
      n: x: if n == "inputs" then builtins.mapAttrs (_: norm) x else x
    ) v;
  declared = builtins.mapAttrs (_: norm) (flake.inputs or { });
  args = builtins.attrNames (
    removeAttrs (builtins.functionArgs flake.outputs) ([ "self" ] ++ builtins.attrNames declared)
  );
  required = builtins.filter (n: !(builtins.functionArgs flake.outputs).${n}) args;
in
declared
// builtins.listToAttrs (map (name: { inherit name; value = { }; }) required)
