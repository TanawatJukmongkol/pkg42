# Turns a resolved lock graph into flake outputs.
# `nodes` maps lock node keys to { sourceInfo, dir, flake, inputs }, where an
# input is either a node key (string) or a follows path from the root (list).
{ nodes, root }:
let
  follow =
    path: builtins.foldl' (key: name: resolve nodes.${key}.inputs.${name}) root path;
  resolve = spec: if builtins.isList spec then follow spec else spec;

  result = builtins.mapAttrs (
    _: node:
    let
      outPath = node.sourceInfo.outPath + (if node.dir == "" then "" else "/" + node.dir);
      inputs = builtins.mapAttrs (_: spec: result.${resolve spec}) node.inputs;
      flake = import (outPath + "/flake.nix");
      outputs = flake.outputs (inputs // { self = self; });
      self =
        outputs
        // node.sourceInfo
        // {
          inherit outPath inputs outputs;
          inherit (node) sourceInfo;
          _type = "flake";
        };
    in
    if node.flake then self else node.sourceInfo // { inherit (node) sourceInfo; }
  ) nodes;
in
result.${root}
