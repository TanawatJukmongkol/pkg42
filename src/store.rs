//! The store: plain directories plus one JSON record per valid path. No
//! database, because SQLite and soft-mounted NFS do not mix.
//!
//! It has two halves. `Kept`, on sgoinfre, holds what generations need to run; it
//! is complete without the other half, which other workstations do not see.
//! `Temp`, on goinfre, holds everything else: build inputs and what `run`,
//! `shell` and `build` use. Its paths may refer to kept ones.
use crate::layout::Layout;
use crate::nar;
use anyhow::{Context, Result, bail};
use nix_compat::store_path::StorePath;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Info {
    pub path: String,
    /// sha256 of the NAR, SRI format
    pub nar_hash: String,
    pub nar_size: u64,
    pub references: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deriver: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub signatures: Vec<String>,
}

impl Info {
    pub fn refs(&self) -> Result<BTreeSet<StorePath>> {
        self.references.iter().map(|r| parse(r)).collect()
    }
}

pub fn parse(base: &str) -> Result<StorePath> {
    StorePath::from_bytes(base.as_bytes()).with_context(|| format!("bad store path '{base}'"))
}

pub fn parse_abs(p: &str) -> Result<StorePath> {
    StorePath::from_absolute_path(p.as_bytes()).with_context(|| format!("bad store path '{p}'"))
}

pub fn sri(hash: &[u8; 32]) -> String {
    format!("sha256-{}", data_encoding::BASE64.encode(hash))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Half {
    Kept,
    Temp,
}

struct Dirs {
    store: PathBuf,
    info: PathBuf,
}

pub struct Store {
    kept: Dirs,
    temp: Dirs,
    var: PathBuf,
    cache: Mutex<HashMap<StorePath, (Info, Half)>>,
    lock: Mutex<Option<fs::File>>,
}

pub fn mkdirs(p: &Path) -> Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o755)
        .create(p)
        .with_context(|| format!("creating {}", p.display()))
}

pub fn write_atomic(p: &Path, data: &[u8]) -> Result<()> {
    let name = p
        .file_name()
        .context("no file name")?
        .to_string_lossy()
        .into_owned();
    let tmp = p.with_file_name(format!(".{name}.{}", std::process::id()));
    let mut f = fs::File::create(&tmp).with_context(|| format!("creating {}", tmp.display()))?;
    f.write_all(data)?;
    // Surfaces NFS write-back errors here instead of losing them at close.
    f.sync_all()
        .with_context(|| format!("writing {}", p.display()))?;
    fs::rename(&tmp, p).with_context(|| format!("writing {}", p.display()))
}

impl Store {
    pub fn open(l: &Layout) -> Self {
        Self {
            kept: Dirs {
                store: l.store(),
                info: l.var().join("info"),
            },
            temp: Dirs {
                store: l.temp(),
                info: l.temp_info(),
            },
            var: l.var(),
            cache: Mutex::default(),
            lock: Mutex::default(),
        }
    }

    fn dirs(&self, h: Half) -> &Dirs {
        match h {
            Half::Kept => &self.kept,
            Half::Temp => &self.temp,
        }
    }

    /// Where a valid path is.
    pub fn phys(&self, p: &StorePath) -> Result<PathBuf> {
        let (_, h) = self
            .find(p)?
            .with_context(|| format!("{p} is missing from the store"))?;
        Ok(self.dirs(h).store.join(p.to_string()))
    }

    /// Record of a valid path.
    pub fn info(&self, p: &StorePath) -> Result<Option<Info>> {
        Ok(self.find(p)?.map(|(i, _)| i))
    }

    /// Record of a valid path that is kept.
    pub fn kept(&self, p: &StorePath) -> Result<Option<Info>> {
        Ok(self.find(p)?.filter(|f| f.1 == Half::Kept).map(|f| f.0))
    }

