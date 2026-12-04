//! Keeps the environment of a running shell up to date, like direnv: the
//! profile's everywhere, and the devShell of a flake inside its directory.
use crate::core::flakeref::FlakeRef;
use crate::core::lock::Update;
use crate::core::shellenv::{self, Shell, State, Wanted};
use crate::eval::{Evaluator, quote};
use crate::fetch::Scratch;
use crate::flake::{self, SYSTEM};
use crate::generation as gens;
use crate::layout::Layout;
use crate::nar;
use crate::realise;
use crate::runner;
use crate::store::{Half, mkdirs, parse_abs, write_atomic};
use crate::sys::Sys;
use anyhow::{Context, Result, bail};
use nix_compat::nixhash::Sha256;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs;
use std::io::IsTerminal;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::rc::Rc;

type Vars = BTreeMap<String, String>;

/// Where a shell keeps what we did to it.
pub const STATE: &str = "__PKG42_ENV";
/// Increase when the contents of environments change.
const FORMAT: u32 = 1;
/// Set by builders, but not meant for shells.
const IGNORED: [&str; 34] = [
    "BASH",
    "BASHOPTS",
    "BASH_VERSION",
    "HOME",
    "HOSTNAME",
    "LOGNAME",
    "NIX_BUILD_CORES",
    "NIX_BUILD_TOP",
    "NIX_ENFORCE_PURITY",
    "NIX_LOG_FD",
    "NIX_REMOTE",
    "NIX_SSL_CERT_FILE",
    "NIX_STORE",
    "OLDPWD",
    "PPID",
    "PWD",
    "SHELL",
    "SHELLOPTS",
    "SHLVL",
    "SSL_CERT_FILE",
    "TEMP",
    "TEMPDIR",
    "TERM",
    "TMP",
    "TMPDIR",
    "TZ",
    "UID",
    "USER",
    "_",
    "args",
    "builder",
    "out",
    "outputs",
    "system",
];

/// A devShell, ready to be used.
#[derive(Debug, Default, Serialize, Deserialize)]
struct DevEnv {
    /// Store path the rest was read from.
    out: String,
    /// Packages with commands.
    packages: Vec<String>,
    /// Commands and where they are in the store.
    bins: Vars,
    /// Entries of PATH that are not in the store.
    path: Vec<String>,
    vars: Vars,
}

fn envs(l: &Layout) -> PathBuf {
    l.cache.join("env")
}

/// The flake that governs `dir`. The user's own profile does not count.
fn find(l: &Layout, dir: &Path) -> Option<PathBuf> {
    let config = fs::canonicalize(&l.config).ok();
    dir.ancestors()
        .find(|d| d.join("flake.nix").is_file())
        .filter(|d| Some(*d) != config.as_deref())
        .map(Path::to_path_buf)
}

fn key(dir: &Path) -> String {
    let read = |n: &str| Sha256::digest_bytes(fs::read(dir.join(n)).unwrap_or_default());
    let k = Sha256::digest_display(format_args!(
        "{FORMAT}|{}|{:x}|{:x}|{:x}",
        dir.display(),
        read("flake.nix"),
        read("flake.lock"),
        Sha256::digest_bytes(include_bytes!("nix/dev-shell.nix"))
    ));
    format!("{k:x}")
}

/// Exists if the user trusts this very flake.nix.
fn permission(l: &Layout, dir: &Path) -> Result<PathBuf> {
    let text = fs::read(dir.join("flake.nix"))?;
    let k = Sha256::digest_display(format_args!(
        "{}|{:x}",
        dir.display(),
        Sha256::digest_bytes(text)
    ));
    Ok(l.state.join("allow").join(format!("{k:x}")))
}

fn here(l: &Layout, arg: Option<&String>) -> Result<PathBuf> {
    let d = fs::canonicalize(arg.map_or(".", String::as_str))?;
    find(l, &d).with_context(|| format!("no flake.nix in or above {}", d.display()))
}

pub fn allow(l: &Layout, arg: Option<&String>, yes: bool) -> Result<()> {
    let dir = here(l, arg)?;
    let p = permission(l, &dir)?;
    if yes {
        mkdirs(&l.state.join("allow"))?;
        write_atomic(&p, dir.display().to_string().as_bytes())?;
    } else if p.exists() {
        fs::remove_file(&p)?;
    }
    forget_failure(l, &dir)
}

