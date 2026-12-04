//! Profiles, generations and shims.
use crate::core::profile::{self, Conflict, Kind, Tree};
use crate::flake::{GcSettings, Package};
use crate::homeless::Home;
use crate::layout::Layout;
use crate::nar;
use crate::own;
use crate::store::{mkdirs, write_atomic};
use crate::vfs;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

/// Config files that make a generation reproducible.
pub const CONFIG_FILES: [&str; 3] = ["flake.nix", "flake.lock", "packages.json"];

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Manifest {
    /// Store paths, highest priority first.
    pub paths: Vec<String>,
    pub names: Vec<String>,
    /// Libraries for programs that were not built by Nix.
    #[serde(default)]
    pub loader: Vec<String>,
    /// Graphics drivers, if a package uses them.
    #[serde(default)]
    pub drivers: Vec<String>,
    /// 32-bit graphics drivers, if a 32-bit package uses them.
    #[serde(default)]
    pub drivers32: Vec<String>,
    /// Variables for shells.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Garbage collection settings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gc: Option<GcSettings>,
    /// homeless-mgr: files and overlays in the view.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub homeless: Option<Home>,
}

impl Manifest {
    /// Everything that must stay in the store.
    pub fn roots(&self) -> impl Iterator<Item = &String> {
        self.paths
            .iter()
            .chain(&self.loader)
            .chain(&self.drivers)
            .chain(&self.drivers32)
            .chain(self.homeless.iter().flat_map(|h| &h.paths))
    }
    pub fn of(packages: &[Package]) -> Self {
        let paths = |loader: bool, driver: bool, driver32: bool| {
            let mut seen = BTreeSet::new();
            packages
                .iter()
                .filter(|p| (p.loader, p.driver, p.driver32) == (loader, driver, driver32))
                .filter(|p| p.homeless.is_none())
                .flat_map(Package::installed)
                .filter(|p| seen.insert(p.clone()))
                .collect()
        };
        Self {
            paths: paths(false, false, false),
            names: packages
                .iter()
                .filter(|p| p.is_package())
                .map(|p| p.name.clone())
                .collect(),
            loader: paths(true, false, false),
            drivers: paths(false, true, false),
            drivers32: paths(false, false, true),
            env: packages
                .iter()
                .filter_map(|p| p.vars.clone())
                .flatten()
                .collect(),
            gc: packages.iter().find_map(|p| p.gc),
            homeless: Home::of(packages),
        }
    }
}

/// Complete generations. The manifest is written last and deleted first.
pub fn list(l: &Layout) -> Result<Vec<u32>> {
    let mut v: Vec<u32> = match fs::read_dir(l.generations()) {
        Ok(d) => d
            .filter_map(|e| e.ok()?.file_name().to_str()?.parse().ok())
            .filter(|n: &u32| manifest(l, *n).is_ok())
            .collect(),
        Err(e) if e.kind() == io::ErrorKind::NotFound => vec![],
        Err(e) => return Err(e.into()),
    };
    v.sort_unstable();
    Ok(v)
}

pub fn current(l: &Layout) -> Option<u32> {
    fs::read_to_string(l.state.join("current"))
        .ok()?
        .trim()
        .parse()
        .ok()
}

pub fn manifest(l: &Layout, n: u32) -> Result<Manifest> {
    let f = l.generations().join(n.to_string()).join("manifest.json");
    let s = fs::read(&f).with_context(|| format!("generation {n} does not exist"))?;
    Ok(serde_json::from_slice(&s)?)
}

/// Records a generation in home; returns its number. Reuses the current one if
/// nothing changed.
pub fn record(l: &Layout, m: &Manifest) -> Result<u32> {
    if let Some(n) = current(l)
        && manifest(l, n).ok().as_ref() == Some(m)
    {
        save_config(l, n)?;
        return Ok(n);
    }
    let n = profile::next_generation(&list(l)?);
    // Left by a killed run, if it exists.
    nar::remove_tree(&l.generations().join(n.to_string()))?;
    mkdirs(&l.generations().join(n.to_string()))?;
    save_config(l, n)?;
    let f = l.generations().join(n.to_string()).join("manifest.json");
    write_atomic(&f, &serde_json::to_vec_pretty(m)?)?;
    Ok(n)
}

