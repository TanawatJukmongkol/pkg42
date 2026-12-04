#!/usr/bin/env bash
# Checks the FHS view and the loader for programs not built by Nix. Uses
# throw-away directories; needs the network.
set -u
PKG42=$(realpath "${1:-$HOME/goinfre/.pkg42-build/target/release/pkg}")
ID=pkg42-fhs-test-$$
W=$(mktemp -d)
export PKG42_CONFIG=$W/config PKG42_STATE=$W/state XDG_DATA_HOME=$W/data
export PKG42_ROOT=$HOME/sgoinfre/.$ID PKG42_CACHE=$HOME/goinfre/.$ID
# Never the real ~/.profile: sync writes the shims of this test into it.
export PKG42_LOGIN=$W/profile
fails=0
cleanup() { chmod -R u+w "$PKG42_ROOT" "$PKG42_CACHE" 2>/dev/null; rm -rf "$PKG42_ROOT" "$PKG42_CACHE" "$W"; }
trap cleanup EXIT
ok() { if "${@:2}" >"$W/out" 2>&1; then echo "ok    $1"; else echo "FAIL  $1"; sed 's/^/      /' "$W/out" | tail -8; fails=$((fails + 1)); fi; }
# v COMMAND: shell code run in the view, in $W
v() { (cd "$W" && "$PKG42" shell -c bash -c "$1"); }
is() { [ "$1" = "$2" ] || { echo "got '$1', want '$2'"; return 1; }; }

"$PKG42" init >/dev/null
ok "add" "$PKG42" add ripgrep fish hello python3

echo "# layout"
ok "packages in /usr/local/bin" v '[ "$(type -p rg)" = /usr/local/bin/rg ] && rg --version'
ok "gaps in /usr/bin are filled" v '/usr/bin/fish --version'
ok "#! lines work" v 'printf "#!/usr/bin/fish\necho ok\n" >s; chmod +x s; [ "$(./s)" = ok ]'
ok "host programs keep their path" v '[ "$(/usr/bin/python3 -V)" = "'"$(/usr/bin/python3 -V)"'" ] && [ "$(type -p python3)" = /usr/local/bin/python3 ]'
ok "host /usr/local is there" v "ls /usr/local/bin/$(ls /usr/local/bin | head -1)"
ok "man pages" v 'man -w rg'
ok "share is merged" v 'ls /usr/share/fish /usr/local/share/fish && ls /usr/share/zsh'
ok "nothing in /nix but packages" v '! env | grep -v "^PKG42\|^LOCALE\|^OLDPWD" | grep /nix/'
ok "every host /usr/bin entry is visible" v 'ls /usr/bin >in; true'
ok "... and none is missing" sh -c "ls /usr/bin | sort >$W/host; sort $W/in | comm -13 - $W/host | diff /dev/null -"
ok "user and home unchanged" v '[ $(id -u) = '"$(id -u)"' ] && touch $HOME/.'"$ID"' && rm $HOME/.'"$ID"
ok "fakeroot" sh -c "[ \$($PKG42 shell --fakeroot -c id -u) = 0 ]"
ok "nested shell" v "$PKG42 shell -c rg --version"
ok "nested fakeroot" v "[ \$($PKG42 shell --fakeroot -c id -u) = 0 ]"
# The fake root has every capability in its namespace, but the store's mount
# comes from a more privileged one, so the kernel keeps it read-only.
ok "fakeroot cannot make /nix writable" sh -c "! $PKG42 shell --fakeroot -c mount -o remount,bind,rw /nix"
ok "... nor its temporary store" sh -c "! $PKG42 shell --fakeroot nixpkgs#jq -c mount -o remount,bind,rw /nix/store"
ok "... nor when nested" v "! $PKG42 shell --fakeroot -c mount -o remount,bind,rw /nix"
ok "run" sh -c "[ \"\$($PKG42 run nixpkgs#cowsay -- hi | grep -c hi)\" = 1 ]"
ok "shell with another package" "$PKG42" shell nixpkgs#jq -c sh -c 'ls /usr/local/bin/jq && jq --version'
ok "shell -p NAME -- CMD" "$PKG42" shell -p jq -- sh -c 'ls /usr/local/bin/jq && jq --version'
ok "shell -p with options after it" sh -c "[ \$($PKG42 shell -p jq nixpkgs#tree --fakeroot -- sh -c 'tree --version >/dev/null && id -u') = 0 ]"
ok "shell -p, no command: \$SHELL" sh -c "echo 'jq --version' | SHELL=/bin/sh $PKG42 shell -p jq"
ok "exit status is passed on" sh -c "$PKG42 shell -c sh -c 'exit 7'; [ \$? = 7 ]"

