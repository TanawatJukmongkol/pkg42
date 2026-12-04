//! Running programs in the FHS view: the host's root with the store at /nix and
//! the packages in /usr, made of namespaces and overlay mounts, without root.
use crate::fhs::{self, Layer};
use crate::layout::{BIN, Layout, PROFILE};
use anyhow::{Context, Result, bail};
use std::ffi::{CString, OsStr, OsString};
use std::fs;
use std::io;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, symlink};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

const ENTER: &str = "__enter";
pub const PROBE: &str = "__probe";

/// Command that runs `argv` in the view. `extra` packages come first.
pub fn command(argv: &[OsString], extra: &[String], fakeroot: bool) -> Command {
    let mut c = Command::new("/proc/self/exe");
    c.arg0(crate::own::COMMAND)
        .arg(ENTER)
        .arg(if fakeroot { "fakeroot" } else { "" })
        .arg(extra.join(":"))
        .args(argv);
    c
}

/// Replaces this process by such a command, from any thread.
pub fn reenter(argv: &[OsString], extra: &[String], fakeroot: bool) -> Result<()> {
    Err(command(argv, extra, fakeroot).exec()).context("starting pkg again")
}

/// The other side of `reenter`: `None` if these are not its arguments.
pub fn entry(l: &Layout, args: &[OsString]) -> Option<Result<()>> {
    match args {
        [cmd, fakeroot, extra, argv @ ..] if cmd == ENTER => {
            let extra: Vec<String> = extra
                .to_string_lossy()
                .split(':')
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect();
            Some(exec(l, argv, &extra, fakeroot == "fakeroot"))
        }
        [cmd] if cmd == PROBE => Some(probe()),
        _ => None,
    }
}

/// Is /nix already ours (we run inside `pkg shell` or a shim)? The store in it
/// may be an overlay.
pub fn inside(l: &Layout) -> bool {
    match (fs::metadata("/nix"), fs::metadata(l.nix())) {
        (Ok(a), Ok(b)) => (a.dev(), a.ino()) == (b.dev(), b.ino()),
        _ => false,
    }
}

/// `new` in front of the colon-separated `old`.
fn search_path(new: &[String], old: &str) -> String {
    let mut v: Vec<&str> = new.iter().map(String::as_str).collect();
    v.extend(
        old.split(':')
            .filter(|p| !p.is_empty() && !new.iter().any(|n| n == p)),
    );
    v.join(":")
}

/// Both halves of the store.
fn stores(l: &Layout) -> Result<Vec<PathBuf>> {
    [l.temp(), l.store()]
        .iter()
        .map(|p| fs::canonicalize(p).with_context(|| format!("opening {}", p.display())))
        .collect()
}

fn base(p: &str) -> &str {
    p.trim_start_matches("/nix/store/")
}