fn save_config(l: &Layout, n: u32) -> Result<()> {
    let dir = l.generations().join(n.to_string());
    for f in CONFIG_FILES {
        if let Ok(data) = fs::read(l.config.join(f)) {
            write_atomic(&dir.join(f), &data)?;
        }
    }
    Ok(())
}

/// Puts a generation's config back, keeping `.bak` copies of edited files.
pub fn restore_config(l: &Layout, n: u32) -> Result<()> {
    let dir = l.generations().join(n.to_string());
    for f in CONFIG_FILES {
        let Ok(data) = fs::read(dir.join(f)) else {
            continue;
        };
        let dest = l.config.join(f);
        if let Ok(old) = fs::read(&dest)
            && old != data
        {
            write_atomic(&l.config.join(format!("{f}.bak")), &old)?;
        }
        write_atomic(&dest, &data)?;
    }
    Ok(())
}

/// Builds the profile tree of a generation and switches to it.
pub fn activate(l: &Layout, n: u32, m: &Manifest) -> Result<usize> {
    let store = l.store();
    let host = |p: &str, follow: bool| vfs::resolve(Path::new(p), follow, |b| Ok(store.join(b)));
    let stat = |p: &str| -> Result<Kind> {
        // Dangling links are kept as they are.
        Ok(match host(p, true).and_then(fs::metadata) {
            Ok(md) if md.is_dir() => Kind::Dir,
            _ => Kind::Leaf,
        })
    };
    let list = |p: &str| -> Result<Vec<String>> {
        let top = Path::new(p).components().count() == 4;
        let mut v = fs::read_dir(host(p, true)?)?
            .map(|e| Ok(e?.file_name().to_string_lossy().into_owned()))
            .collect::<Result<Vec<_>>>()?;
        v.retain(|n| !top || ["bin", "etc", "share"].contains(&n.as_str()));
        v.sort();
        Ok(v)
    };
    // Packages that are a single file (or nothing at all) have no tree to merge.
    let roots: Vec<String> = m
        .paths
        .iter()
        .filter(|p| matches!(stat(p), Ok(Kind::Dir)))
        .cloned()
        .collect();
    let mut conflicts = Vec::new();
    let tree = profile::merge("", &roots, &stat, &list, &mut conflicts, &str::is_empty)?;
    for Conflict {
        path,
        kept,
        dropped,
    } in &conflicts
    {
        eprintln!("warning: {path}: using {kept}, ignoring {dropped}");
    }

    mkdirs(&l.profiles())?;
    // Always a fresh directory: the profile in use is never touched.
    let old = profile_dirs(l, n)?;
    let name = (0..)
        .map(|i| format!("gen-{n}.{i}"))
        .find(|s| !old.contains(s))
        .expect("infinite");
    let dest = l.profiles().join(&name);
    write_tree(&tree, &dest)?;
    let link = l.profiles().join(".tmp-current");
    let _ = fs::remove_file(&link);
    symlink(&name, &link)?;
    fs::rename(&link, l.profiles().join("current"))?;
    for o in old {
        nar::remove_tree(&l.profiles().join(o))?;
    }
    mkdirs(&l.state)?;
    write_atomic(&l.state.join("current"), n.to_string().as_bytes())?;

    let bins: BTreeSet<String> = match fs::read_dir(dest.join("bin")) {
        Ok(d) => d
            .map(|e| Ok(e?.file_name().to_string_lossy().into_owned()))
            .collect::<Result<_>>()?,
        // A single provider: bin is one link into the store.
        Err(_) => match &tree {
            Tree::Dir(d) => match d.get("bin") {
                Some(Tree::Link(t)) => list(t)?.into_iter().collect(),
                _ => BTreeSet::new(),
            },
            Tree::Link(_) => BTreeSet::new(),
        },
    };
    shims(&l.shims(), &bins)?;
    // A desktop without launchers is no reason to fail.
    if let Err(e) = crate::desktop::install(l, m, &bins) {
        eprintln!("warning: launchers for the desktop: {e:#}");
    }
    if let Err(e) = crate::desktop::login(l) {
        eprintln!("warning: commands for the desktop: {e:#}");
    }
    Ok(bins.len())
}

