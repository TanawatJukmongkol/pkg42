#!/usr/bin/env bash
# pkg42 installing, upgrading and repairing itself. Uses throw-away directories;
# needs the network and a few minutes. Tests the last commit.
set -u
cd "$(dirname "$0")/.."
ID=pkg42-self-test-$$
W=$(mktemp -d)
export PKG42_CONFIG=$W/config PKG42_STATE=$W/state XDG_DATA_HOME=$W/data PKG42_MIRROR=$W/pkg42.git
export PKG42_BIN=$W/bin
export PKG42_ROOT=$HOME/sgoinfre/.$ID PKG42_CACHE=$HOME/goinfre/.$ID
# Never the real ~/.profile: sync writes the shims of this test into it.
export PKG42_LOGIN=$W/profile
P=$PKG42_STATE/bin/pkg
fails=0
wipe() { chmod -R u+w "$@" 2>/dev/null; rm -rf "$@"; }
cleanup() { wipe "$PKG42_ROOT" "$PKG42_CACHE" "$W"; }
trap cleanup EXIT
ok() { if "${@:2}" >"$W/out" 2>&1; then echo "ok    $1"; else echo "FAIL  $1"; sed 's/^/      /' "$W/out" | tail -8; fails=$((fails + 1)); fi; }
quiet() { ! grep -q "^building\|will be built" "$W/log"; }

git clone -q . "$W/src"; cd "$W/src"
git config user.name t; git config user.email t@example.org
export CARGO_TARGET_DIR=$HOME/goinfre/.pkg42-build/target
echo "# install"
ok "make install" make install
ok "runs from home" "$P" --version
ok "is linked" sh -c "[ \$(readlink $W/bin/pkg) = $P ] && $W/bin/pkg --version && [ ! -e $W/bin/pkg42 ] && [ ! -e $PKG42_STATE/bin/pkg42 ]"
ok "is static" sh -c "file -L $P | grep -q static"
ok "knows itself" sh -c "$P doctor | grep 'pkg42 itself: .*-pkg42-'"
ok "needs nothing in the store" sh -c "grep -o '\"references\":\\[\\]' $PKG42_STATE/self/*.json"
ok "add" "$P" add hello
ok "shims use the copy in home" sh -c "[ \$(readlink $PKG42_STATE/bin/hello) = $P ] && $PKG42_STATE/bin/hello"
ok "pkg in the view" "$P" shell -c bash -c '[ "$(type -p pkg)" = /usr/local/bin/pkg ] && pkg list | grep -x "pkg42.*"'
ok "add from the view" "$P" shell -c pkg add sl
ok "shims still use the copy" sh -c "[ \$(readlink $PKG42_STATE/bin/sl) = $P ]"
ok "nothing to do again" sh -c "make install 2>&1 | tee $W/log"
ok "... and nothing was built" quiet
ok "FHS layer has no state" sh -c "! ls $PKG42_STATE/bin | grep -q '^\\.'"
ok "home usage below 25 MiB" sh -c "[ \$(du -sm $W/config $W/state $W/pkg42.git | awk '{s+=\$1} END {print s}') -lt 25 ]"

ok "the compiler is on goinfre" sh -c "ls $PKG42_CACHE/nix/store | grep rustc"
ok "... and not on sgoinfre" sh -c "! ls $PKG42_ROOT/nix/store | grep -E 'rustc|cargo|crate-|vendor|busybox|-gcc-15.*[0-9]\$'"
ok "sgoinfre below 500 MiB" sh -c "[ \$(du -sm $PKG42_ROOT | cut -f1) -lt 500 ]"
ok "gc empties goinfre" sh -c "$P gc && ! ls $PKG42_CACHE/nix/store 2>/dev/null | grep . && $PKG42_STATE/bin/hello"

echo "# wipes"
wipe "$PKG42_ROOT"
ok "sgoinfre wiped: sync" sh -c "$P sync 2>&1 | tee $W/log"
ok "... without building" quiet
ok "hello" "$PKG42_STATE/bin/hello"
wipe "$PKG42_ROOT" "$PKG42_CACHE"
ok "another workstation, after a wipe: sync" sh -c "$P sync 2>&1 | tee $W/log; $PKG42_STATE/bin/hello"
ok "... without building" quiet
wipe "$PKG42_ROOT"; f=$(ls -d "$PKG42_STATE"/self/*/bin/pkg); cp "$f" "$W/good"
chmod u+w "$(dirname "$f")" "$f"; cp "$W/good" "$W/bad"; printf x | dd of="$f" bs=1 seek=$(($(stat -c %s "$f") - 1)) conv=notrunc 2>/dev/null
ok "a damaged copy is not put into the store" sh -c "$P sync 2>&1 | tee $W/log; grep -q 'building pkg42' $W/log"

echo "# upgrade"
sed -i '0,/^version = .*/s//version = "0.0.99"/' Cargo.toml; sed -i '/^name = "pkg42"/{n;s/".*"/"0.0.99"/}' Cargo.lock
sed -i 's/ ls = flake.outputs.loader.*/ ls = [ ];/' src/nix/select.nix
git commit -qam "test version"
old=$("$P" --version)
ok "make install" make install
ok "new version" sh -c "$P --version | grep 0.0.99"
ok "one copy in home" sh -c "[ \$(ls -d $PKG42_STATE/self/*/ | wc -l) = 1 ]"
ok "shims still work" "$PKG42_STATE/bin/hello"
ok "rollback" "$P" rollback
ok "old version" sh -c "[ '$old' = \"\$($P --version)\" ]"
"$P" sync >/dev/null 2>&1 & pid=$!; sleep .4; kill -9 $pid; wait $pid 2>/dev/null
ok "survives a kill" "$P" sync
ok "update" "$P" update pkg42
ok "new version again" sh -c "$P --version | grep 0.0.99"
ok "an upgrade is the new version's work" sh -c "tr -d ' \n' <$PKG42_STATE/generations/\$(cat $PKG42_STATE/current)/manifest.json | grep '\"loader\":\[\]'"
ok "doctor" "$P" doctor

echo; echo "$fails failure(s)"; exit $((fails > 0))
