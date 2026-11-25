#!/usr/bin/env bash
# Makes pkg42 install itself from its flake, or upgrade itself to this commit.
# The flake is a bare mirror of this repository in home, because home follows
# you to other workstations and goinfre does not.
set -euo pipefail
cd "$(dirname "$0")/.."
mirror=${PKG42_MIRROR:-${XDG_DATA_HOME:-$HOME/.local/share}/pkg42.git}
config=${PKG42_CONFIG:-$HOME/.config/pkg42}
state=${PKG42_STATE:-$HOME/.local/share/pkg42}

git rev-parse -q --verify HEAD >/dev/null || { echo "commit something first" >&2; exit 1; }
[ -z "$(git status --porcelain)" ] || echo "note: installing the last commit, without your uncommitted changes" >&2
[ -d "$mirror" ] || git init -q --bare -b main "$mirror"
git push -q "$mirror" HEAD:refs/heads/main

pkg42=$state/bin/pkg42
if ! "$pkg42" --version >/dev/null 2>&1; then
    make -s
    pkg42=${CARGO_TARGET_DIR:-$HOME/goinfre/.pkg42-build/target}/release/pkg42
fi
if [ ! -e "$config/flake.nix" ]; then
    "$pkg42" init "git+file://$mirror"
    "$pkg42" sync
elif grep -q 'inputs.pkg42' "$config/flake.nix"; then
    "$pkg42" update pkg42
    # Versions before 0.3.1 do not hand over to the new one.
    "$state/bin/pkg42" sync
else
    echo "$config/flake.nix has no input pkg42. Add this to it:" >&2
    echo "  inputs.pkg42.url = \"git+file://$mirror\";" >&2
    echo "  inputs.pkg42.inputs.nixpkgs.follows = \"nixpkgs\";" >&2
    echo "and, in packages:  inherit (inputs.pkg42.packages.\${system}) pkg42;" >&2
    exit 1
fi

# So that `pkg42` works before the shell hook has run. Replaces only what is ours.
bin=${PKG42_BIN:-$HOME/.local/bin}/pkg42
if [ -L "$bin" ] || [ ! -e "$bin" ] || "$bin" --version 2>/dev/null | grep -q '^pkg42 '; then
    mkdir -p "$(dirname "$bin")"
    ln -sfn "$state/bin/pkg42" "$bin"
else
    echo "note: $bin is something else; not touching it" >&2
fi