/// Profile directories of generation `n`, including ones left by killed runs.
fn profile_dirs(l: &Layout, n: u32) -> Result<Vec<String>> {
    match fs::read_dir(l.profiles()) {
        Ok(d) => Ok(d
            .filter_map(|e| e.ok()?.file_name().into_string().ok())
            .filter(|s| profile::generation_of(s) == Some(n))
            .collect()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(vec![]),
        Err(e) => Err(e.into()),
    }
}

/// Generation whose profile programs see. Differs from `current` if a run was
/// killed between updating the two.
pub fn active(l: &Layout) -> Option<u32> {
    profile::generation_of(fs::read_link(l.profiles().join("current")).ok()?.to_str()?)
}

pub fn write_tree(t: &Tree, at: &Path) -> Result<()> {
    match t {
        Tree::Link(target) => symlink(target, at)?,
        Tree::Dir(d) => {
            fs::create_dir(at)?;
            for (n, c) in d {
                write_tree(c, &at.join(n))?;
            }
        }
    }
    Ok(())
}

/// One link per command, all pointing at this executable, which looks at argv[0].
fn shims(dir: &Path, names: &BTreeSet<String>) -> Result<()> {
    mkdirs(dir)?;
    // For direnv's `use flake`, if the profile has no Nix of its own.
    let mut names = names.clone();
    names.insert("nix".into());
    names.remove(own::OLD_COMMAND);
    // The copy in home, if pkg42 is installed by itself: `pkg`, or `pkg42` while
    // the profile still has a pkg42 from before the rename. That one is kept
    // until a new one is installed, and `pkg` leads to it.
    let ours = |n: &str| {
        let p = dir.join(n);
        fs::read_link(&p).is_ok_and(|t| t.starts_with("../self")) && p.exists()
    };
    let (exe, own) = if ours(own::COMMAND) {
        (dir.join(own::COMMAND), own::COMMAND)
    } else if ours(own::OLD_COMMAND) {
        names.insert(own::COMMAND.into());
        (dir.join(own::OLD_COMMAND), own::OLD_COMMAND)
    } else {
        (std::env::current_exe()?, "")
    };
    for e in fs::read_dir(dir)? {
        let e = e?;
        if e.file_name() == own {
            continue;
        }
        let name = e.file_name().to_string_lossy().into_owned();
        // Hidden commands are the insides of wrappers.
        let stale = !names.contains(&name) || name.starts_with('.');
        if e.file_type()?.is_symlink() && (stale || fs::read_link(e.path())? != exe) {
            fs::remove_file(e.path())?;
        }
    }
    for n in names.iter().filter(|n| *n != own && !n.starts_with('.')) {
        let p = dir.join(n);
        if fs::symlink_metadata(&p).is_err() {
            symlink(&exe, &p).with_context(|| format!("creating shim {}", p.display()))?;
        }
    }
    Ok(())
}

pub fn remove(l: &Layout, n: u32) -> Result<()> {
    let dir = l.generations().join(n.to_string());
    match fs::remove_file(dir.join("manifest.json")) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e.into()),
        _ => {}
    }
    nar::remove_tree(&dir)?;
    for d in profile_dirs(l, n)? {
        nar::remove_tree(&l.profiles().join(d))?;
    }
    Ok(())
}

pub fn dir_size(p: &Path) -> u64 {
    fn go(p: PathBuf) -> u64 {
        let Ok(md) = fs::symlink_metadata(&p) else {
            return 0;
        };
        if !md.is_dir() {
            return md.len();
        }
        fs::read_dir(&p)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| go(e.path()))
            .sum()
    }
    go(p.to_owned())
}