/// Replaces this process, which must have a single thread.
pub fn exec(l: &Layout, argv: &[OsString], extra: &[String], fakeroot: bool) -> Result<()> {
    let Some((prog, rest)) = argv.split_first() else {
        bail!("nothing to run")
    };
    if !l.store().is_dir() {
        bail!(
            "the store at {} is missing (wiped?): run `pkg sync`",
            l.store().display()
        );
    }
    let mut first = Vec::new();
    if inside(l) {
        // The view is there already; only the extra packages are missing.
        first.extend(extra.iter().map(|p| format!("{p}/bin")));
        let hidden = extra.iter().any(|p| fs::symlink_metadata(p).is_err());
        if hidden {
            // SAFETY: geteuid cannot fail.
            unshare(unsafe { libc::geteuid() })?;
            let slash = Path::new("/");
            mount(
                Path::new("none"),
                slash,
                "",
                libc::MS_SLAVE | libc::MS_REC,
                b"",
            )?;
            overlay(&stores(l)?, Path::new("/nix/store"))?;
        }
        if fakeroot {
            fake_root()?;
        }
    } else {
        let layer = fhs::layer(l, extra)?;
        let cwd = std::env::current_dir().unwrap_or_else(|_| "/".into());
        let nix = fs::canonicalize(l.nix())?;
        let temporary = extra
            .iter()
            .any(|p| fs::symlink_metadata(l.store().join(base(p))).is_err());
        let stores = if temporary { stores(l)? } else { vec![] };
        enter(&layer, &nix, &stores, fakeroot)?;
        if std::env::set_current_dir(&cwd).is_err() {
            std::env::set_current_dir("/")?;
        }
    }
    first.push(BIN.to_owned());
    // Finds packages that are added while the view is open.
    first.push(l.shims().to_string_lossy().into_owned());
    let mut cmd = Command::new(prog);
    cmd.args(rest);
    let old = std::env::var("PATH").unwrap_or_default();
    let path = search_path(&first, &old);
    cmd.env("PATH", &path);
    if let Ok(v) = std::env::var("XDG_DATA_DIRS")
        && !v.is_empty()
    {
        let dirs = ["/usr/local/share".to_owned()];
        if !v.split(':').any(|d| d.trim_end_matches('/') == dirs[0]) {
            cmd.env("XDG_DATA_DIRS", search_path(&dirs, &v));
        }
    }
    for (k, v) in [
        ("LOCALE_ARCHIVE", "/usr/lib/locale/locale-archive"),
        ("NIX_SSL_CERT_FILE", "/etc/ssl/certs/ca-certificates.crt"),
    ] {
        if std::env::var_os(k).is_none() && Path::new(v).exists() {
            cmd.env(k, v);
        }
    }
    // Rusticl leaves out most GPUs unless they are named: AMD's and Intel's.
    if std::env::var_os("RUSTICL_ENABLE").is_none()
        && Path::new("/run/opengl-driver/etc/OpenCL/vendors/rusticl.icd").exists()
    {
        cmd.env("RUSTICL_ENABLE", "radeonsi,iris");
    }
    Err(cmd.exec()).with_context(|| format!("running {}", prog.to_string_lossy()))
}

/// Entry point for shims.
pub fn shim(l: &Layout, name: &str, args: Vec<OsString>) -> Result<()> {
    if fs::metadata(l.profiles().join("current")).is_err() {
        bail!("{name}: the store is missing (sgoinfre wiped or unreachable): run `pkg sync`");
    }
    let mut prog = format!("{BIN}/{name}");
    if inside(l) && !Path::new(&prog).exists() {
        prog = format!("{PROFILE}/bin/{name}");
    }
    let argv: Vec<OsString> = std::iter::once(prog.into()).chain(args).collect();
    exec(l, &argv, &[], false)
}

fn check(r: libc::c_int, what: impl FnOnce() -> String) -> Result<()> {
    if r == 0 {
        return Ok(());
    }
    Err(io::Error::last_os_error()).with_context(what)
}

fn cstring(s: &OsStr) -> Result<CString> {
    Ok(CString::new(s.as_bytes())?)
}

/// New user and mount namespaces in which we are `uid`.
fn unshare(uid: libc::uid_t) -> Result<()> {
    // SAFETY: these calls take no pointers.
    let gid = unsafe {
        let (me, gid) = (libc::geteuid(), libc::getegid());
        check(
            libc::unshare(libc::CLONE_NEWUSER | libc::CLONE_NEWNS),
            || "creating namespaces (see `pkg doctor`)".into(),
        )?;
        fs::write("/proc/self/setgroups", "deny")?;
        fs::write("/proc/self/uid_map", format!("{uid} {me} 1"))?;
        gid
    };
    let inner = if uid == 0 { 0 } else { gid };
    fs::write("/proc/self/gid_map", format!("{inner} {gid} 1"))?;
    Ok(())
}

fn mount(from: &Path, to: &Path, fs: &str, flags: libc::c_ulong, data: &[u8]) -> Result<()> {
    let (f, t) = (cstring(from.as_os_str())?, cstring(to.as_os_str())?);
    let (k, d) = (CString::new(fs)?, CString::new(data)?);
    // SAFETY: all pointers are valid C strings.
    let r = unsafe { libc::mount(f.as_ptr(), t.as_ptr(), k.as_ptr(), flags, d.as_ptr().cast()) };
    check(r, || {
        format!("mounting {} on {}", from.display(), to.display())
    })
}