fn failure(l: &Layout, dir: &Path) -> PathBuf {
    envs(l).join(format!("{}.failed", key(dir)))
}

fn forget_failure(l: &Layout, dir: &Path) -> Result<()> {
    nar::remove_tree(&failure(l, dir))
}

pub fn reload(l: &Layout) -> Result<()> {
    let dir = here(l, None)?;
    forget_failure(l, &dir)?;
    nar::remove_tree(&envs(l).join(key(&dir)))
}

pub fn clear(l: &Layout) -> Result<()> {
    nar::remove_tree(&envs(l))
}

/// Code for the shell's startup file.
pub fn hook(l: &Layout, arg: Option<&String>) -> Result<()> {
    let name = match arg {
        Some(a) => a.clone(),
        None => std::env::var("SHELL").unwrap_or_default(),
    };
    let shell = Shell::parse(&name)
        .with_context(|| format!("'{name}' is not zsh, bash or fish: pkg env SHELL"))?;
    let own = l.shims().join(crate::own::COMMAND);
    let exe = match own.exists() {
        true => own,
        false => std::env::current_exe()?,
    };
    // First, so that a shell that is replaced does not run the rest.
    if let Some(sh) = outside_shell(l, &exe) {
        print!(
            "{}",
            shell.enter(&exe.to_string_lossy(), &sh.to_string_lossy())
        );
    }
    print!(
        "{}",
        shell.hook(&exe.to_string_lossy(), crate::complete::ENABLED)
    );
    Ok(())
}

