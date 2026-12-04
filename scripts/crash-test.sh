#!/usr/bin/env bash
# Kills pkg42 with SIGKILL at awkward moments (42 sessions end that way) and
# checks that it recovers. Uses throw-away directories; needs the network.
set -u
PKG42=$(realpath "${1:-$HOME/goinfre/.pkg42-build/target/release/pkg}")
ID=pkg42-crash-test-$$
W=$(mktemp -d)
export PKG42_CONFIG=$W/config PKG42_STATE=$W/state XDG_DATA_HOME=$W/data
export PKG42_ROOT=$HOME/sgoinfre/.$ID PKG42_CACHE=$HOME/goinfre/.$ID
# Never the real ~/.profile: sync writes the shims of this test into it.
export PKG42_LOGIN=$W/profile
fails=0
cleanup() { chmod -R u+w "$PKG42_ROOT" "$PKG42_CACHE" 2>/dev/null; rm -rf "$PKG42_ROOT" "$PKG42_CACHE" "$W"; }
trap cleanup EXIT
ok() { if "${@:2}" >"$W/out" 2>&1; then echo "ok    $1"; else echo "FAIL  $1"; sed 's/^/      /' "$W/out" | tail -5; fails=$((fails + 1)); fi; }
scratch() { find "$PKG42_CACHE"/{sources,build} -maxdepth 1 -name '.tmp-*' 2>/dev/null; }
no_scratch() { test -z "$(scratch)" || { scratch; return 1; }; }
no_orphans() { for _ in 1 2 3 4 5 6; do pgrep -f "$ID|sleep 8.4213" >/dev/null || return 0; sleep .5; done; pgrep -af "$ID"; return 1; }
# kill_when CONDITION COMMAND...: kills COMMAND's process once CONDITION holds
kill_when() {
    local cond=$1 pid; shift
    "$@" >"$W/log" 2>&1 & pid=$!
    for _ in $(seq 6000); do
        if eval "$cond"; then kill -9 $pid; wait $pid 2>/dev/null; echo "      killed when: $cond"; return; fi
        kill -0 $pid 2>/dev/null || { wait $pid; echo "      FINISHED before: $cond"; tail -3 "$W/log"; fails=$((fails + 1)); return; }
        sleep .01
    done
    kill -9 $pid; echo "      TIMEOUT: $cond"; fails=$((fails + 1))
}
S=$PKG42_ROOT/nix/store
P=$PKG42_ROOT/nix/var/pkg42/profiles

"$PKG42" init >/dev/null
echo "# source unpack"
kill_when '[ $(find $PKG42_CACHE/sources -maxdepth 4 2>/dev/null | head -500 | wc -l) -ge 500 ]' "$PKG42" add hello
ok "no orphans" no_orphans
ok "add after kill" "$PKG42" add hello
ok "scratch reclaimed" no_scratch
ok "hello runs" "$PKG42_STATE/bin/hello"

echo "# download"
kill_when 'ls -d $S/.tmp-* >/dev/null 2>&1' "$PKG42" add ripgrep jq
ok "sync after kill" "$PKG42" sync
ok "rg runs" "$PKG42_STATE/bin/rg" --version

echo "# random kills"
for i in 1 2 3 4 5 6 7 8; do
    if [ $((i % 2)) = 1 ]; then set -- add cowsay; else set -- remove cowsay; fi
    grep -q cowsay "$PKG42_CONFIG/packages.json" && [ "$1" = add ] && set -- remove cowsay
    grep -q cowsay "$PKG42_CONFIG/packages.json" || set -- add cowsay
    "$PKG42" "$@" >/dev/null 2>&1 & pid=$!
    sleep "$(awk -v s=$((RANDOM)) 'BEGIN{srand(s);print rand()*3}')"
    kill -9 $pid 2>/dev/null; wait $pid 2>/dev/null
    "$PKG42_STATE/bin/hello" >/dev/null 2>&1 || { echo "FAIL  hello broken after random kill $i"; fails=$((fails + 1)); }
done
ok "sync after random kills" "$PKG42" sync
ok "generations after random kills" "$PKG42" generations

echo "# build"
mkdir -p "$W/fl"; cat >"$W/fl/flake.nix" <<'N'
{ inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
  outputs = { self, nixpkgs }: { packages.x86_64-linux.default =
    nixpkgs.legacyPackages.x86_64-linux.runCommand "slow" { } "sleep ${"$"}{SLOW:-8}; echo done > $out"; }; }
N
cp "$PKG42_CONFIG/flake.lock" "$W/fl/" 2>/dev/null
url=$(grep -o 'github:[^"]*' "$PKG42_CONFIG/flake.nix" | head -1); [ -n "$url" ] && sed -i "s|github:NixOS/nixpkgs/nixos-unstable|$url|" "$W/fl/flake.nix"
sed -i 's/sleep [^;]*;/sleep 8.4213;/' "$W/fl/flake.nix"
kill_when 'pgrep -f "^sleep 8.4213" >/dev/null' "$PKG42" build "$W/fl"
ok "builder died with pkg42" no_orphans
ok "build after kill" "$PKG42" build "$W/fl"
ok "scratch reclaimed" no_scratch

echo "# half-written and half-deleted generations"
ok "two more generations" sh -c '"$0" add figlet && "$0" add sl' "$PKG42"
mkdir -p "$PKG42_STATE/generations/90"; echo '[]' >"$PKG42_STATE/generations/90/packages.json"
rm -rf "$PKG42_STATE/generations/1/manifest.json"
ok "generations" "$PKG42" generations
ok "rollback" "$PKG42" rollback
ok "sync" "$PKG42" sync
ok "gc" "$PKG42" gc
ok "hello runs" "$PKG42_STATE/bin/hello"

echo "# gc"
ok "garbage to collect" sh -c '"$0" add neovim && "$0" remove neovim' "$PKG42"
before=$(ls "$PKG42_ROOT/nix/var/pkg42/info" | wc -l)
kill_when '[ $(ls $PKG42_ROOT/nix/var/pkg42/info | wc -l) -lt $before ]' "$PKG42" gc --keep 1
ok "gc after kill" "$PKG42" gc --keep 1
ok "sync" "$PKG42" sync
ok "doctor" "$PKG42" doctor

echo "# activation never leaves the profile dangling"
"$PKG42" sync >/dev/null 2>&1 & pid=$!
gaps=0; n=0
while kill -0 $pid 2>/dev/null; do n=$((n + 1)); [ -e "$P/current/bin" ] || gaps=$((gaps + 1)); done
wait $pid
ok "profile present in all $n looks (gaps: $gaps)" test $gaps = 0

echo "# gc keeps the profile in use when the two markers disagree"
for p in cowsay figlet sl; do "$PKG42" add $p >/dev/null 2>&1; done
link=$(readlink "$P/current"); first=$(ls "$PKG42_STATE/generations" | sort -n | head -1)
"$PKG42" rollback "$first" >/dev/null 2>&1
ls "$PKG42_STATE/generations" | sort -n | tail -1 >"$PKG42_STATE/current"   # killed before this was updated
"$PKG42" gc --keep 1 >/dev/null 2>&1
ok "hello runs" "$PKG42_STATE/bin/hello"

echo; echo "$fails failure(s)"; exit $((fails > 0))