fn bind(from: &Path, to: &Path) -> Result<()> {
    mount(from, to, "", libc::MS_BIND | libc::MS_REC, b"")
}

fn read_only(at: &Path) -> Result<()> {
    let flags = libc::MS_BIND | libc::MS_REMOUNT | libc::MS_RDONLY;
    // A user namespace may not drop the flags the mount has outside.
    let keep = libc::MS_NOSUID | libc::MS_NODEV | libc::MS_RELATIME;
    mount(Path::new("none"), at, "", flags | keep, b"").or_else(|_| {
        mount(
            Path::new("none"),
            at,
            "",
            flags | libc::MS_NOSUID | libc::MS_NODEV,
            b"",
        )
    })
}

/// Read-only union of directories, the first one on top.
fn overlay(dirs: &[PathBuf], to: &Path) -> Result<()> {
    mount(
        Path::new("overlay"),
        to,
        "overlay",
        libc::MS_RDONLY,
        &lowerdir(dirs),
    )
}

/// Mount options for overlayfs; these characters separate options and layers.
fn lowerdir(dirs: &[PathBuf]) -> Vec<u8> {
    let mut v = b"lowerdir=".to_vec();
    for (i, d) in dirs.iter().enumerate() {
        if i > 0 {
            v.push(b':');
        }
        for c in d.as_os_str().to_owned().into_vec() {
            if b"\\:,".contains(&c) {
                v.push(b'\\');
            }
            v.push(c);
        }
    }
    v
}

fn pivot(new: &CString, old: &CString) -> Result<()> {
    // SAFETY: both are valid C strings.
    let r = unsafe { libc::syscall(libc::SYS_pivot_root, new.as_ptr(), old.as_ptr()) };
    check(r as libc::c_int, || "changing the root directory".into())
}

/// Like `Path::join`, but for absolute paths.
fn under(root: &str, p: &Path) -> PathBuf {
    Path::new(root).join(p.strip_prefix("/").unwrap_or(p))
}

fn mkdir(p: &Path) -> Result<()> {
    fs::DirBuilder::new()
        .mode(0o755)
        .create(p)
        .with_context(|| format!("creating {}", p.display()))
}

/// The host's /run plus opengl-driver(-32). Entries are bound one by one,
/// because they have to stay writable.
fn run_with(drivers: &[(&str, PathBuf)], host: &Path, to: &Path) -> Result<()> {
    let flags = libc::MS_NOSUID | libc::MS_NODEV;
    mount(Path::new("tmpfs"), to, "tmpfs", flags, b"mode=0755")?;
    for e in fs::read_dir(host)? {
        let e = e?;
        let (kind, dest) = (e.file_type()?, to.join(e.file_name()));
        if kind.is_symlink() {
            symlink(fs::read_link(e.path())?, &dest)?;
        } else {
            if kind.is_dir() {
                mkdir(&dest)?;
            } else {
                fs::File::create(&dest)?;
            }
            // Services come and go.
            let _ = bind(&e.path(), &dest);
        }
    }
    for (name, driver) in drivers {
        let dest = to.join(name);
        if driver.is_dir() && !dest.exists() {
            mkdir(&dest)?;
            bind(driver, &dest)?;
        }
    }
    Ok(())
}

