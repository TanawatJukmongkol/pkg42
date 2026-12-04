#!/usr/bin/env bash
# Makes pkg42 install itself from its flake, or upgrade itself.
# The profile's input pkg42 follows this repository's GitHub remote (origin), so
# what is installed is what is pushed. Without a GitHub origin, or with
# PKG42_MIRROR set (tests), it is a bare mirror of this repository in home
# instead, holding this commit.
set -euo pipefail
cd "$(dirname "$0")/.."
config=${PKG42_CONFIG:-$HOME/.config/pkg42}
state=${PKG42_STATE:-$HOME/.local/share/pkg42}

git rev-parse -q --verify HEAD >/dev/null || { echo "commit something first" >&2; exit 1; }
origin=$(git remote get-url origin 2>/dev/null || true)
repo=$(printf '%s\n' "$origin" | sed -En 's#^(git@github\.com:|ssh://git@github\.com/|https://github\.com/)([^/]+/[^/]+)$#\2#p' | sed 's/\.git$//')
if [ -z "${PKG42_MIRROR:-}" ] && [ -n "$repo" ]; then
    url="github:$repo"
    git fetch -q origin 2>/dev/null || echo "note: could not fetch origin" >&2
    branch=$(git symbolic-ref -q --short refs/remotes/origin/HEAD 2>/dev/null || echo origin/main)
    if [ "$(git rev-parse HEAD)" != "$(git rev-parse -q --verify "$branch" || true)" ]; then
        echo "note: installing $branch from GitHub, not this checkout's HEAD; push to install your commits" >&2
    fi
else
    mirror=${PKG42_MIRROR:-${XDG_DATA_HOME:-$HOME/.local/share}/pkg42.git}
    [ -z "$(git status --porcelain)" ] || echo "note: installing the last commit, without your uncommitted changes" >&2
    [ -d "$mirror" ] || git init -q --bare -b main "$mirror"
    git push -q "$mirror" HEAD:refs/heads/main
    url="git+file://$mirror"
fi

pkg42=$state/bin/pkg42
if ! "$pkg42" --version >/dev/null 2>&1; then
    make -s
    pkg42=${CARGO_TARGET_DIR:-$HOME/goinfre/.pkg42-build/target}/release/pkg42
fi
if [ ! -e "$config/flake.nix" ]; then
    "$pkg42" init "$url"
    "$pkg42" sync
elif grep -q 'inputs.pkg42' "$config/flake.nix"; then
    # Point an older profile (home mirror) at where pkg42 comes from now.
    if ! grep -qF "inputs.pkg42.url = \"$url\";" "$config/flake.nix"; then
        sed -i "s#^\([[:space:]]*inputs\.pkg42\.url = \)\"git+file://[^\"]*\";#\1\"$url\";#" "$config/flake.nix"
    fi
    "$pkg42" update pkg42
    # Versions before 0.3.1 do not hand over to the new one.
    "$state/bin/pkg42" sync
else
    echo "$config/flake.nix has no input pkg42. Add this to it:" >&2
    echo "  inputs.pkg42.url = \"$url\";" >&2
    echo "  inputs.pkg42.inputs.nixpkgs.follows = \"nixpkgs\";" >&2
    echo "and, in packages:  inherit (inputs.pkg42.packages.\${system}) pkg42;" >&2
    exit 1
fi

# So that `pkg` works before the shell hook has run. Replaces only what is ours.
for name in pkg pkg42; do
    bin=${PKG42_BIN:-$HOME/.local/bin}/$name
    if [ -L "$bin" ] || [ ! -e "$bin" ] || "$bin" --version 2>/dev/null | grep -q '^pkg42 '; then
        mkdir -p "$(dirname "$bin")"
        ln -sfn "$state/bin/pkg42" "$bin"
    else
        echo "note: $bin is something else; not touching it" >&2
    fi
done