echo "# host compiler and tools inside"
cat >"$W/m.cpp" <<'C'
#include <iostream>
#include <thread>
thread_local int x = 1;
int main(int c, char **v) { std::thread([] { x = 2; }).join(); std::cout << "x" << x << v[0] << std::endl; return c - 1; }
C
cat >"$W/tls.c" <<'C'
__thread int x; int *f(void) { return &x; }
C
cat >"$W/bug.c" <<'C'
#include <stdlib.h>
int main(void) { int *p = malloc(4); p[1] = 1; return 0; }
C
ok "g++" v 'g++ -pthread m.cpp -o m && ./m'
ok "result runs outside" "$W/m"
ok "result needs the host's glibc only" sh -c "! objdump -T $W/m | grep -q 'GLIBC_2.3[6-9]\|GLIBC_2.4'"
ok "shared library with TLS" v 'gcc -shared -fPIC tls.c -o libtls.so && readelf -dW libtls.so | grep -q ld-linux'
ok "clang" v 'clang++ -pthread m.cpp -o mc && ./mc'
ok "static" v 'gcc -static bug.c -o st && ./st'
ok "address sanitizer" v 'gcc -g -fsanitize=address bug.c -o bug && ./bug 2>&1 | grep -q heap-buffer-overflow'
ok "gdb" v 'gcc -g bug.c -o bug && gdb -nx -q -batch -ex "b main" -ex run -ex bt -ex c ./bug </dev/null 2>&1 | grep -q "main () at bug.c"'
ok "valgrind" v 'gcc -g bug.c -o bug && valgrind ./bug 2>&1 | grep -q "Invalid write"'
ok "strace" v '! type strace >/dev/null 2>&1 || strace -f ./m 2>&1 | grep -q exited'
ok "ldd" v 'ldd ./m | grep libstdc++'
ok "host python" v '/usr/bin/python3 -c "import ssl, ctypes, sqlite3"'
ok "/proc/self/exe" v '[ "$(readlink /proc/self/exe)" = "$(realpath $(type -p readlink))" ]'

