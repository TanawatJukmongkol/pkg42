//! The FHS view: installed packages as a normal Linux system shows them.
//!
//! `layer` prepares what `runner` mounts over the host's directories. It lives
//! on goinfre, holds little more than links into /nix/store, and can be made
//! again at any time.
use crate::core::ldcache;
use crate::core::profile::{self, Kind, Tree};
use crate::core::{elf, elf::Library};
use crate::fetch::Scratch;
use crate::generation::{self as gens, Manifest};
use crate::layout::Layout;
use crate::nar;
use crate::store::mkdirs;
use crate::vfs;
use anyhow::{Context, Result};
use nix_compat::nixhash::Sha256;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::os::unix::fs::{FileExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

/// The loader from `loader/ld.rs`.
const LOADER: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/ld.so"));
/// Increase when the contents of layers change.
const LAYOUT: u32 = 1;
const HOST_CACHE: &str = "/etc/ld.so.cache";
/// Programs read their translations from their own store path, and there are many.
const SKIP: [&str; 1] = ["share/locale"];

/// A prepared layer. Any of these directories may be missing.
pub struct Layer(PathBuf);

impl Layer {
    /// Links in the path would not work from inside a view under construction.
    fn open(p: &Path) -> Result<Self> {
        Ok(Self(fs::canonicalize(p)?))
    }
    /// On top of the host's /usr.
    pub fn over(&self) -> PathBuf {
        self.0.join("over")
    }
    /// Below the host's /usr, above its /usr/local.
    pub fn usr(&self) -> PathBuf {
        self.0.join("usr")
    }
    /// Below the host's /etc.
    pub fn etc(&self) -> PathBuf {
        self.0.join("etc")
    }
    /// Replaces the etc directory of the Nix glibc whose name is in `glibc`.
    pub fn glibc_etc(&self) -> PathBuf {
        self.0.join("glibc-etc")
    }
    pub fn glibc(&self) -> Option<String> {
        fs::read_to_string(self.0.join("glibc")).ok()
    }
}

/// The layer for the active generation plus `extra` packages.
pub fn layer(l: &Layout, extra: &[String]) -> Result<Layer> {
    // After a kill only one of the two markers may be right.
    let mut gen_ids = gens::active(l)
        .into_iter()
        .chain(gens::current(l))
        .peekable();
    let m = match gen_ids.peek().copied() {
        Some(n) => gen_ids
            .find_map(|n| gens::manifest(l, n).ok())
            .map_or_else(|| gens::manifest(l, n), Ok)?,
        None => Manifest::default(),
    };
    let mut seen = BTreeSet::new();
    let paths: Vec<String> = extra
        .iter()
        .chain(&m.paths)
        .filter(|p| seen.insert(*p))
        .cloned()
        .collect();
    // Anything the result depends on.
    let host = fs::metadata(HOST_CACHE).map_or((0, 0, 0), |m| (m.mtime(), m.mtime_nsec(), m.len()));
    let key = Sha256::digest_display(format_args!(
        "{LAYOUT}|{:x}|{host:?}|{paths:?}|{:?}",
        Sha256::digest_bytes(LOADER),
        m.loader
    ));
    let dest = l.views().join(format!("{key:.32x}"));
    if dest.is_dir() {
        return Layer::open(&dest);
    }
    let tmp = Scratch::new(&l.views())?;
    let dir = tmp.0.join("layer");
    fs::create_dir(&dir)?;
    links(l, &paths, &dir)?;
    if !m.loader.is_empty() {
        loader(l, &m.loader, &paths, &dir).context("preparing the loader")?;
    }
    match fs::rename(&dir, &dest) {
        // Another process was faster.
        Err(_) if dest.is_dir() => {}
        r => r.with_context(|| format!("creating {}", dest.display()))?,
    }
    Layer::open(&dest)
}

/// Host path of something in the store.
fn host(l: &Layout, p: &str) -> io::Result<PathBuf> {
    let store = l.store();
    vfs::resolve(Path::new(p), true, |b| Ok(store.join(b)))
}

fn ls(d: &Path) -> io::Result<Vec<String>> {
    let mut v = fs::read_dir(d)?
        .map(|e| Ok(e?.file_name().to_string_lossy().into_owned()))
        .collect::<io::Result<Vec<_>>>()?;
    v.sort();
    Ok(v)
}

/// Links to everything in `paths`, in `dir`/usr and `dir`/etc. Directories the
/// host has too are real ones, so that overlayfs merges them.
fn links(l: &Layout, paths: &[String], dir: &Path) -> Result<()> {
    const TOP: [&str; 7] = ["bin", "etc", "include", "lib", "libexec", "sbin", "share"];
    let stat = |p: &str| -> Result<Kind> {
        Ok(match host(l, p).and_then(fs::metadata) {
            Ok(md) if md.is_dir() => Kind::Dir,
            _ => Kind::Leaf,
        })
    };
    let list = |p: &str| -> Result<Vec<String>> {
        // /nix/store/x has four components.
        let top = Path::new(p).components().count() == 4;
        let mut v = ls(&host(l, p)?)?;
        v.retain(|n| !top || TOP.contains(&n.as_str()));
        v.retain(|n| {
            !SKIP
                .iter()
                .any(|s| format!("{p}/{n}").ends_with(&format!("/{s}")))
        });
        Ok(v)
    };
    let real = |at: &str| {
        let is_dir = |p: String| fs::metadata(p).is_ok_and(|m| m.is_dir());
        at.is_empty()
            || SKIP.iter().any(|s| s.starts_with(&format!("{at}/")))
            || match at.strip_prefix("etc") {
                Some(_) => is_dir(format!("/{at}")),
                None => is_dir(format!("/usr/{at}")) || is_dir(format!("/usr/local/{at}")),
            }
    };
    let roots: Vec<String> = paths
        .iter()
        .filter(|p| matches!(stat(p), Ok(Kind::Dir)))
        .cloned()
        .collect();
    // `activate` has reported conflicts already.
    let tree = profile::merge("", &roots, &stat, &list, &mut Vec::new(), &real)?;
    let Tree::Dir(mut tree) = tree else {
        return Ok(());
    };
    if let Some(etc) = tree.remove("etc") {
        gens::write_tree(&etc, &dir.join("etc"))?;
    }
    gens::write_tree(&Tree::Dir(tree), &dir.join("usr"))
}

fn read_library(p: &Path) -> Option<Library> {
    let f = fs::File::open(p).ok()?;
    elf::library(|off, n| {
        let mut b = vec![0; n];
        let mut got = 0;
        while got < n {
            match f.read_at(&mut b[got..], off + got as u64)? {
                0 => break,
                k => got += k,
            }
        }
        b.truncate(got);
        Ok(b)
    })
    .ok()?
}

/// Libraries in the lib directories of `paths`, by soname. Earlier ones win.
fn libraries<'a>(
    l: &Layout,
    paths: impl Iterator<Item = &'a String>,
) -> BTreeMap<String, (String, Library)> {
    let mut found = BTreeMap::new();
    for p in paths {
        let dir = format!("{p}/lib");
        let names = host(l, &dir).and_then(|d| ls(&d)).unwrap_or_default();
        let mut seen = BTreeSet::new();
        for name in names {
            let is_lib = name.starts_with("lib") || name.starts_with("ld-linux");
            if !is_lib || !(name.ends_with(".so") || name.contains(".so.")) {
                continue;
            }
            let path = format!("{dir}/{name}");
            // Several names for one file.
            let Ok(file) = host(l, &path) else { continue };
            if !seen.insert(file.clone()) {
                continue;
            }
            let Some(lib) = read_library(&file) else {
                continue;
            };
            let soname = lib.soname.clone().unwrap_or(name);
            let by_soname = format!("{dir}/{soname}");
            let path = match host(l, &by_soname) {
                Ok(f) if f.exists() => by_soname,
                _ => path,
            };
            found.entry(soname).or_insert((path, lib));
        }
    }
    found
}

