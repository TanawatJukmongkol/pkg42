# pkg42

A rootless, flake-based package manager for 42 workstations, built on the
[snix](https://snix.dev) Nix evaluator. It is not a wrapper around Nix: there is
no daemon, no `/nix` on the host, no database and no root.

Licensed under GPL-3.0-only (see `LICENSE`).

## Install

    make install      # builds pkg42 with cargo, which then builds and installs itself
    echo 'eval "$(~/.local/share/pkg42/bin/pkg env)"' >> ~/.zshrc   # shell hook
    pkg doctor

The command is `pkg`. Before 0.6.4 it was `pkg42`: if your `~/.zshrc` says
`eval "$(pkg42 env)"`, make it `eval "$(pkg env)"` before you upgrade.

pkg42 is a package of its own profile. `make install` makes this repository's
GitHub remote (`origin`) the input `pkg42` of your profile, so you get what is
pushed there: push first, then run it again, or `pkg update pkg42`, to upgrade;
`pkg rollback` undoes it. Without a GitHub remote it mirrors the last commit to
`~/.local/share/pkg42.git` in home instead.

The binary is static, since it has to start before there is a `/nix`. A copy stays
in home, so that it can repair a wiped store. The copy then goes back into the
store under its recorded hash, and nothing has to be compiled again.

## Use

    pkg search ripgrep
    pkg list                    # with sizes: everything it needs, and what only it needs
    pkg add ripgrep jq          pkg remove jq
    pkg run nixpkgs#cowsay -- hi
    pkg shell -p gdb valgrind   # or -p nixpkgs#gdb; add -- CMD to run one command
    pkg build .#thing           # any flake; builds locally if not cached
    pkg update                  pkg rollback
    pkg gc --keep 3             # or automatically after every sync, see below
    pkg sync                    # after a sgoinfre wipe, or on a new workstation

Your profile is the flake in `~/.config/pkg42`. Everything under
`packages.x86_64-linux` is installed. `add` and `remove` only edit
`packages.json`; put your own derivations in `flake.nix`.

To collect garbage after every `sync`, `add`, `remove` and `update`, uncomment
the `gc` line in `flake.nix`:

    gc = { auto = true; keep = 3; };

It deletes all but the newest `keep` generations and what only they need from
sgoinfre; `pkg gc` without `--keep` keeps as many. Unlike `pkg gc`, it leaves
the temporary store on goinfre alone, so dev shells stay ready.

## The shell's environment

`pkg env` prints a hook for zsh, bash or fish that works like direnv's: before
every prompt it applies what has changed. It takes about a millisecond and does
not need sgoinfre.

* An interactive shell on a terminal that is not in the view yet (a console,
  ssh, a terminal not started from pkg42) replaces itself by the same shell in
  it, like `exec pkg shell`: `SHLVL` stays, a login shell stays one, and
  `/usr`, `/nix` and the rest look the same as in commands from pkg42. The view
  is tried first; if it cannot be made, the shell just stays where it is.
  `PKG42_NO_VIEW=1` turns this off.
* Installed commands appear in open shells, and removed ones go.
* `env.x86_64-linux = { EDITOR = "nvim"; }` in your `flake.nix` sets variables.
* In a project with a `devShell` in its `flake.nix`, `pkg allow` loads that shell
  in this directory and below, and leaving undoes it. This runs the project's
  `shellHook`, so a changed `flake.nix` has to be allowed again. `pkg reload`
  makes the shell again, `pkg deny` stops it, and `pkg develop` enters it
  without the hook.
* direnv's `use flake` works too: pkg42 puts a `nix` command among its shims that
  answers `nix print-dev-env` with the same environment, so an `.envrc` such as
  `use flake ./tools` loads after `direnv allow`, without `pkg allow`. It knows
  only that (local flakes, the default devShell); a profile with real Nix in it
  takes the name back.

Tab completion (package names for `add`, installed ones for `remove`,
generations for `rollback`) is turned off for now, until it has guardrails.

Your own changes survive: `PATH` is edited entry by entry, and variables you have
changed by hand are left alone. Commands of a project run in the FHS view; plain
tools such as `ls` stay the host's. Other programs run outside it and do not see
`/nix`, so variables with paths in there are for the project's commands only.

## Where things live

| Location | Contents | If it disappears |
|---|---|---|
| `~/.config/pkg42` (home) | `flake.nix`, `flake.lock`, `packages.json` | this is the source of truth: keep it in git |
| `~/.local/share/pkg42` (home) | generations (text), shims (links), pkg42 itself | `make install` |
| `~/.local/share/pkg42/overlay` (home) | dotfiles of packages, with homeless-mgr | their settings are gone |
| `~/.local/share/pkg42.git` (home) | mirror of this repository, only without a GitHub remote | `make install` |
| `~/sgoinfre/pkg42` (NFS) | profiles and what they need to run | `pkg sync` downloads it again |
| `~/goinfre/.pkg42-cache` (local) | temporary store, flake sources, build directories, logs, indexes, FHS layers | made again on demand |

Compilers and other build inputs, and what `run`, `shell` and `build` use, go to
the temporary store on goinfre. Results are built there too; `sync` copies those
of the profile to sgoinfre, with the libraries they need. The store on sgoinfre is
complete without the temporary one, which other workstations do not see. `gc`
empties the temporary store unless it is in use.

Override with `PKG42_CONFIG`, `PKG42_STATE`, `PKG42_ROOT`, `PKG42_CACHE`.

## How it works

    flake.nix + flake.lock
      -> core/lock       lock graph (pure; effects through a Resolver trait)
      -> eval            snix-eval, pure mode: only store paths are readable
      -> realise         substitute from cache.nixos.org, else build
      -> build           bubblewrap sandbox
      -> generation      merged symlink tree, shims, rollback
      -> fhs             layer of links for this workstation
      -> runner          namespaces: the FHS view

* `src/core` is pure: no files, network, clock or environment. The rest is the
  imperative shell. Evaluation only *describes* work; nothing is copied or
  downloaded until `realise`, except import-from-derivation.
* Paths are computed exactly as Nix does, so the official binary cache works.
  Downloads need a valid `cache.nixos.org` signature and a matching NAR hash.
* A path is valid once its record exists in `var/pkg42/info`. Records are written
  by atomic rename, after those of all references, so a killed run resumes
  cleanly. One `flock` serialises writers across workstations.

## A normal Linux system

Installed commands and `pkg shell` run in a view of the host in which packages
are where the FHS puts them. `/nix` holds only the store.

| Path | Contents |
|---|---|
| `/usr/local` | packages, then the host's `/usr/local` |
| `/usr` | the host's `/usr`; packages fill the gaps, so `#!/usr/bin/fish` works |
| `/etc` | the host's `/etc`; packages fill the gaps |
| everything else | the host's |

Host programs never change, and `/usr/bin/python3` stays the host's even if you
install another one. The view costs about 5 ms per command. It is fixed when it
starts: packages added later are found through `PATH` only, upgrades need a new
shell. Outside the view nothing changes except the commands in `PATH`; without
root there is no other way.

### Programs not built by Nix

In the view `/lib64/ld-linux-x86-64.so.2` is a small loader (`loader/ld.rs`) that
does the job of nix-ld without environment variables. It starts a program with
the host's dynamic loader, unless the program asks for a library or a symbol
version (such as `GLIBC_2.38`) that only Nix has. Then it uses Nix's glibc, with
Nix's libraries first and the host's for the rest.

* The Nix libraries are the `loader` list in your `flake.nix`, plus the `lib`
  directories of installed packages. Add what your programs need.
* `PKG42_LD=nix` or `PKG42_LD=host` forces one, for example when only a plugin
  needs the newer glibc: the loader looks at the program, not at its libraries.
* What the host's compilers build in the view links against the host's glibc, so
  it also runs outside and on other workstations.
* To link against libraries from packages use the compiler from nixpkgs: they
  usually need a newer glibc than the host's.

### The desktop

Launchers (`.desktop` files) and icons of installed packages go to
`~/.local/share/applications` and `~/.local/share/icons`, so that the desktop's
menu shows them. Launchers start the programs through the shims; icons are links
into the store. pkg42 keeps a list of what it wrote there and never replaces or
removes a file of yours.

The desktop cannot see the view, so `pkg sync` also puts the shims in the
`PATH` of your session: it keeps a block between `# >>> pkg42 >>>` and
`# <<< pkg42 <<<` in `~/.profile` (or `$PKG42_LOGIN`), which the desktop reads at
login. Keyboard shortcuts, Alt+F2 and other programs then find installed commands
by name after the next login. Edit the file outside the block; a link to it is
followed.

### OpenGL, Vulkan and OpenCL

Programs built by Nix find Nix's Mesa in `/run/opengl-driver`, as on NixOS. It is
downloaded only if an installed package uses OpenGL, Vulkan or OpenCL. OpenCL
comes from Mesa's rusticl, which runs on the GPU; its entry is in
`/run/opengl-driver/etc/OpenCL/vendors`, where Nix's OpenCL loader looks. It is
nearly 1 GiB, so it comes only with a program that uses OpenCL. Rusticl shows
AMD and Intel GPUs only when they are named: the view sets
`RUSTICL_ENABLE=radeonsi,iris` unless you set it yourself. Set
`drivers.x86_64-linux` in your `flake.nix` for other drivers. Host programs use
the host's (`/etc/OpenCL/vendors` stays the host's). The host's libraries never
get into programs built by Nix.

