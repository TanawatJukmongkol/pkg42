//! Fetching flake inputs and tarballs into the local source cache.
use crate::core::flakeref::{Attrs, FlakeRef, Kind, is_rev};
use crate::http::decompress;
use crate::nar;
use crate::store::{mkdirs, sri};
use crate::sys::Sys;
use anyhow::{Context, Result, anyhow, bail};
use nix_compat::nixhash::{HashAlgo, NixHash};
use nix_compat::store_path::{StorePath, StorePathName, build_ca_path};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::fs;
use std::io::{BufReader, Read};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};

/// A source tree in the cache.
#[derive(Clone, Debug)]
pub struct Tree {
    pub path: StorePath,
    pub locked: Attrs,
}

pub fn source_path(nar_hash: &[u8; 32]) -> StorePath {
    let name = StorePathName::from_str("source").expect("valid name");
    build_ca_path(name, true, &NixHash::Sha256(*nar_hash), [], false).to_owned()
}

pub fn parse_sha256(s: &str) -> Result<[u8; 32]> {
    match NixHash::from_str(s, Some(HashAlgo::Sha256)).with_context(|| format!("bad hash '{s}'"))? {
        NixHash::Sha256(h) => Ok(h),
        _ => bail!("'{s}' is not a sha256 hash"),
    }
}