echo "# programs built elsewhere against a newer system"
N=$("$PKG42" build nixpkgs#gcc | tail -1)
cat >"$W/new.cpp" <<'C'
#include <cstdio>
#include <cstdlib>
#include <string>
#include <iostream>
#include <format>
#include <gnu/libc-version.h>
int main(int c, char **v) { std::cout << std::format("{} {}\n", gnu_get_libc_version(), strtol("42", 0, 10)); return getenv("LD_LIBRARY_PATH") != 0; }
C
cat >"$W/z.c" <<'C'
#include <stdio.h>
extern const char *sodium_version_string(void);
int main(void) { puts(sodium_version_string()); return 0; }
C
ok "build one" "$PKG42" shell nixpkgs#gcc -c bash -c "cd $W && g++ -std=c++23 new.cpp -o new -Wl,--dynamic-linker=/lib64/ld-linux-x86-64.so.2 && test -x new"
ok "strip its store paths" "$PKG42" shell nixpkgs#patchelf -c patchelf --set-rpath '' --set-interpreter /lib64/ld-linux-x86-64.so.2 "$W/new"
ok "it fails on the host" sh -c "! $W/new"
ok "it runs in the view" v './new | grep 42'
ok "it runs without environment" v 'env -i ./new'
ok "forced to the host's loader it fails" v '! PKG42_LD=host ./new'
ok "a host program on Nix's glibc" v 'PKG42_LD=nix ./m && PKG42_LD=nix /usr/bin/ls / && PKG42_LD=nix /usr/bin/python3 -c "import ssl"'
ok "host programs use the host's glibc" v '/usr/bin/python3 -c "import platform; assert platform.libc_ver()[1] == \"'"$(ldd --version | head -1 | grep -o '[0-9.]*$')"'\", platform.libc_ver(); import os; assert os.confstr(\"CS_GNU_LIBC_VERSION\").endswith(\"'"$(ldd --version | head -1 | grep -o '[0-9.]*$')"'\")"'
ok "Nix programs still use their own" v '! ldd /usr/local/bin/rg 2>/dev/null | grep " /lib/"'
ok "ldd of it" v 'ldd ./new | grep "libc.so.6 => /nix/store"'

ok "Nix programs do not see the host's libraries" v '! strings /nix/store/*-glibc-2*/lib/ld-linux-x86-64.so.2 | grep -x "/nix/store/.*/etc/ld.so.cache" | xargs ls'
ok "Nix programs know the user" v "[ \"\$($PKG42 shell nixpkgs#coreutils -c id -un)\" = $(id -un) ]"

echo "# graphics"
ok "no drivers without need" v '! ls /run/opengl-driver'
ok "add a program that uses OpenGL" "$PKG42" add mesa-demos
ok "drivers" v 'ls /run/opengl-driver/lib/dri /run/opengl-driver/share/glvnd/egl_vendor.d'
ok "... but not OpenCL's, nearly 1 GiB" v '! ls /run/opengl-driver/etc/OpenCL'
ok "EGL works" v 'eglinfo -B 2>&1 | tee egl | grep -i "opengl.*renderer"'
ok "with Nix's Mesa only" v 'LD_DEBUG=files eglinfo -B 2>&1 | grep "calling init" >maps; ! grep " /lib/\| /usr/lib/" maps'
ok "the rest of /run is there" v "[ \$(ls /run | wc -l) -ge $(ls /run | wc -l) ] && touch /run/user/$(id -u)/$ID && rm /run/user/$(id -u)/$ID"
ok "host OpenGL programs use the host's" v '! type -P /usr/bin/glxinfo || /usr/bin/glxinfo -B | grep -i "opengl.*mesa"'
ok "no 32-bit drivers for 64-bit programs" v '! ls /run/opengl-driver-32'
# Through packages.json: `add` only takes names from the search index.
sed -i 's/^\[/[ "pkgsi686Linux.mesa-demos",/' "$PKG42_CONFIG/packages.json"
ok "add a 32-bit program that uses OpenGL" "$PKG42" sync
ok "32-bit drivers" v 'ls /run/opengl-driver-32/lib/dri/swrast_dri.so /run/opengl-driver-32/share/vulkan/icd.d/lvp_icd.i686.json'
ok "32-bit EGL works" v 'e=$(for f in /nix/store/*-mesa-demos-*/bin/eglinfo; do od -An -tx1 -j4 -N1 "$f" | grep -q 01 && echo "$f"; done | head -1); [ -n "$e" ] && "$e" -B 2>&1 | grep -i "opengl.*renderer"'
ok "64-bit drivers stay" v 'eglinfo -B 2>&1 | grep -i "opengl.*renderer"'
# OpenCL alone brings the drivers too: without the 64-bit OpenGL program.
ok "a program that uses OpenCL instead" sh -c "$PKG42 add clinfo && $PKG42 remove mesa-demos"
ok "OpenCL vendors in the drivers" v 'grep -l RusticlOpenCL /run/opengl-driver/etc/OpenCL/vendors/*.icd'
ok "OpenCL works: rusticl" v 'clinfo -l 2>&1 | tee cl | grep -i "platform.*rusticl"'
# Without RUSTICL_ENABLE, rusticl shows AMD and Intel GPUs as no device at all.
ok "... on the GPU, if there is one" v 'ls /dev/dri/renderD* >/dev/null 2>&1 || exit 0; [ "$RUSTICL_ENABLE" = radeonsi,iris ] && clinfo -l 2>&1 | grep -i "device"'
ok "... unless RUSTICL_ENABLE says otherwise" v '[ "$(RUSTICL_ENABLE=llvmpipe '"$PKG42"' shell -- sh -c "echo \$RUSTICL_ENABLE")" = llvmpipe ]'
ok "the host's OpenCL vendors stay in /etc" v "[ \"\$(ls /etc/OpenCL/vendors 2>&1)\" = \"$(ls /etc/OpenCL/vendors 2>&1)\" ]"
echo "# two halves of the store"
T=$PKG42_CACHE/nix/store; K=$PKG42_ROOT/nix/store
before=$(ls "$K" | wc -l)
ok "shell fetches to goinfre" "$PKG42" shell nixpkgs#tree -c sh -c 'tree --version && ls -d /nix/store/*-tree-*'
ok "nothing new on sgoinfre" sh -c "[ \$(ls $K | wc -l) = $before ] && ls -d $T/*-tree-*"
ok "run inside a view" v "$PKG42 run nixpkgs#tree -- --version"
ok "shell inside a view" v "$PKG42 shell nixpkgs#tree -c tree --version && $PKG42 shell --fakeroot nixpkgs#tree -c tree --version"
ok "shell inside such a shell" "$PKG42" shell nixpkgs#tree -c "$PKG42" shell nixpkgs#lolcat -c sh -c 'tree --version && lolcat --version'
ok "add in such a shell" "$PKG42" shell nixpkgs#tree -c sh -c "$PKG42 add cbonsai && cbonsai -h"
ok "installing copies from goinfre" sh -c "$PKG42 add tree && ls -d $K/*-tree-* && $PKG42_STATE/bin/tree --version"
ok "no build inputs on sgoinfre" sh -c "! ls $K | grep -E -- '-(gcc-wrapper|gcc-[0-9.]+\$|binutils|busybox|patchelf|stdenv)'"
kept_complete() {
    local i r
    for i in "$PKG42_ROOT"/nix/var/pkg42/info/*.json; do
        for r in $(python3 -c 'import json,sys; print(*json.load(open(sys.argv[1]))["references"])' "$i"); do
            [ -e "$K/$r" ] || { echo "$i needs $r"; return 1; }
        done
    done
}
ok "sgoinfre is complete by itself" kept_complete

echo "# the desktop"
D=$XDG_DATA_HOME
ok "add a program with a launcher" "$PKG42" add htop
ok "its launcher is installed" sh -c "grep -q '^Exec=$PKG42_STATE/bin/htop' $D/applications/htop.desktop"
ok "... and its icon" sh -c "ls $D/icons/*htop* $D/icons/hicolor/*/apps/*htop* 2>/dev/null | grep -q . && find -L $D/icons -name '*htop*' -type f | grep -q ."
ok "the launcher works" sh -c "cmd=\$(sed -n 's/^Exec=//p' $D/applications/htop.desktop | head -1); \$cmd --version"
echo mine >"$D/applications/mine.desktop"
ok "remove" "$PKG42" remove htop
ok "its files are gone, the user's stay" sh -c "[ ! -e $D/applications/htop.desktop ] && [ \$(cat $D/applications/mine.desktop) = mine ] && ! find $D/icons -name '*htop*' | grep -q ."
echo mine >"$D/applications/htop.desktop"
ok "a launcher of the user's is not replaced" sh -c "$PKG42 add htop >/dev/null && [ \$(cat $D/applications/htop.desktop) = mine ] && $PKG42 remove htop >/dev/null && [ \$(cat $D/applications/htop.desktop) = mine ]"
ok "list shows sizes" sh -c "$PKG42 list | grep -E '^(hello|fish).*[0-9.]+ (KiB|MiB|GiB) +[0-9.]+ (KiB|MiB|GiB)\$' && $PKG42 list | tail -1 | grep -E 'packages +[0-9.]+ (MiB|GiB)'"
ok "list -q" sh -c "$PKG42 list -q | grep -x 'hello-.*'"

echo "# robustness"
ok "packages added in an open shell" v "! type pipes-rs 2>/dev/null && $PKG42 add pipes-rs && hash -r && pipes-rs --version"
# The shell waits for $W/go, so it is still open while gc runs, however long.
"$PKG42" shell nixpkgs#sl -c sh -c "touch $W/up; until [ -e $W/go ]; do sleep .1; done; ls /usr/local/bin/sl >$W/jq; ls -L /usr/local/share/man/man1/rg.1.gz /usr/local/bin/rg >>$W/jq" & job=$!
until [ -e "$W/up" ]; do sleep .1; done
n=$(ls "$PKG42_CACHE/fhs" | wc -l)
"$PKG42" gc >/dev/null
ok "gc keeps the layer in use" sh -c "[ \$(ls $PKG42_CACHE/fhs | wc -l) -le $n ] && [ \$(ls $PKG42_CACHE/fhs | wc -l) -ge 2 ] && kill -0 $job"
touch "$W/go"; wait $job
ok "... and it still worked" grep -q /usr/local/bin/sl "$W/jq"
ok "layers are made again" sh -c "rm -rf $PKG42_CACHE/fhs; $PKG42_STATE/bin/rg --version"
ok "parallel first runs" sh -c "rm -rf $PKG42_CACHE/fhs; for i in 1 2 3 4 5 6; do $PKG42_STATE/bin/hello & done >$W/p; wait; [ \$(wc -l <$W/p) = 6 ]"
ok "gc" "$PKG42" gc
ok "one layer is left" sh -c "[ \$(ls $PKG42_CACHE/fhs | wc -l) = 1 ]"
ok "doctor" "$PKG42" doctor
ok "host programs survive a wiped store" v "cd / && mv $PKG42_ROOT/nix/store $PKG42_ROOT/gone && /usr/bin/ls / && PKG42_LD=nix /usr/bin/ls /; r=\$?; /usr/bin/mv $PKG42_ROOT/gone $PKG42_ROOT/nix/store; exit \$r"
sed -i 's/loader\.\${system}/unused/' "$PKG42_CONFIG/flake.nix"
ok "works without a loader list" "$PKG42" sync
ok "... on the host's loader" v 'readlink /lib64/ld-linux-x86-64.so.2 && ./m && rg --version'

echo "# automatic gc"
# Not installed, so it goes to goinfre.
"$PKG42" shell nixpkgs#figlet -c true >/dev/null 2>&1
sed -i 's/# gc = { auto = true; keep = 3; };/gc = { auto = true; keep = 0; };/' "$PKG42_CONFIG/flake.nix"
ok "a bad gc.keep is refused" sh -c "! $PKG42 sync >$W/bad 2>&1 && grep 'gc.keep must be' $W/bad"
sed -i 's/gc = { auto = true; keep = 0; };/gc = { auto = true; keep = 2; };/' "$PKG42_CONFIG/flake.nix"
ok "sync collects garbage" sh -c "$PKG42 sync | grep 'sgoinfre: deleted' && [ \$(ls $PKG42_STATE/generations | wc -l) = 2 ]"
ok "... but leaves goinfre alone" sh -c "ls -d $PKG42_CACHE/nix/store/*-figlet-*"
ok "add collects garbage too" sh -c "$PKG42 add cowsay | grep 'sgoinfre: deleted' && [ \$(ls $PKG42_STATE/generations | wc -l) = 2 ]"
ok "gc keeps what the profile says" sh -c "$PKG42 gc | grep -v 'removed generation' && [ \$(ls $PKG42_STATE/generations | wc -l) = 2 ]"
ok "rollback still works" "$PKG42" rollback
sed -i 's/gc = { auto = true; keep = 2; };/gc = { auto = false; keep = 2; };/' "$PKG42_CONFIG/flake.nix"
ok "auto = false turns it off" sh -c "! $PKG42 add sl | grep sgoinfre && [ \$(ls $PKG42_STATE/generations | wc -l) = 3 ]"

echo; echo "$fails failure(s)"; exit $((fails > 0))
