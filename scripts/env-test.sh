#!/usr/bin/env bash
# The shell hook and project environments. Uses throw-away directories; needs
# the network.
set -u
PKG42=$(realpath "${1:-$HOME/goinfre/.pkg42-build/target/release/pkg}")
ID=pkg42-env-test-$$
W=$(mktemp -d)
export PKG42_CONFIG=$W/config PKG42_STATE=$W/state XDG_DATA_HOME=$W/data
export PKG42_ROOT=$HOME/sgoinfre/.$ID PKG42_CACHE=$HOME/goinfre/.$ID
# Never the real ~/.profile: sync writes the shims of this test into it.
export PKG42_LOGIN=$W/profile
export HOOK_PKG42=$PKG42 W; unset __PKG42_ENV XDG_DATA_DIRS CC
export PATH=/usr/local/bin:/usr/bin:/bin
fails=0
cleanup() { chmod -R u+w "$PKG42_ROOT" "$PKG42_CACHE" 2>/dev/null; rm -rf "$PKG42_ROOT" "$PKG42_CACHE" "$W"; }
trap cleanup EXIT
ok() { if "${@:2}" >"$W/out" 2>&1; then echo "ok    $1"; else echo "FAIL  $1"; sed 's/^/      /' "$W/out" | tail -12; fails=$((fails + 1)); fi; }
# in_zsh CODE: an interactive zsh with the hook; `p` is a prompt, t fails loudly
in_zsh() { (cd "$W" && zsh -fic 'pkg() { $HOOK_PKG42 "$@" }
eval "$($HOOK_PKG42 env zsh)"; p() { _pkg42_hook }; t() { eval "$1" || { print -r "not: $1"; exit 1 } }
'"$1"); }
in_bash() { (cd "$W" && bash --norc -c 'eval "$($HOOK_PKG42 env bash)"; p() { _pkg42_hook; }; t() { eval "$1" || { echo "not: $1"; exit 1; }; }
'"$1"); }

"$PKG42" init >/dev/null
ok "add" "$PKG42" add hello
echo "# profile"
ok "commands are found" in_zsh 't "hello"'
ok "new commands appear in an open shell" in_zsh 't "! whence cbonsai"; pkg add cbonsai; p; t "cbonsai -h"'
ok "a command that moved is found" in_zsh 't "! whence -p lolcat | grep state"; hash lolcat=/nonexistent; pkg add lolcat; p; t "lolcat --version"'
ok "removed commands go" in_zsh 't "whence cbonsai"; pkg remove cbonsai; p; t "! whence cbonsai"'
sed -i 's|# env.${system} = .*|env.${system} = { EDITOR = "it'"'"'s $HOME"; FOO = 1; };|' "$PKG42_CONFIG/flake.nix"
ok "variables of the flake" in_zsh 't "[[ -z \$FOO ]]"; pkg sync; p; t "[[ \$FOO = 1 ]]"; t "[[ \$EDITOR = it\\'"'"'s\\ \\\$HOME ]]"'
ok "... in bash" in_bash 't "[ \$FOO = 1 ]"; t hello'
ok "... can be changed by hand" in_zsh 'FOO=2; p; p; t "[[ \$FOO = 2 ]]"'
sed -i 's|FOO = 1;||' "$PKG42_CONFIG/flake.nix"
ok "... and go away" in_zsh 't "[[ \$FOO = 1 ]]"; pkg sync; p; t "[[ -z \${FOO+x} ]]"'
ok "the exit status survives" in_bash 'false; p; t "[ $? = 1 ]"'
ok "PATH does not grow" in_zsh 'a=$PATH; for i in 1 2 3; do p; done; t "[[ \$a = \$PATH ]]"; n=$(zsh -fic "eval \"\$(\$HOOK_PKG42 env zsh)\"; print -l \$path" | grep -cx "$W/state/bin"); t "[[ $n = 1 ]]"'
ok "a prompt takes less than 20 ms" in_zsh 'zmodload zsh/datetime; a=$EPOCHREALTIME; for i in {1..50}; do p; done; b=$(( (EPOCHREALTIME - a) * 20 )); print $b ms; t "(( $b < 20 ))"'

echo "# the shell moves into the view"
# on_tty SHELL LINE...: an interactive SHELL on a terminal, in an empty home;
# what it prints goes to $W/tty (the terminal echoes the input too).
mkdir -p "$W/home"; touch "$W/home/.zshrc"
# Line by line, as typed: a shell may read ahead what it has not run yet.
on_tty() { local sh=$1; shift; (cd "$W" && for l in "$@" exit; do sleep 1; printf '%s\n' "$l"; done | HOME=$W/home ZDOTDIR=$W/home script -qec "$sh" /dev/null | tr -d '\r' | sed 's/\x1b\[[?0-9;]*[a-zA-Z]//g' >"$W/tty"); }
# says WORD: the output has WORD on a line of its own
says() { grep -qax "$1" "$W/tty" || { echo "no '$1' in:"; cat -v "$W/tty"; return 1; }; }
silent() { ! grep -qax "$1" "$W/tty" || { echo "'$1' in:"; cat -v "$W/tty"; return 1; }; }
# x is set before the hook: a shell that was replaced has lost it.
probe='[ -d /nix/store ] && echo VIEW; echo L=$SHLVL; echo "X=$x"'
replaced() { says VIEW && says X= && says "$base"; }
stays() { silent VIEW && says X=kept; }
on_tty "zsh -fi" x=kept "$probe"; base=$(grep -ax 'L=[0-9]*' "$W/tty")
on_tty "zsh -fi" x=kept 'eval "$($HOOK_PKG42 env zsh)"' "$probe"
ok "zsh: replaced by itself in the view, same SHLVL" replaced
on_tty "bash --norc -i" x=kept "$probe"; base=$(grep -ax 'L=[0-9]*' "$W/tty")
on_tty "bash --norc -i" x=kept 'eval "$($HOOK_PKG42 env bash)"' "$probe"
ok "bash: replaced by itself in the view, same SHLVL" replaced
on_tty "bash --norc -il" 'eval "$($HOOK_PKG42 env bash)"' 'shopt -q login_shell && echo LOGIN'
ok "bash: a login shell stays one" says LOGIN
if type fish >/dev/null 2>&1; then
  on_tty "fish -N -i" "$HOOK_PKG42 env fish | source" 'test -d /nix/store; and echo VIEW'
  ok "fish: replaced by itself in the view" says VIEW
fi
on_tty "zsh -fi" x=kept 'eval "$(PKG42_ROOT=$W/nowhere $HOOK_PKG42 env zsh)"' "$probe"
ok "no view possible (no store): the shell stays" stays
on_tty "zsh -fi" x=kept 'eval "$(PKG42_NO_VIEW=1 $HOOK_PKG42 env zsh)"' "$probe"
ok "PKG42_NO_VIEW=1: the shell stays" stays
ok "not replaced without a terminal" sh -c "zsh -fic 'eval \"\$(\$HOOK_PKG42 env zsh)\"; [ -d /nix/store ] || echo ALIVE' </dev/null | grep -qx ALIVE"
ok "inside the view: not again" "$PKG42" shell -- bash -c "$(declare -f on_tty says silent stays); W=$W probe='$probe'"'
on_tty "zsh -fi" x=kept "eval \"\$(\$HOOK_PKG42 env zsh)\"" "$probe"; says VIEW && says X=kept'

echo "# completion"
ok "zsh: not completed as Solaris's pkg" sh -c "cd $W && zsh -fic 'autoload -Uz compinit; eval \"\$(\$HOOK_PKG42 env zsh)\"; compinit -u -D; _pkg42_hook; [[ \$_comps[pkg] != _pkg5 ]]'"
if ! "$PKG42" env bash | grep -q _pkg42_complete; then
  echo "  skipped: completion is disabled (complete::ENABLED)"
else
  mkdir -p "$PKG42_CACHE/index"; printf 'hello\nhello-wayland\nhtop\npython3Packages.requests\n' >"$PKG42_CACHE/index/nixos-26.05.names"
  ok "zsh: commands" in_zsh 'compadd() { local a=${@[-1]}; print -r -- "$* :: ${(P)a}" >>c1; }; words=(pkg re); CURRENT=2; _pkg42; t "grep -q remove c1"; t "grep -q reload c1"'
  ok "zsh: add" in_zsh 'compadd() { local a=${@[-1]}; print -r -- "$* :: ${(P)a}" >>c2; }; words=(pkg add hel); CURRENT=3; _pkg42; t "grep -q hello-wayland c2"; t "! grep -q htop c2"'
  ok "zsh: remove" in_zsh 'compadd() { local a=${@[-1]}; print -r -- "$* :: ${(P)a}" >>c3; }; words=(pkg remove ""); CURRENT=3; _pkg42; t "grep -q hello c3"; t "! grep -q wayland c3"'
  ok "zsh: no space after nixpkgs#" in_zsh 'compadd() { local a=${@[-1]}; print -r -- "$* :: ${(P)a}" >>c4; }; words=(pkg shell ""); CURRENT=3; _pkg42; t "grep -q -- \"-S  -a n :: nixpkgs#\" c4"'
  ok "zsh: registered at the first prompt" sh -c "cd $W && zsh -fic 'autoload -Uz compinit; eval \"\$(\$HOOK_PKG42 env zsh)\"; compinit -u -D; _pkg42_hook; [[ \$_comps[pkg] = _pkg42 ]]'"
  ok "bash" in_bash 'COMP_WORDS=(pkg add ht); COMP_CWORD=2; _pkg42_complete; t "[ \"${COMPREPLY[*]}\" = htop ]"'
  ok "fish" sh -c "type fish >/dev/null 2>&1 || exit 0; fish -N -c '$PKG42 env fish | source; complete -C \"pkg add hel\"' | grep -q hello-wayland"
  # Stub index, real package names below would not be in it.
  rm -rf "$PKG42_CACHE/index"
fi

echo "# projects"
mkdir -p "$W/proj/sub"; cat >"$W/proj/flake.nix" <<'N'
{ inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-26.05";
  outputs = { self, nixpkgs }: let pkgs = nixpkgs.legacyPackages.x86_64-linux; in {
    devShells.x86_64-linux.default = pkgs.mkShell {
      packages = [ pkgs.tree pkgs.pkg-config pkgs.zlib ];
      GREETING = "hi there";
      shellHook = ''echo "hook ran" >&2; export HOOKED="$PWD"; export PATH="$PWD/scripts:$PATH"'';
    };
  }; }
N
cp "$PKG42_CONFIG/flake.lock" "$W/proj/flake.lock"
ok "is not trusted at first" in_zsh 'cd proj 2>msg; p; t "grep -q \"pkg allow\" msg ../msg"; t "[[ -z \$GREETING ]]"'
ok "allow" in_zsh 'cd proj; pkg allow; p; t "[[ \$GREETING = \"hi there\" ]]"; t "tree --version"; t "[[ \$HOOKED = $W/proj ]]"; t "[[ \$path[(r)$W/proj/scripts] = $W/proj/scripts ]]"'
ok "packages on goinfre only" sh -c "ls -d $PKG42_CACHE/nix/store/*-tree-* && ! ls -d $PKG42_ROOT/nix/store/*-tree-*"
ok "loads on cd, also below" in_zsh 'cd proj/sub; t "[[ \$GREETING = \"hi there\" ]]"; t "whence -p tree | grep -q $PKG42_CACHE/env"'
ok "leaves without a trace" in_zsh 'a=$(env | sort | grep -v "^__PKG42\|^_=\|PWD="); cd proj; t "[[ -n \$GREETING ]]"; cd ..; b=$(env | sort | grep -v "^__PKG42\|^_=\|PWD="); diff <(print -r -- $a) <(print -r -- $b) || exit 1; t "! whence tree | grep -q env/"'
ok "its compiler and libraries" in_zsh 'cd proj; print "#include <zlib.h>\n#include <stdio.h>\nint main(void){puts(zlibVersion());return 0;}" >z.c; t "gcc z.c -o z \$(pkg-config --cflags --libs zlib)"; t "readelf -d z | grep -q /nix/store"'
ok "plain host tools stay the host's" in_zsh 'cd proj; t "[[ \$(whence -p ls) = /usr/bin/ls ]]"'
ok "develop" sh -c "cd $W/proj && $PKG42 develop -c sh -c 'tree --version && test \"\$GREETING\" = \"hi there\"'"
ok "in the view" in_zsh 'cd proj; t "pkg shell -c tree --version"'
ok "bash" in_bash 'cd proj; p; t "[ \"\$GREETING\" = \"hi there\" ]"; t "tree --version"; cd ..; p; t "[ -z \"\$GREETING\" ]"'
ok "gc, then loads again" in_zsh 'cd proj; pkg gc; p; t "tree --version"; t "[[ -n \$GREETING ]]"'
sed -i 's/hi there/changed/' "$W/proj/flake.nix"
ok "a changed flake is not trusted" in_zsh 'cd proj; t "[[ -z \$GREETING ]]"'
ok "allow again" in_zsh 'cd proj; pkg allow; p; t "[[ \$GREETING = changed ]]"'
ok "deny" in_zsh 'cd proj; pkg deny; p; t "[[ -z \$GREETING ]]"'
sed -i 's/pkgs.tree/pkgs.nonsense-package/' "$W/proj/flake.nix"
ok "a broken flake is reported once" in_zsh 'cd proj; pkg allow; p 2>e1; p 2>e2; t "grep -q nonsense e1"; t "! grep -q . e2"; t "hello"'
sed -i 's/pkgs.nonsense-package/pkgs.tree/' "$W/proj/flake.nix"
ok "reload" in_zsh 'cd proj; pkg allow; pkg reload; p; t "tree --version"'
echo "# direnv"
export DIRENV_CONFIG=$W/direnv
NIXDIR=$PKG42_STATE/bin
"$PKG42" add direnv >/dev/null 2>&1
ok "a nix command" test -L "$NIXDIR/nix" -a -L "$NIXDIR/direnv"
mkdir -p "$W/other"; echo 'use flake ../proj' >"$W/other/.envrc"
in_direnv() { (cd "$W/other" && PATH=$NIXDIR:$PATH direnv allow . && PATH=$NIXDIR:$PATH direnv exec . bash -c "$1"); }
ok "use flake" in_direnv 'test "$GREETING" = changed && tree --version'
ok "... of the default devShell" sh -c "cd $W/other && echo 'use flake ../proj#default' >.envrc && PATH=$NIXDIR:\$PATH direnv allow . && PATH=$NIXDIR:\$PATH direnv exec . sh -c 'test \"\$GREETING\" = changed'"
mkdir -p "$W/pkgonly"; cat >"$W/pkgonly/flake.nix" <<'N'
{ inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-26.05";
  outputs = { self, nixpkgs }: { packages.x86_64-linux.default = nixpkgs.legacyPackages.x86_64-linux.tree.overrideAttrs { PKGONLY = "yes"; }; }; }
N
cp "$W/proj/flake.lock" "$W/pkgonly/" 2>/dev/null
ok "... or else the build environment of the default package" sh -c "cd $W/pkgonly && echo 'use flake' >.envrc && PATH=$NIXDIR:\$PATH direnv allow . && PATH=$NIXDIR:\$PATH direnv exec . sh -c 'test \"\$PKGONLY\" = yes'"
ok "other nix commands say what this is" sh -c "$NIXDIR/nix build 2>&1 | grep -q print-dev-env && ! $NIXDIR/nix build 2>/dev/null"
if type fish >/dev/null 2>&1; then
    ok "fish" fish -N -c "$PKG42 env fish | source; cd $W/proj; _pkg42_hook; test \"\$GREETING\" = changed; and tree --version"
else
    ok "fish" "$PKG42" shell nixpkgs#fish -c fish -N -c "$PKG42 env fish | source; cd $W/proj; _pkg42_hook; test \"\$GREETING\" = changed; and tree --version"
fi
mv "$PKG42_ROOT" "$PKG42_ROOT.away"
ok "prompts do not need sgoinfre" in_zsh 'p; t "print fine"'
mv "$PKG42_ROOT.away" "$PKG42_ROOT"

echo; echo "$fails failure(s)"; exit $((fails > 0))