/// Scratch directory, removed on drop. Its lock dies with the process, so the
/// directories of killed processes are recognised and removed by the next one.
pub struct Scratch(pub PathBuf, #[allow(dead_code)] fs::File);

impl Scratch {
    pub fn new(parent: &Path) -> Result<Self> {
        static N: AtomicU32 = AtomicU32::new(0);
        mkdirs(parent)?;
        // Held while creating, so that nobody sees a directory without its lock.
        let gate = lock_file(&parent.join(".lock"), libc::LOCK_EX)?;
        sweep(parent);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let p = parent.join(format!(".tmp-{}-{n}", std::process::id()));
        nar::remove_tree(&p)?;
        fs::create_dir(&p).with_context(|| format!("creating {}", p.display()))?;
        let lock = lock_file(&p.join(".lock"), libc::LOCK_EX | libc::LOCK_NB)?;
        drop(gate);
        Ok(Self(p, lock))
    }
}

pub(crate) fn lock_file(p: &Path, how: libc::c_int) -> Result<fs::File> {
    let f = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(p)
        .with_context(|| format!("opening {}", p.display()))?;
    // SAFETY: `f` is an open file descriptor.
    if unsafe { libc::flock(f.as_raw_fd(), how) } != 0 {
        return Err(std::io::Error::last_os_error())
            .with_context(|| format!("locking {}", p.display()));
    }
    Ok(f)
}

/// Removes scratch directories whose owner is dead.
fn sweep(parent: &Path) {
    for e in fs::read_dir(parent).into_iter().flatten().flatten() {
        let p = e.path();
        if e.file_name().to_string_lossy().starts_with(".tmp-")
            && lock_file(&p.join(".lock"), libc::LOCK_EX | libc::LOCK_NB).is_ok()
        {
            let _ = nar::remove_tree(&p);
        }
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = nar::remove_tree(&self.0);
    }
}

/// Moves a tree into the source cache under its content address.
fn intern(sys: &Sys, dir: &Path, expect: Option<&str>) -> Result<([u8; 32], StorePath)> {
    let hash = nar::summarise(dir, &None, &BTreeSet::new())?.hash;
    if let Some(e) = expect
        && parse_sha256(e)? != hash
    {
        bail!("hash mismatch: expected {e}, got {}", sri(&hash));
    }
    let sp = source_path(&hash);
    let dest = sys.layout.sources().join(sp.to_string());
    // Sources are trusted by name, so a power cut must not leave empty files behind.
    let d = fs::File::open(dir)?;
    // SAFETY: `d` is an open file descriptor.
    if unsafe { libc::syncfs(d.as_raw_fd()) } != 0 {
        return Err(std::io::Error::last_os_error()).context("writing the source to disk");
    }
    if let Err(e) = fs::rename(dir, &dest)
        && !dest.exists()
    {
        return Err(e).with_context(|| format!("installing {}", dest.display()));
    }
    Ok((hash, sp))
}

/// Fetches whatever `r` points at, pinning it if necessary.
pub fn tree(sys: &Sys, r: &FlakeRef) -> Result<Tree> {
    if let Some(h) = &r.nar_hash {
        let sp = source_path(&parse_sha256(h)?);
        if sys.layout.sources().join(sp.to_string()).exists() {
            return Ok(Tree {
                path: sp,
                locked: r.to_attrs(),
            });
        }
    }
    let tmp = Scratch::new(&sys.layout.sources())?;
    let mut pinned = r.clone();
    pinned.reference = None;
    let (dir, modified) = match &r.kind {
        Kind::Indirect { id } => return tree(sys, &registry(sys, id, r)?),
        Kind::Path { path } => {
            let src = Path::new(path);
            let dir = tmp.0.join("t");
            nar::copy_canonical(src, &tracked(src)?, &dir)?;
            (dir, 1)
        }
        Kind::Tarball { url } => {
            crate::ui::note(&format!("fetching {url}"));
            untar(sys, url, &tmp.0)?
        }
        Kind::Forge { .. } => {
            let rev = match &r.rev {
                Some(r) => r.clone(),
                None => ls_remote(&r.clone_url().expect("forge"), r.reference.as_deref())?,
            };
            let url = r.archive_url(&rev).expect("forge");
            crate::ui::note(&format!("fetching {url}"));
            pinned.rev = Some(rev);
            untar(sys, &url, &tmp.0)?
        }
        Kind::Git { url, submodules } => {
            let rev = match &r.rev {
                Some(r) => r.clone(),
                None => ls_remote(url, r.reference.as_deref())?,
            };
            crate::ui::note(&format!("fetching {url} at {rev}"));
            pinned.reference = r.reference.clone();
            let out = checkout(url, &rev, r.reference.as_deref(), *submodules, &tmp.0)?;
            pinned.rev = Some(rev);
            out
        }
    };
    let (hash, path) = intern(sys, &dir, r.nar_hash.as_deref())
        .with_context(|| format!("fetching {}", Value::Object(r.to_attrs())))?;
    let mut locked = pinned.to_attrs();
    locked.insert("narHash".into(), json!(sri(&hash)));
    locked.insert("lastModified".into(), json!(modified));
    Ok(Tree { path, locked })
}

/// Resolves the revision of a remote reference without downloading it.
pub fn remote_rev(r: &FlakeRef) -> Result<Option<String>> {
    match (&r.rev, r.clone_url()) {
        (Some(rev), _) => Ok(Some(rev.clone())),
        (None, Some(url)) => ls_remote(&url, r.reference.as_deref()).map(Some),
        _ => Ok(None),
    }
}

/// Git repositories contribute their tracked files only, like Nix does.
fn tracked(src: &Path) -> Result<nar::Keep> {
    if !src.join(".git").exists() {
        return Ok(None);
    }
    let out = git(&["ls-files", "-z", "--cached"])
        .current_dir(src)
        .output()?;
    if !out.status.success() {
        bail!(
            "git ls-files failed in {}: {}",
            src.display(),
            String::from_utf8_lossy(&out.stderr)
        );
    }
    Ok(Some(
        out.stdout
            .split(|b| *b == 0)
            .filter(|s| !s.is_empty())
            .flat_map(|f| {
                let p = nar::os(f);
                p.ancestors()
                    .map(Path::to_path_buf)
                    .filter(|a| !a.as_os_str().is_empty())
                    .collect::<Vec<_>>()
            })
            .collect(),
    ))
}

fn git(args: &[&str]) -> Command {
    let mut c = Command::new("git");
    c.args([
        "-c",
        "core.autocrlf=false",
        "-c",
        "core.hooksPath=/dev/null",
        "-c",
        "advice.detachedHead=false",
    ])
    .args(args)
    .env("GIT_TERMINAL_PROMPT", "0")
    .env("GIT_ALLOW_PROTOCOL", "https:http:ssh:git:file")
    .stdin(Stdio::null());
    c
}

fn run_git(dir: &Path, args: &[&str]) -> Result<()> {
    let out = git(args).current_dir(dir).output().context("running git")?;
    if !out.status.success() {
        bail!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

/// Resolves a branch or tag. Unlike the GitHub API this has no shared rate limit.
fn ls_remote(url: &str, reference: Option<&str>) -> Result<String> {
    let want = reference.unwrap_or("HEAD");
    let out = git(&["ls-remote", "--", url, want, &format!("{want}^{{}}")])
        .output()
        .context("running git")?;
    if !out.status.success() {
        bail!(
            "cannot read {url} (missing, private or unreachable): {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    pick_ref(&String::from_utf8_lossy(&out.stdout), want)
        .ok_or_else(|| anyhow!("{url} has no branch or tag '{want}'"))
}

/// Chooses the revision for `want` from `git ls-remote` output.
fn pick_ref(listing: &str, want: &str) -> Option<String> {
    let refs: Vec<(&str, &str)> = listing.lines().filter_map(|l| l.split_once('\t')).collect();
    [
        want.to_owned(),
        format!("refs/heads/{want}"),
        format!("refs/tags/{want}^{{}}"),
        format!("refs/tags/{want}"),
    ]
    .iter()
    .find_map(|n| refs.iter().find(|(_, r)| r == n))
    .map(|(rev, _)| (*rev).to_owned())
    .filter(|r| is_rev(r))
}

fn checkout(
    url: &str,
    rev: &str,
    reference: Option<&str>,
    submodules: bool,
    tmp: &Path,
) -> Result<(PathBuf, i64)> {
    let dir = tmp.join("t");
    fs::create_dir(&dir)?;
    run_git(&dir, &["init", "-q"])?;
    if !is_rev(rev) {
        bail!("'{rev}' is not a full git revision");
    }
    // Most servers serve a bare revision; otherwise fetch the branch with history.
    if run_git(&dir, &["fetch", "-q", "--depth=1", "--", url, rev]).is_err() {
        run_git(
            &dir,
            &["fetch", "-q", "--", url, reference.unwrap_or("HEAD")],
        )?;
    }
    run_git(&dir, &["checkout", "-q", rev])?;
    if submodules {
        run_git(
            &dir,
            &[
                "submodule",
                "-q",
                "update",
                "--init",
                "--recursive",
                "--depth=1",
            ],
        )?;
    }
    let out = git(&["log", "-1", "--format=%ct"])
        .current_dir(&dir)
        .output()?;
    let time = String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse()
        .unwrap_or(1);
    drop_git_dirs(&dir)?;
    Ok((dir, time))
}

fn drop_git_dirs(d: &Path) -> Result<()> {
    for e in fs::read_dir(d)? {
        let e = e?;
        if e.file_name() == ".git" {
            nar::remove_tree(&e.path())?;
        } else if e.file_type()?.is_dir() {
            drop_git_dirs(&e.path())?;
        }
    }
    Ok(())
}

/// Reader that detects the compression of a tarball by its magic bytes.
fn detect(r: Box<dyn Read + Send>) -> Result<Box<dyn Read + Send>> {
    let mut r = BufReader::with_capacity(256 << 10, r);
    let mut head = Vec::new();
    (&mut r).take(6).read_to_end(&mut head)?;
    let kind = match head.as_slice() {
        [0x1f, 0x8b, ..] => "gz",
        [0xfd, b'7', b'z', b'X', b'Z', 0] => "xz",
        [0x28, 0xb5, 0x2f, 0xfd, ..] => "zst",
        [b'B', b'Z', b'h', ..] => "bz2",
        [b'P', b'K', ..] => bail!("zip archives are not supported"),
        _ => "none",
    };
    decompress(kind, std::io::Cursor::new(head).chain(r))
}

/// Unpacks a tarball and returns its single top-level directory.
pub fn untar(sys: &Sys, url: &str, tmp: &Path) -> Result<(PathBuf, i64)> {
    let body: Box<dyn Read + Send> = match url.strip_prefix("file://") {
        Some(p) => Box::new(fs::File::open(p).with_context(|| format!("opening {p}"))?),
        None => sys.http.need(url)?,
    };
    let dir = tmp.join("u");
    fs::create_dir(&dir)?;
    let mut ar = tar::Archive::new(detect(body)?);
    ar.set_preserve_mtime(false);
    let mut newest = 1i64;
    for e in ar.entries()? {
        let mut e = e.with_context(|| format!("reading {url}"))?;
        newest = newest.max(e.header().mtime().unwrap_or(1) as i64);
        // Refuses entries that would escape `dir`.
        e.unpack_in(&dir)
            .with_context(|| format!("unpacking {url}"))?;
    }
    let mut top = fs::read_dir(&dir)?
        .map(|e| Ok(e?.path()))
        .collect::<Result<Vec<_>>>()?;
    match (top.pop(), top.is_empty()) {
        (Some(d), true) if d.is_dir() => Ok((d, newest)),
        _ => bail!("{url} does not contain a single top-level directory"),
    }
}

/// Looks an id up in the global flake registry (cached for a day).
fn registry(sys: &Sys, id: &str, r: &FlakeRef) -> Result<FlakeRef> {
    let f = sys.layout.cache.join("flake-registry.json");
    let fresh = fs::metadata(&f)
        .and_then(|m| m.modified())
        .is_ok_and(|t| t.elapsed().is_ok_and(|e| e.as_secs() < 86400));
    if !fresh {
        let text = sys
            .http
            .text("https://channels.nixos.org/flake-registry.json")?
            .context("flake registry not found")?;
        mkdirs(&sys.layout.cache)?;
        crate::store::write_atomic(&f, text.as_bytes())?;
    }
    let reg: Value = serde_json::from_slice(&fs::read(&f)?)?;
    let to = reg["flakes"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|e| e["from"]["id"] == id)
        .and_then(|e| e["to"].as_object())
        .ok_or_else(|| {
            anyhow!("'{id}' is neither an input of your flake nor in the flake registry")
        })?;
    let mut out = FlakeRef::from_attrs(to)?;
    out.reference = r.reference.clone().or(out.reference);
    out.rev = r.rev.clone().or(out.rev);
    out.dir = r.dir.clone().or(out.dir);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefers_branches_and_peels_tags() {
        let (a, b, c) = ("a".repeat(40), "b".repeat(40), "c".repeat(40));
        let l = format!("{a}\trefs/tags/v1\n{b}\trefs/tags/v1^{{}}\n{c}\trefs/heads/dev/v1\n");
        assert_eq!(pick_ref(&l, "v1"), Some(b));
        assert_eq!(
            pick_ref(&format!("{c}\trefs/heads/v1\n{a}\trefs/tags/v1\n"), "v1"),
            Some(c)
        );
        assert_eq!(pick_ref("", "v1"), None);
    }

    #[test]
    fn source_paths_match_nix() {
        // nixpkgs 91050ea1e57e, as computed by Nix (snix test vector)
        let h = parse_sha256("1hf6cgaci1n186kkkjq106ryf8mmlq9vnwgfwh625wa8hfgdn4dm").unwrap();
        assert_eq!(
            source_path(&h).to_absolute_path(),
            "/nix/store/7adgvk5zdfq4pwrhsm3n9lzypb12gw0g-source"
        );
    }
}