    /// Is `p` valid, wherever (`Temp`) or in the kept half (`Kept`)?
    pub fn has(&self, p: &StorePath, at: Half) -> Result<bool> {
        Ok(self
            .find(p)?
            .is_some_and(|(_, h)| at == Half::Temp || h == Half::Kept))
    }

    fn find(&self, p: &StorePath) -> Result<Option<(Info, Half)>> {
        if let Some(i) = self.cache.lock().expect("not poisoned").get(p) {
            return Ok(Some(i.clone()));
        }
        let found = match self.read(p, Half::Kept)? {
            Some(i) => Some((i, Half::Kept)),
            None => match self.read(p, Half::Temp)? {
                // Kept paths it refers to can be gone: after a wipe, or because
                // another workstation collected garbage.
                Some(i) if self.refs_valid(p, &i)? => Some((i, Half::Temp)),
                _ => None,
            },
        };
        if let Some(f) = &found {
            self.cache
                .lock()
                .expect("not poisoned")
                .insert(p.clone(), f.clone());
        }
        Ok(found)
    }

    fn refs_valid(&self, p: &StorePath, i: &Info) -> Result<bool> {
        for r in i.refs()? {
            if r != *p && self.find(&r)?.is_none() {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn read(&self, p: &StorePath, h: Half) -> Result<Option<Info>> {
        let d = self.dirs(h);
        let f = d.info.join(format!("{p}.json"));
        let s = match fs::read(&f) {
            Ok(s) => s,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => {
                return Err(e).with_context(|| {
                    format!(
                        "reading {} (is sgoinfre reachable? try `klist` and `ls ~/sgoinfre/`)",
                        f.display()
                    )
                });
            }
        };
        // A half-wiped store must not be trusted: the path itself has to exist too.
        if fs::symlink_metadata(d.store.join(p.to_string())).is_err() {
            return Ok(None);
        }
        Ok(serde_json::from_slice(&s).ok())
    }

    pub fn closure(
        &self,
        roots: impl IntoIterator<Item = StorePath>,
    ) -> Result<BTreeSet<StorePath>> {
        crate::core::plan::closure(roots, |p| {
            self.info(p)?
                .with_context(|| format!("{p} is missing from the store"))?
                .refs()
        })
    }

    /// Serialises writers across workstations. Held until the process ends.
    pub fn lock(&self) -> Result<()> {
        let mut g = self.lock.lock().expect("not poisoned");
        if g.is_some() {
            return Ok(());
        }
        for d in [&self.kept, &self.temp] {
            for d in [&d.store, &d.info] {
                mkdirs(d).context("is sgoinfre reachable?")?;
            }
        }
        let p = self.var.join("lock");
        let f = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&p)
            .with_context(|| format!("opening {}", p.display()))?;
        // SAFETY: `f` is an open file descriptor.
        if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            let e = io::Error::last_os_error();
            if e.raw_os_error() != Some(libc::EWOULDBLOCK) {
                return Err(e).with_context(|| format!("locking {}", p.display()));
            }
            eprintln!("waiting for another pkg42 (maybe on another workstation)...");
            // SAFETY: as above.
            if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX) } != 0 {
                return Err(io::Error::last_os_error()).context("locking the store");
            }
        }
        *g = Some(f);
        // Whatever was seen before the lock may be stale.
        self.cache.lock().expect("not poisoned").clear();
        Ok(())
    }

    /// Puts a path in place (without registering it) and returns where it is.
    /// Needs the lock.
    pub fn place(
        &self,
        p: &StorePath,
        h: Half,
        fill: impl FnOnce(&Path) -> Result<()>,
    ) -> Result<PathBuf> {
        let dir = &self.dirs(h).store;
        let tmp = dir.join(format!(".tmp-{p}"));
        let dest = dir.join(p.to_string());
        nar::remove_tree(&tmp)?;
        if let Err(e) = fill(&tmp) {
            let _ = nar::remove_tree(&tmp);
            return Err(e);
        }
        nar::remove_tree(&dest)?;
        fs::rename(&tmp, &dest).with_context(|| format!("installing {}", dest.display()))?;
        Ok(dest)
    }

    /// Declares a path valid. Its references must be valid already, and kept if
    /// it is.
    pub fn register(&self, i: &Info, h: Half) -> Result<()> {
        let p = parse(&i.path)?;
        for r in i.refs()? {
            if r != p && !self.has(&r, h)? {
                bail!("{p} refers to {r}, which is not in the store");
            }
        }
        let f = self.dirs(h).info.join(format!("{p}.json"));
        write_atomic(&f, &serde_json::to_vec(i)?)?;
        self.cache
            .lock()
            .expect("not poisoned")
            .insert(p, (i.clone(), h));
        Ok(())
    }

    /// Copies a valid path and everything it needs to the kept half. Needs the lock.
    pub fn keep(&self, p: &StorePath) -> Result<()> {
        let mut deps = std::collections::BTreeMap::new();
        for q in self.closure([p.clone()])? {
            if !self.has(&q, Half::Kept)? {
                let refs = self.info(&q)?.context("closure is valid")?.refs()?;
                deps.insert(q, refs);
            }
        }
        // Kept ones are complete.
        let todo: BTreeSet<StorePath> = deps.keys().cloned().collect();
        let order = crate::core::plan::topo(&deps).context("dependency cycle")?;
        for q in order.iter().filter(|q| todo.contains(*q)) {
            let info = self.copy_to_kept(q)?;
            self.register(&info, Half::Kept)?;
        }
        Ok(())
    }

    /// Copies one valid path, without registering it. Nothing protects goinfre
    /// from a power cut, so this looks at what it gets.
    pub fn copy_to_kept(&self, p: &StorePath) -> Result<Info> {
        let info = self.info(p)?.context("not in the store")?;
        let from = self.phys(p)?;
        self.place(p, Half::Kept, |tmp| {
            nar::copy_canonical(&from, &None, tmp)?;
            let got = nar::summarise(tmp, &None, &BTreeSet::new())?.hash;
            if sri(&got) != info.nar_hash {
                bail!("{} is damaged: run `pkg42 gc`", from.display());
            }
            Ok(())
        })?;
        Ok(info)
    }

    /// Removes a kept path, record first.
    pub fn delete(&self, p: &StorePath) -> Result<()> {
        self.cache.lock().expect("not poisoned").remove(p);
        match fs::remove_file(self.kept.info.join(format!("{p}.json"))) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }
        nar::remove_tree(&self.kept.store.join(p.to_string()))
    }

    /// Empties the temporary half, records first; returns how much it held.
    pub fn clear_temp(&self) -> Result<u64> {
        let mut freed = 0;
        for e in fs::read_dir(&self.temp.info)
            .into_iter()
            .flatten()
            .flatten()
        {
            freed += fs::read(e.path())
                .ok()
                .and_then(|s| serde_json::from_slice::<Info>(&s).ok())
                .map_or(0, |i| i.nar_size);
        }
        self.cache.lock().expect("not poisoned").clear();
        nar::remove_tree(&self.temp.info)?;
        nar::remove_tree(&self.temp.store)?;
        Ok(freed)
    }

    /// Removes half-written records of killed processes. Needs the lock.
    pub fn sweep(&self) -> Result<()> {
        for e in fs::read_dir(&self.kept.info)? {
            let e = e?;
            if e.file_name().as_encoded_bytes().starts_with(b".") {
                fs::remove_file(e.path())?;
            }
        }
        Ok(())
    }

    /// Every name in the kept store directory, valid or not.
    pub fn list(&self) -> Result<Vec<String>> {
        let dir = &self.kept.store;
        match fs::read_dir(dir) {
            Ok(d) => d
                .map(|e| Ok(e?.file_name().to_string_lossy().into_owned()))
                .collect(),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(vec![]),
            Err(e) => Err(e).with_context(|| format!("listing {}", dir.display())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup(dir: &Path) -> Store {
        let l = Layout {
            config: dir.join("c"),
            state: dir.join("s"),
            root: dir.join("r"),
            cache: dir.join("t"),
            data: dir.join("d"),
            login: dir.join("p"),
        };
        let s = Store::open(&l);
        s.lock().unwrap();
        s
    }

    fn add(s: &Store, n: char, refs: &[&StorePath], h: Half) -> StorePath {
        let p = parse(&format!("{}-{n}", "0".repeat(31) + &n.to_string())).unwrap();
        let at = s
            .place(&p, h, |t| Ok(fs::write(t, n.to_string())?))
            .unwrap();
        let sum = nar::summarise(&at, &None, &BTreeSet::new()).unwrap();
        let i = Info {
            path: p.to_string(),
            nar_hash: sri(&sum.hash),
            nar_size: sum.size,
            references: refs.iter().map(ToString::to_string).collect(),
            deriver: None,
            signatures: vec![],
        };
        s.register(&i, h).unwrap();
        p
    }

    #[test]
    fn keeping_takes_the_closure_along() {
        let t = tempfile::tempdir().unwrap();
        let s = setup(t.path());
        let a = add(&s, '1', &[], Half::Kept);
        let b = add(&s, '2', &[&a], Half::Temp);
        let c = add(&s, '3', &[&b], Half::Temp);
        let d = add(&s, '4', &[], Half::Temp);
        assert!(s.has(&c, Half::Temp).unwrap() && !s.has(&c, Half::Kept).unwrap());
        s.keep(&c).unwrap();
        for p in [&a, &b, &c] {
            assert!(s.has(p, Half::Kept).unwrap());
            assert!(s.phys(p).unwrap().starts_with(t.path().join("r")));
        }
        assert!(!s.has(&d, Half::Kept).unwrap());
        s.clear_temp().unwrap();
        assert!(s.info(&d).unwrap().is_none() && s.kept(&c).unwrap().is_some());
    }

    #[test]
    fn kept_paths_never_need_temporary_ones() {
        let t = tempfile::tempdir().unwrap();
        let s = setup(t.path());
        let a = add(&s, '1', &[], Half::Temp);
        let i = Info {
            path: parse(&("0".repeat(31) + "2-x")).unwrap().to_string(),
            nar_hash: String::new(),
            nar_size: 0,
            references: vec![a.to_string()],
            deriver: None,
            signatures: vec![],
        };
        assert!(s.register(&i, Half::Kept).is_err());
        assert!(s.register(&i, Half::Temp).is_ok());
    }

    #[test]
    fn temporary_paths_are_invalid_without_their_references() {
        let t = tempfile::tempdir().unwrap();
        let s = setup(t.path());
        let a = add(&s, '1', &[], Half::Kept);
        let b = add(&s, '2', &[&a], Half::Temp);
        // Another workstation collects garbage.
        setup_other(t.path()).delete(&a).unwrap();
        assert!(setup_other(t.path()).info(&b).unwrap().is_none());
    }

    fn setup_other(dir: &Path) -> Store {
        Store::open(&Layout {
            config: dir.join("c"),
            state: dir.join("s"),
            root: dir.join("r"),
            cache: dir.join("t"),
            data: dir.join("d"),
            login: dir.join("p"),
        })
    }

    #[test]
    fn damaged_temporary_paths_are_not_kept() {
        let t = tempfile::tempdir().unwrap();
        let s = setup(t.path());
        let a = add(&s, '1', &[], Half::Temp);
        fs::write(s.phys(&a).unwrap(), "bad").unwrap();
        assert!(s.keep(&a).is_err());
        assert!(!s.has(&a, Half::Kept).unwrap());
    }
}