/// The program of the shell that runs `pkg env`, if it should be started again
/// in the view: it is outside, and nothing said not to. The command that it
/// will run is tried first, with `exe` (which may be another version than this
/// one), because a shell that is replaced by a failing command is gone, and so
/// is the terminal that it was in.
fn outside_shell(l: &Layout, exe: &Path) -> Option<PathBuf> {
    if ["PKG42_ENTERED", "PKG42_NO_VIEW"]
        .iter()
        .any(|v| std::env::var_os(v).is_some())
        || !std::io::stdin().is_terminal()
        || crate::runner::inside(l)
    {
        return None;
    }
    // `eval "$(pkg env)"` runs us in the shell or a fork of it: same program.
    let parent = std::os::unix::process::parent_id();
    let sh = fs::read_link(format!("/proc/{parent}/exe")).ok()?;
    if !sh.is_file() {
        // Replaced since it started: " (deleted)".
        return None;
    }
    let tried = Command::new(exe)
        .args(["shell", "--", "/bin/true"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    tried.is_ok_and(|s| s.success()).then_some(sh)
}

fn decode(s: &str) -> Option<State> {
    serde_json::from_slice(&data_encoding::BASE64.decode(s.as_bytes()).ok()?).ok()
}

fn state() -> State {
    std::env::var(STATE)
        .ok()
        .and_then(|s| decode(&s))
        .unwrap_or_default()
}

/// Our environment without what we did to it.
fn base() -> Vars {
    let mut env: Vars = std::env::vars_os()
        .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
        .collect();
    let (undo, _) = shellenv::transition(&state(), &Wanted::default(), |k| env.get(k).cloned());
    for (k, v) in undo {
        match v {
            Some(v) => env.insert(k, v),
            None => env.remove(&k),
        };
    }
    env.remove(STATE);
    env
}

/// Run at every prompt, so it must not touch sgoinfre unless it has work to do.
pub fn export(sys: &Rc<Sys>, shell: &str) -> Result<()> {
    let l = &sys.layout;
    let shell = Shell::parse(shell).context("zsh, bash or fish?")?;
    let old = state();
    let mut w = Wanted::default();
    let mut path = Vec::new();
    let generation = gens::current(l);
    w.stamp = format!("{generation:?}");
    if let Some(m) = generation.and_then(|n| gens::manifest(l, n).ok()) {
        w.vars.extend(m.env);
    }
    if let Some(dir) = std::env::current_dir().ok().and_then(|d| find(l, &d)) {
        let flake = dir.join("flake.nix");
        if !permission(l, &dir)?.exists() {
            w.told = format!("{} is not trusted: `pkg allow`", flake.display());
            // Most flakes are none of our business.
            if !fs::read_to_string(&flake).is_ok_and(|s| s.contains("devShell")) {
                w.told.clear();
            }
        } else {
            match load(sys, &dir) {
                Ok((_, None)) => {}
                Ok((key, Some(e))) => {
                    w.stamp += &key;
                    w.told = format!("using {}", flake.display());
                    path.extend(e.path);
                    path.push(envs(l).join(key).join("bin").display().to_string());
                    w.vars.extend(e.vars);
                }
                Err(e) => w.told = format!("{}: {e:#}", flake.display()),
            }
        }
    }
    path.push(l.shims().display().to_string());
    w.lists.insert("PATH".into(), path);
    if let Some(v) = w.vars.remove("XDG_DATA_DIRS") {
        let mut v: Vec<String> = v.split(':').map(str::to_owned).collect();
        if std::env::var_os("XDG_DATA_DIRS").is_none() {
            v.extend(["/usr/local/share".into(), "/usr/share".into()]);
        }
        w.lists.insert("XDG_DATA_DIRS".into(), v);
    }
    if w.told != old.told {
        match w.told.as_str() {
            "" if old.told.starts_with("using ") => {
                eprintln!("pkg: left {}", old.told.trim_start_matches("using "));
            }
            "" => {}
            t => eprintln!("pkg: {t}"),
        }
    }
    let (mut changes, state) = shellenv::transition(&old, &w, |k| std::env::var(k).ok());
    if state != old {
        let s = data_encoding::BASE64.encode(&serde_json::to_vec(&state)?);
        changes.insert(STATE.into(), Some(s));
    }
    print!("{}", shell.apply(&changes, state.stamp != old.stamp));
    Ok(())
}

/// The environment of a trusted flake, made if necessary.
fn load(sys: &Rc<Sys>, dir: &Path) -> Result<(String, Option<DevEnv>)> {
    let l = &sys.layout;
    let k = key(dir);
    if let Some(e) = read(l, &k) {
        return Ok((k, Some(e).filter(|e| !e.out.is_empty())));
    }
    if let Ok(e) = fs::read_to_string(failure(l, dir)) {
        bail!("{e}\n(`pkg reload` tries again)");
    }
    eprintln!("pkg: loading {}", dir.join("flake.nix").display());
    let r = make(sys, dir);
    if let Err(e) = &r {
        mkdirs(&envs(l))?;
        write_atomic(&failure(l, dir), format!("{e:#}").as_bytes())?;
        // Worded as it will be at the next prompt.
        bail!("{e:#}\n(`pkg reload` tries again)");
    }
    let e = r?;
    // The lock file may be new.
    let k = key(dir);
    Ok((k, Some(e).filter(|e| !e.out.is_empty())))
}

/// A prepared environment whose packages are still there.
fn read(l: &Layout, key: &str) -> Option<DevEnv> {
    let s = fs::read(envs(l).join(key).join("env.json")).ok()?;
    let e: DevEnv = serde_json::from_slice(&s).ok()?;
    let out = l.temp().join(e.out.trim_start_matches("/nix/store/"));
    (e.out.is_empty() || fs::symlink_metadata(out).is_ok()).then_some(e)
}

fn make(sys: &Rc<Sys>, dir: &Path) -> Result<DevEnv> {
    let l = &sys.layout;
    let eval = Evaluator::new(sys.clone());
    let r = FlakeRef::path(dir.to_string_lossy());
    let f = flake::open(sys, &eval, &r, &Update::Nothing)?;
    let code = format!(
        "({}) {} {}",
        include_str!("nix/dev-shell.nix"),
        flake::call(sys, &eval, &f)?,
        quote(SYSTEM)
    );
    let v = eval.json(&code)?;
    let mut e = DevEnv::default();
    if !v.is_null() {
        let out = v["out"].as_str().context("no output")?.to_owned();
        let p = parse_abs(&out)?;
        realise::realise(
            sys,
            &eval.state.known.borrow(),
            std::slice::from_ref(&p),
            Half::Temp,
        )?;
        let common: BTreeSet<&str> = v["common"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|p| p.as_str())
            .collect();
        e = describe(
            sys,
            &out,
            parse_env(&fs::read(sys.store.phys(&p)?)?),
            &common,
        )?;
    }
    let dest = envs(l).join(key(dir));
    let tmp = Scratch::new(&envs(l))?;
    let new = tmp.0.join("env");
    mkdirs(&new.join("bin"))?;
    let own = l.shims().join(crate::own::COMMAND);
    let exe = match own.exists() {
        true => own,
        false => std::env::current_exe()?,
    };
    for name in e.bins.keys() {
        symlink(&exe, new.join("bin").join(name))?;
    }
    fs::write(new.join("env.json"), serde_json::to_vec(&e)?)?;
    nar::remove_tree(&dest)?;
    match fs::rename(&new, &dest) {
        Err(_) if dest.is_dir() => {}
        r => r.with_context(|| format!("creating {}", dest.display()))?,
    }
    Ok(e)
}

/// Output of `env -0`.
fn parse_env(b: &[u8]) -> Vars {
    b.split(|c| *c == 0)
        .filter_map(|e| std::str::from_utf8(e).ok()?.split_once('='))
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect()
}

/// Package of an entry of PATH.
fn package(entry: &str) -> Option<&str> {
    let rest = entry.strip_prefix("/nix/store/")?;
    let (base, _) = rest.split_once('/')?;
    Some(&entry[.."/nix/store/".len() + base.len()])
}

fn describe(sys: &Sys, out: &str, mut env: Vars, common: &BTreeSet<&str>) -> Result<DevEnv> {
    let l = &sys.layout;
    let builder_path = env.remove("PATH").unwrap_or_default();
    let mut packages: Vec<String> = Vec::new();
    for p in builder_path.split(':').filter_map(package) {
        if !packages.iter().any(|q| q == p) {
            packages.push(p.to_owned());
        }
    }
    let base = base();
    let host_path = base.get("PATH").cloned().unwrap_or_default();
    let mut entries: Vec<String> = builder_path.split(':').map(str::to_owned).collect();
    env.retain(|k, _| !IGNORED.contains(&k.as_str()) && shellenv::is_name(k));
    if env.get("shellHook").is_some_and(|h| !h.trim().is_empty()) {
        env = hooked(
            &base,
            &packages,
            &env,
            &format!("{builder_path}:{host_path}"),
        )?;
        entries = env
            .remove("PATH")
            .unwrap_or_default()
            .split(':')
            .map(str::to_owned)
            .collect();
        env.retain(|k, v| {
            !IGNORED.contains(&k.as_str()) && shellenv::is_name(k) && base.get(k) != Some(v)
        });
    }
    let shims = l.shims().display().to_string();
    let mut e = DevEnv {
        out: out.to_owned(),
        vars: env,
        ..DevEnv::default()
    };
    e.vars.remove("shellHook");
    for entry in &entries {
        let Some(p) = package(entry) else {
            let known = host_path.split(':').any(|h| h == entry);
            if !known && entry.starts_with('/') && *entry != shims && entry != crate::layout::BIN {
                e.path.push(entry.clone());
            }
            continue;
        };
        if !e.packages.iter().any(|q| q == p) {
            e.packages.push(p.to_owned());
        }
        let dir = sys
            .store
            .phys(&parse_abs(p)?)?
            .join(entry[p.len()..].trim_matches('/'));
        for f in fs::read_dir(dir).into_iter().flatten().flatten() {
            let name = f.file_name().to_string_lossy().into_owned();
            let host_has = |n: &str| {
                ["/usr/local/bin", "/usr/bin", "/bin"]
                    .iter()
                    .any(|d| Path::new(d).join(n).exists())
            };
            if name.starts_with('.')
                || name == "pkg42"
                || name == "pkg"
                || (common.contains(p) && host_has(&name))
            {
                continue;
            }
            let at = format!("{entry}/{name}");
            e.bins.entry(name).or_insert(at);
        }
    }
    Ok(e)
}

/// Environment after `shellHook`, which runs in the view.
fn hooked(base: &Vars, packages: &[String], env: &Vars, path: &str) -> Result<Vars> {
    let argv: [OsString; 5] = [
        "/bin/bash".into(),
        "--norc".into(),
        "--noprofile".into(),
        "-c".into(),
        "eval \"$shellHook\" >&2; exec /usr/bin/env -0".into(),
    ];
    let out = runner::command(&argv, packages, false)
        .env_clear()
        .envs(base)
        .envs(env)
        .env("PATH", path)
        .stdin(Stdio::null())
        .stderr(Stdio::inherit())
        .output()
        .context("running shellHook")?;
    if !out.status.success() {
        bail!("shellHook failed ({})", out.status);
    }
    Ok(parse_env(&out.stdout))
}

/// Key of the environment whose shim this process was started as.
pub fn started_as(l: &Layout) -> Option<String> {
    // SAFETY: the kernel provides a C string that lives as long as the process.
    let exe = unsafe {
        let p = libc::getauxval(libc::AT_EXECFN) as *const libc::c_char;
        if p.is_null() {
            return None;
        }
        std::ffi::CStr::from_ptr(p).to_str().ok()?
    };
    let rest = Path::new(exe).strip_prefix(envs(l)).ok()?;
    let mut c = rest.iter();
    let key = c.next()?.to_str()?.to_owned();
    (c.next()? == "bin").then_some(key)
}

pub fn shim(l: &Layout, key: &str, name: &str, args: Vec<OsString>) -> Result<()> {
    let e =
        read(l, key).with_context(|| format!("{name}: this environment is gone: `pkg reload`"))?;
    let at = e
        .bins
        .get(name)
        .with_context(|| format!("{name} is not in this environment"))?;
    let argv: Vec<OsString> = std::iter::once(at.into()).chain(args).collect();
    runner::exec(l, &argv, &e.packages, false, None)
}

/// Code for bash that enters the devShell of the flake in `dir`, as
/// `nix print-dev-env` writes it. direnv has asked the user already.
pub fn print_dev_env(sys: &Rc<Sys>, dir: &Path) -> Result<()> {
    let l = &sys.layout;
    forget_failure(l, dir)?;
    let (key, Some(e)) = load(sys, dir)? else {
        bail!(
            "{} has no devShells.{SYSTEM}.default nor packages.{SYSTEM}.default",
            dir.join("flake.nix").display()
        );
    };
    let mut vars = e.vars;
    let mut path = e.path;
    path.push(envs(l).join(&key).join("bin").display().to_string());
    path.extend(std::env::var("PATH").ok().filter(|p| !p.is_empty()));
    vars.insert("PATH".into(), path.join(":"));
    if let Some(v) = vars.remove("XDG_DATA_DIRS") {
        let old =
            std::env::var("XDG_DATA_DIRS").unwrap_or_else(|_| "/usr/local/share:/usr/share".into());
        vars.insert("XDG_DATA_DIRS".into(), format!("{v}:{old}"));
    }
    let changes = vars.into_iter().map(|(k, v)| (k, Some(v))).collect();
    print!("{}", Shell::Bash.apply(&changes, false));
    Ok(())
}

/// Runs `argv` in the devShell of the current directory.
pub fn develop(sys: &Rc<Sys>, argv: &[OsString]) -> Result<()> {
    let dir = here(&sys.layout, None)?;
    let (_, Some(e)) = load(sys, &dir)? else {
        bail!("{} has no devShell", dir.display());
    };
    let old = std::env::var("PATH").unwrap_or_default();
    let mut path = e.path.clone();
    path.extend(e.packages.iter().map(|p| format!("{p}/bin")));
    path.push(old);
    let err = {
        use std::os::unix::process::CommandExt;
        Command::exec(
            runner::command(argv, &e.packages, false)
                .envs(&e.vars)
                .env("PATH", path.join(":")),
        )
    };
    Err(err).context("entering the devShell")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packages_of_path_entries() {
        assert_eq!(package("/nix/store/x-gcc/bin"), Some("/nix/store/x-gcc"));
        assert_eq!(package("/usr/bin"), None);
        assert_eq!(package("/nix/store/x-gcc"), None);
    }

    #[test]
    fn env_output() {
        let e = parse_env(b"A=1\0B=x=y\nz\0junk\0");
        assert_eq!(e.len(), 2);
        assert_eq!(e["B"], "x=y\nz");
    }

    #[test]
    fn permission_depends_on_the_text() {
        let t = tempfile::tempdir().unwrap();
        let l =
            Layout::from_env(|k| (k == "HOME").then(|| t.path().display().to_string())).unwrap();
        fs::write(t.path().join("flake.nix"), "{ a = 1; }").unwrap();
        fs::create_dir(t.path().join("sub")).unwrap();
        assert_eq!(find(&l, &t.path().join("sub")).unwrap(), t.path());
        let arg = t.path().display().to_string();
        allow(&l, Some(&arg), true).unwrap();
        assert!(permission(&l, t.path()).unwrap().exists());
        fs::write(t.path().join("flake.nix"), "{ a = 2; }").unwrap();
        assert!(!permission(&l, t.path()).unwrap().exists());
    }
}