/// Installs the loader and what it needs to know.
fn loader(l: &Layout, libs: &[String], paths: &[String], dir: &Path) -> Result<()> {
    const LD: &str = "ld-linux-x86-64.so.2";
    let Some(glibc) = libs
        .iter()
        .find(|p| host(l, &format!("{p}/lib/{LD}")).is_ok_and(|f| f.exists()))
    else {
        eprintln!("warning: no glibc in the flake's `loader` list: not using it");
        return Ok(());
    };
    let nix = libraries(l, libs.iter().chain(paths));
    let mut cache = ldcache::parse(&fs::read(HOST_CACHE).unwrap_or_default());
    let mut only_nix = format!("{glibc}/lib/{LD}\n");
    for (soname, (_, lib)) in &nix {
        match cache.get(soname).and_then(|p| read_library(Path::new(p))) {
            None => only_nix += &format!("{soname}\n"),
            Some(h) => {
                for v in lib.versions.difference(&h.versions) {
                    only_nix += &format!("{soname}:{v}\n");
                }
            }
        }
    }
    cache.extend(nix.into_iter().map(|(s, (path, _))| (s, path)));

    let over = dir.join("over");
    mkdirs(&over.join("lib64"))?;
    mkdirs(&over.join("lib/pkg42"))?;
    let ld = over.join("lib64").join(LD);
    fs::write(&ld, LOADER)?;
    fs::set_permissions(&ld, fs::Permissions::from_mode(0o755))?;
    fs::write(over.join("lib/pkg42/loader"), only_nix)?;
    // The linker script of the host's libc names the loader, and the host's
    // compiler must go on linking against the host's.
    const SCRIPT: &str = "lib/x86_64-linux-gnu/libc.so";
    if let Ok(s) = fs::read_to_string(Path::new("/usr").join(SCRIPT)) {
        mkdirs(&over.join("lib/x86_64-linux-gnu"))?;
        let host_ld = format!("/usr/lib/x86_64-linux-gnu/{LD}");
        fs::write(
            over.join(SCRIPT),
            s.replace(&format!("/lib64/{LD}"), &host_ld),
        )?;
    }

    let etc = dir.join("glibc-etc");
    fs::create_dir(&etc)?;
    let old = host(l, &format!("{glibc}/etc"))?;
    for n in ls(&old)? {
        if n != "ld.so.cache" && old.join(&n).is_file() {
            fs::write(etc.join(&n), fs::read(old.join(&n))?)?;
        }
    }
    fs::write(etc.join("ld.so.cache"), ldcache::render(&cache))?;
    fs::write(dir.join("glibc"), glibc.trim_start_matches("/nix/store/"))?;
    Ok(())
}

/// Removes layers that neither the current generation nor a running program uses.
pub fn sweep(l: &Layout) -> Result<()> {
    let Ok(dir) = fs::read_dir(l.views()) else {
        return Ok(());
    };
    let current = layer(l, &[])?.0;
    let mounts: Vec<String> = fs::read_dir("/proc")?
        .flatten()
        .filter_map(|e| fs::read_to_string(e.path().join("mountinfo")).ok())
        .collect();
    for e in dir {
        let name = e?.file_name().to_string_lossy().into_owned();
        // Scratch directories take care of themselves.
        let p = fs::canonicalize(l.views())?.join(&name);
        if !name.starts_with('.') && p != current && !mounts.iter().any(|m| m.contains(&name)) {
            nar::remove_tree(&p)?;
        }
    }
    Ok(())
}