/// Moves this process into the view. With `stores`, /nix/store is their union.
fn enter(layer: &Layer, nix: &Path, stores: &[PathBuf], fakeroot: bool) -> Result<()> {
    // SAFETY: geteuid cannot fail.
    unshare(unsafe { libc::geteuid() })?;
    let (old, new) = ("/oldroot", "/newroot");
    let slash = Path::new("/");
    mount(
        Path::new("none"),
        slash,
        "",
        libc::MS_SLAVE | libc::MS_REC,
        b"",
    )?;
    // A scratch root from which both roots can be seen; the old /tmp is below it.
    let tmp = Path::new("/tmp");
    let flags = libc::MS_NOSUID | libc::MS_NODEV;
    mount(Path::new("tmpfs"), tmp, "tmpfs", flags, b"mode=0755")?;
    mkdir(&under("/tmp", Path::new(old)))?;
    mkdir(&under("/tmp", Path::new(new)))?;
    pivot(&c"/tmp".into(), &c"/tmp/oldroot".into())?;
    std::env::set_current_dir("/")?;
    let newroot = Path::new(new);
    mount(Path::new("tmpfs"), newroot, "tmpfs", flags, b"mode=0755")?;

    let host = |p: &Path| under(old, p);
    for e in fs::read_dir(old)? {
        let e = e?;
        let (name, kind) = (e.file_name(), e.file_type()?);
        let to = newroot.join(&name);
        if kind.is_symlink() {
            symlink(fs::read_link(e.path())?, &to)?;
        } else if kind.is_dir() && name != "nix" {
            mkdir(&to)?;
            if name != "usr" {
                bind(&e.path(), &to)?;
            }
        }
    }
    let store = newroot.join("nix");
    mkdir(&store)?;
    mount(&host(nix), &store, "", libc::MS_BIND, b"")?;
    read_only(&store)?;
    if !stores.is_empty() {
        let dirs: Vec<PathBuf> = stores.iter().map(|p| host(p)).collect();
        overlay(&dirs, &store.join("store"))?;
    }

    let existing =
        |v: &[PathBuf]| -> Vec<PathBuf> { v.iter().filter(|p| p.is_dir()).cloned().collect() };
    let (usr, local, etc) = ("/usr", "/usr/local", "/etc");
    let (over, pkgs) = (host(&layer.over()), host(&layer.usr()));
    let at = |p: &str| under(new, Path::new(p));
    overlay(
        &existing(&[over, host(Path::new(usr)), pkgs.clone()]),
        &at(usr),
    )?;
    if at(local).is_dir() {
        overlay(&existing(&[pkgs, host(Path::new(local))]), &at(local))?;
    }
    let layer_etc = host(&layer.etc());
    if layer_etc.is_dir() {
        overlay(&[host(Path::new(etc)), layer_etc], &at(etc))?;
    }
    let drivers = [
        ("opengl-driver", host(&layer.driver())),
        ("opengl-driver-32", host(&layer.driver32())),
    ];
    if drivers.iter().any(|(_, d)| d.is_dir()) {
        run_with(&drivers, &host(Path::new("/run")), &at("/run"))?;
    }
    read_only(newroot)?;

    std::env::set_current_dir(new)?;
    pivot(&c".".into(), &c".".into())?;
    // SAFETY: a valid C string.
    let r = unsafe { libc::umount2(c".".as_ptr(), libc::MNT_DETACH) };
    check(r, || "leaving the old root".into())?;
    std::env::set_current_dir("/")?;
    if fakeroot {
        fake_root()?;
    }
    Ok(())
}

/// Uid 0, in namespaces below the view's. The mounts that come down from the
/// view are locked there by the kernel: this root cannot make /nix writable,
/// nor unmount what covers the store.
fn fake_root() -> Result<()> {
    unshare(0)
}

/// Can this machine make views?
fn probe() -> Result<()> {
    // SAFETY: geteuid cannot fail.
    unshare(unsafe { libc::geteuid() })?;
    mount(
        Path::new("none"),
        Path::new("/"),
        "",
        libc::MS_SLAVE | libc::MS_REC,
        b"",
    )?;
    let dirs = ["/usr".into(), "/etc".into()];
    overlay(&dirs, Path::new("/tmp"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_are_prepended_once() {
        let new = ["/a".to_owned(), BIN.to_owned()];
        assert_eq!(
            search_path(&new, "/a:/usr/bin::/usr/local/bin"),
            "/a:/usr/local/bin:/usr/bin"
        );
        assert_eq!(search_path(&new, ""), "/a:/usr/local/bin");
    }

    #[test]
    fn layers_are_escaped() {
        let v = lowerdir(&["/a:b".into(), "/c,d".into()]);
        assert_eq!(v, br"lowerdir=/a\:b:/c\,d");
    }

    #[test]
    fn under_keeps_the_root() {
        assert_eq!(under("/old", Path::new("/a/b")), Path::new("/old/a/b"));
    }
}
