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

built=${CARGO_TARGET_DIR:-$HOME/goinfre/.pkg42-build/target}/release/pkg
pkg=$state/bin/pkg
# Before 0.6.4 the command was pkg42.
[ -L "$state/bin/pkg42" ] && "$state/bin/pkg42" --version >/dev/null 2>&1 && pkg=$state/bin/pkg42
if ! "$pkg" --version >/dev/null 2>&1; then
    make -s
    pkg=$built
fi
# tack (a dendritic-layout profile's own input manager) owns the input URLs
# in .tack/pins.toml instead of flake.nix; `pkg update` has nothing to lock
# there, so the refresh goes through tack instead.
tack_pins=$config/.tack/pins.toml
configured=false
grep -q 'inputs.pkg42' "$config/flake.nix" 2>/dev/null && configured=true
[ -f "$tack_pins" ] && grep -q '^\[inputs\.pkg42\]' "$tack_pins" && configured=true

# Versions before 0.3.1 do not hand over to the new one, and versions before
# 0.6.4 cannot (they look for bin/pkg42): a pkg built here finishes.
resync() {
    case $(readlink "$state/bin/pkg" 2>/dev/null) in
    ../self/*) "$state/bin/pkg" sync ;;
    *) [ -x "$built" ] || make -s; "$built" sync ;;
    esac
}

if [ ! -e "$config/flake.nix" ]; then
    "$pkg" init "$url"
    "$pkg" sync
elif [ "$configured" = true ] && [ -f "$tack_pins" ]; then
    # Point an older profile at where pkg42 comes from now ("gh:" and
    # "github:" are the same to tack, via its [shorturls] table).
    case $url in
    github:*) alt="gh:${url#github:}" ;;
    *) alt=$url ;;
    esac
    if ! grep -qF "url = \"$url\"" "$tack_pins" && ! grep -qF "url = \"$alt\"" "$tack_pins"; then
        sed -i "/^\[inputs\.pkg42\]/,/^\[/ s#^url *= *\"[^\"]*\"#url = \"$url\"#" "$tack_pins"
    fi
    tack update pkg42
    resync
elif [ "$configured" = true ]; then
    # Point an older profile (home mirror) at where pkg42 comes from now.
    if ! grep -qF "inputs.pkg42.url = \"$url\";" "$config/flake.nix"; then
        sed -i "s#^\([[:space:]]*inputs\.pkg42\.url = \)\"git+file://[^\"]*\";#\1\"$url\";#" "$config/flake.nix"
    fi
    "$pkg" update pkg42
    resync
elif [ -d "$config/.tack" ]; then
    echo "$tack_pins has no [inputs.pkg42]. Add this to it:" >&2
    echo "  [inputs.pkg42]" >&2
    echo "  url = \"$url\"" >&2
    echo "and, in a module's packages output:  inherit (inputs.pkg42.packages.\${system}) pkg42;" >&2
    exit 1
else
    echo "$config/flake.nix has no input pkg42. Add this to it:" >&2
    echo "  inputs.pkg42.url = \"$url\";" >&2
    echo "  inputs.pkg42.inputs.nixpkgs.follows = \"nixpkgs\";" >&2
    echo "and, in packages:  inherit (inputs.pkg42.packages.\${system}) pkg42;" >&2
    exit 1
fi

# So that `pkg` works before the shell hook has run. Replaces only what is ours.
ours() { [ ! -e "$1" ] || [ -L "$1" ] || "$1" --version 2>/dev/null | grep -Eq '^pkg(42)? '; }
bins=${PKG42_BIN:-$HOME/.local/bin}
if ours "$bins/pkg"; then
    mkdir -p "$bins"
    ln -sfn "$state/bin/pkg" "$bins/pkg"
else
    echo "note: $bins/pkg is something else; not touching it" >&2
fi
# The old name goes, if it is our link and the new copy has taken over.
case $(readlink "$state/bin/pkg" 2>/dev/null) in
../self/*)
    case $(readlink "$bins/pkg42" 2>/dev/null) in
    "$state"/bin/*) rm -f "$bins/pkg42" ;;
    esac
    ;;
*) ours "$bins/pkg42" && ln -sfn "$state/bin/pkg42" "$bins/pkg42"; echo "note: still the pkg42 from before the rename: push, then make install again" >&2 ;;
esac
