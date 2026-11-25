//! The store: plain directories plus one JSON record per valid path. No
//! database, because SQLite and soft-mounted NFS do not mix.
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

pub struct Store {
    dir: PathBuf,
    info: PathBuf,
    var: PathBuf,
    cache: Mutex<HashMap<StorePath, Info>>,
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
            dir: l.store(),
            info: l.var().join("info"),
            var: l.var(),
            cache: Mutex::default(),
            lock: Mutex::default(),
        }
    }

    pub fn phys(&self, p: &StorePath) -> PathBuf {
        self.dir.join(p.to_string())
    }

    fn info_file(&self, p: &StorePath) -> PathBuf {
        self.info.join(format!("{p}.json"))
    }

    /// Record of a valid path.
    pub fn info(&self, p: &StorePath) -> Result<Option<Info>> {
        if let Some(i) = self.cache.lock().expect("not poisoned").get(p) {
            return Ok(Some(i.clone()));
        }
        let f = self.info_file(p);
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
        if fs::symlink_metadata(self.phys(p)).is_err() {
            return Ok(None);
        }
        let Ok(i) = serde_json::from_slice::<Info>(&s) else {
            return Ok(None);
        };
        self.cache
            .lock()
            .expect("not poisoned")
            .insert(p.clone(), i.clone());
        Ok(Some(i))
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
        for d in [&self.dir, &self.info] {
            mkdirs(d).context("is sgoinfre reachable?")?;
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

    /// Puts a path in place (without registering it). Needs the lock.
    pub fn place(&self, p: &StorePath, fill: impl FnOnce(&Path) -> Result<()>) -> Result<()> {
        let tmp = self.dir.join(format!(".tmp-{p}"));
        let dest = self.phys(p);
        nar::remove_tree(&tmp)?;
        if let Err(e) = fill(&tmp) {
            let _ = nar::remove_tree(&tmp);
            return Err(e);
        }
        nar::remove_tree(&dest)?;
        fs::rename(&tmp, &dest).with_context(|| format!("installing {}", dest.display()))
    }

    /// Declares a path valid. All its references must be valid already.
    pub fn register(&self, i: &Info) -> Result<()> {
        let p = parse(&i.path)?;
        for r in i.refs()? {
            if r != p && self.info(&r)?.is_none() {
                bail!("{p} refers to {r}, which is not in the store");
            }
        }
        write_atomic(&self.info_file(&p), &serde_json::to_vec(i)?)?;
        self.cache
            .lock()
            .expect("not poisoned")
            .insert(p, i.clone());
        Ok(())
    }

    /// Removes a path, record first.
    pub fn delete(&self, p: &StorePath) -> Result<()> {
        self.cache.lock().expect("not poisoned").remove(p);
        match fs::remove_file(self.info_file(p)) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }
        nar::remove_tree(&self.phys(p))
    }

    /// Removes half-written records of killed processes. Needs the lock.
    pub fn sweep(&self) -> Result<()> {
        for e in fs::read_dir(&self.info)? {
            let e = e?;
            if e.file_name().as_encoded_bytes().starts_with(b".") {
                fs::remove_file(e.path())?;
            }
        }
        Ok(())
    }

    /// Every name in the store directory, valid or not.
    pub fn list(&self) -> Result<Vec<String>> {
        match fs::read_dir(&self.dir) {
            Ok(d) => d
                .map(|e| Ok(e?.file_name().to_string_lossy().into_owned()))
                .collect(),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(vec![]),
            Err(e) => Err(e).with_context(|| format!("listing {}", self.dir.display())),
        }
    }
}