Local builds do not use the view. They stay isolated, so that results match the
binary cache.

### Dotfiles (homeless-mgr)

With [homeless-mgr](https://github.com/TanawatJukmongkol/homeless-mgr) (a flake library, like Home Manager), the
profile's `homeless.x86_64-linux` output puts read-only files under `/` and in
home, and keeps each package's dotfiles in an overlay of its own instead of in
home:

    homeless.x86_64-linux = homeless.lib.mkHome {
      root."/etc/foo.conf" = ./foo.conf;
      files.".config/nvim" = ./nvim;
      except = homeless.lib.launchers ++ [ "my-terminal" ];
    };

A redirected package sees your real home, but what it writes to dot entries
(`~/.config`, `~/.foorc`, ...) goes to `~/.local/share/pkg42/overlay/<package>`;
`Documents` and the rest stay real. Terminals, shells, editors and launchers
(`except`) see the real home, and so does `pkg shell`. A package started inside
a view gets its own home, so in such a view the shims come before
`/usr/local/bin` in `PATH`. `pkg list` shows the overlays' sizes; `pkg gc`
offers to delete those of packages that are no longer installed. See
[homeless-mgr's README](https://github.com/TanawatJukmongkol/homeless-mgr#readme) for the details.

## Interrupted sessions

A 42 session can be killed at any moment. Every step survives SIGKILL: profiles
are switched by rename, records are written last and removed first, builders die
with pkg42, and leftovers are removed by the next run.

## Local builds

Builds run in user, mount, pid, ipc, uts and network namespaces. They see their
declared inputs, a static `/bin/sh`, and nothing of the host. Only fixed-output
derivations get network access. Builds run on goinfre; results go to the store.

* `__fakeroot = "1";` in a derivation maps its builder to uid 0. Only one uid is
  mapped, so `chown` to other users fails; use nixpkgs' `fakeroot` for that.
* `pkg shell --fakeroot` and `run --fakeroot` do the same for commands. Their
  root cannot make the store writable: the view is made in the namespaces
  above it, so the kernel keeps the read-only mounts locked.
* Extended attributes are hidden from builders (seccomp), because NFSv4 ACLs on
  sgoinfre break `cp -p`.

## Limits

* x86_64-linux only. No content-addressed derivations, `builtins.getFlake`,
  relative `path:` inputs, zip inputs, or output checks such as
  `allowedReferences`.
* Evaluation is pure: no environment, no `currentSystem`, no unlocked fetches.
  For unfree packages use `import nixpkgs { config.allowUnfree = true; }`.
* `/usr`, `/usr/local` and, if packages add to it, `/etc` are read-only overlays.
  Host updates while a view is open may not show up in it.
* Inside the view setuid programs (`sudo`, `ping`) do not work, and packages
  that are only `run` use graphics drivers only if the profile has them.
* `gc` cannot see programs running on other workstations, nor results of
  `run`, `shell` and `build`, which are not roots.
* Evaluating nixpkgs takes 1-4 s and up to about 1 GB of memory; results are
  cached per lock.

## Development

    make test
    make lint
    scripts/fhs-test.sh      # the view and the loader; needs the network
    scripts/env-test.sh      # shell hook and project environments
    scripts/self-test.sh     # installing, upgrading and repairing itself
    scripts/crash-test.sh    # SIGKILL at awkward moments; needs the network

`vendor/snix-eval` is snix-eval with a small patch, see its `PKG42-CHANGES.md`.
