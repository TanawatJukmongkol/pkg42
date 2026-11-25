//! NAR serialisation of directory trees.
use crate::core::refscan::Scanner;
use anyhow::{Context, Result, bail};
use nix_compat::nar::{reader, writer};
use nix_compat::nixhash::Sha256Digester;
use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};

/// Entries to keep, as paths relative to the root; `None` keeps everything.
pub type Keep = Option<BTreeSet<PathBuf>>;

pub fn dump<W: Write>(path: &Path, keep: &Keep, w: &mut W) -> Result<()> {
    let node = writer::open(w)?;
    dump_node(path, Path::new(""), keep, node)
}

fn dump_node<W: Write>(path: &Path, rel: &Path, keep: &Keep, node: writer::Node<W>) -> Result<()> {
    let md = fs::symlink_metadata(path).with_context(|| format!("reading {}", path.display()))?;
    if md.is_symlink() {
        node.symlink(fs::read_link(path)?.as_os_str().as_bytes())?;
    } else if md.is_file() {
        let f = fs::File::open(path).with_context(|| format!("reading {}", path.display()))?;
        let exec = md.permissions().mode() & 0o100 != 0;
        node.file(exec, md.len(), &mut BufReader::with_capacity(128 << 10, f))?;
    } else if md.is_dir() {
        let mut names = fs::read_dir(path)?
            .map(|e| Ok(e?.file_name()))
            .collect::<io::Result<Vec<_>>>()?;
        names.sort();
        let mut dir = node.directory()?;
        for name in names {
            let rel = rel.join(&name);
            if keep.as_ref().is_none_or(|k| k.contains(&rel)) {
                dump_node(&path.join(&name), &rel, keep, dir.entry(name.as_bytes())?)?;
            }
        }
        dir.close()?;
    } else {
        bail!("{} has an unsupported file type", path.display());
    }
    Ok(())
}

/// NAR hash, size and the candidate hashes that occur in the contents.
pub struct Summary {
    pub hash: [u8; 32],
    pub size: u64,
    pub refs: BTreeSet<String>,
}

struct Tap<'a> {
    h: Sha256Digester,
    n: u64,
    scan: Option<Scanner<'a>>,
}

impl Write for Tap<'_> {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        self.h.update(b);
        self.n += b.len() as u64;
        if let Some(s) = &mut self.scan {
            s.update(b);
        }
        Ok(b.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub fn summarise(path: &Path, keep: &Keep, candidates: &BTreeSet<String>) -> Result<Summary> {
    let scan = (!candidates.is_empty()).then(|| Scanner::new(candidates));
    let mut t = io::BufWriter::with_capacity(
        256 << 10,
        Tap {
            h: Sha256Digester::new(),
            n: 0,
            scan,
        },
    );
    dump(path, keep, &mut t)?;
    let t = t.into_inner().map_err(|e| e.into_error())?;
    Ok(Summary {
        hash: t.h.finalize().into(),
        size: t.n,
        refs: t.scan.map(|s| s.found).unwrap_or_default(),
    })
}

/// Reader that hashes what passes through it.
pub struct Hashing<R> {
    inner: R,
    h: Sha256Digester,
    n: u64,
}

impl<R: Read> Hashing<R> {
    pub fn new(inner: R) -> Self {
        Self {
            inner,
            h: Sha256Digester::new(),
            n: 0,
        }
    }
    pub fn finish(self) -> ([u8; 32], u64) {
        (self.h.finalize().into(), self.n)
    }
}

impl<R: Read> Read for Hashing<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.h.update(&buf[..n]);
        self.n += n as u64;
        Ok(n)
    }
}

const SMALL: u64 = 1 << 20;
const WRITERS: usize = 8;

struct Job {
    path: PathBuf,
    data: Vec<u8>,
    exec: bool,
}

/// Unpacks a NAR to `dest` (which must not exist) in canonical form: files are
/// 0444/0555, every mtime is 1. Small files go through a thread pool because
/// each one costs several round trips on NFS.
pub fn restore(r: &mut (impl BufRead + Send), dest: &Path) -> Result<()> {
    let (tx, rx) = mpsc::sync_channel::<Job>(WRITERS * 4);
    let rx = Arc::new(Mutex::new(rx));
    let mut dirs = Vec::new();
    std::thread::scope(|s| -> Result<()> {
        let workers: Vec<_> = (0..WRITERS)
            .map(|_| {
                let rx = rx.clone();
                s.spawn(move || -> Result<()> {
                    loop {
                        let job = rx.lock().expect("no panics while holding").recv();
                        let Ok(j) = job else { return Ok(()) };
                        write_file(&j.path, j.exec, |f| f.write_all(&j.data))?;
                    }
                })
            })
            .collect();
        drop(rx);
        let res = reader::open(&mut (r as &mut (dyn BufRead + Send)))
            .context("bad NAR")
            .and_then(|n| restore_node(n, dest, &tx, &mut dirs));
        drop(tx);
        for w in workers {
            w.join().expect("writer thread panicked")?;
        }
        res
    })?;
    // Children first, so that a directory's mtime is set after its entries exist.
    for d in dirs.iter().rev() {
        set_mtime(d)?;
    }
    Ok(())
}

fn restore_node(
    node: reader::Node,
    dest: &Path,
    tx: &mpsc::SyncSender<Job>,
    dirs: &mut Vec<PathBuf>,
) -> Result<()> {
    match node {
        reader::Node::Symlink { target } => {
            std::os::unix::fs::symlink(OsStr::from_bytes(&target), dest)
                .with_context(|| format!("creating {}", dest.display()))?;
            set_mtime(dest)?;
        }
        reader::Node::File {
            executable,
            mut reader,
        } => {
            if reader.len() <= SMALL {
                let mut data = Vec::with_capacity(reader.len() as usize);
                reader.copy(&mut data)?;
                let job = Job {
                    path: dest.to_owned(),
                    data,
                    exec: executable,
                };
                if tx.send(job).is_err() {
                    bail!("writing into the store failed");
                }
            } else {
                write_file(dest, executable, |f| reader.copy(f))?;
            }
        }
        reader::Node::Directory(mut d) => {
            fs::create_dir(dest).with_context(|| format!("creating {}", dest.display()))?;
            dirs.push(dest.to_owned());
            while let Some(e) = d.next()? {
                // The reader rejects "", ".", ".." and names containing '/' or NUL.
                let p = dest.join(OsStr::from_bytes(e.name));
                restore_node(e.node, &p, tx, dirs)?;
            }
        }
    }
    Ok(())
}

fn write_file(
    p: &Path,
    exec: bool,
    body: impl FnOnce(&mut fs::File) -> io::Result<()>,
) -> Result<()> {
    let mode = if exec { 0o555 } else { 0o444 };
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .custom_flags(libc::O_NOFOLLOW)
        .open(p)
        .with_context(|| format!("creating {}", p.display()))?;
    body(&mut f).with_context(|| format!("writing {}", p.display()))?;
    // umask may have removed bits that the NAR hash depends on only via u+x; keep it cheap.
    f.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1))?;
    Ok(())
}

pub fn set_mtime(p: &Path) -> Result<()> {
    let c = std::ffi::CString::new(p.as_os_str().as_bytes())?;
    let t = [libc::timespec {
        tv_sec: 1,
        tv_nsec: 0,
    }; 2];
    // SAFETY: `c` is a valid C string and `t` points at two timespecs.
    let r = unsafe {
        libc::utimensat(
            libc::AT_FDCWD,
            c.as_ptr(),
            t.as_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if r != 0 {
        return Err(io::Error::last_os_error())
            .with_context(|| format!("setting mtime of {}", p.display()));
    }
    Ok(())
}

/// Copies a tree into canonical form by piping it through the NAR format.
pub fn copy_canonical(src: &Path, keep: &Keep, dest: &Path) -> Result<()> {
    let (rd, wr) = io::pipe()?;
    std::thread::scope(|s| {
        let producer = s.spawn(move || -> Result<()> {
            let mut w = io::BufWriter::with_capacity(256 << 10, wr);
            dump(src, keep, &mut w)?;
            w.flush()?;
            Ok(())
        });
        let restored = restore(&mut BufReader::with_capacity(256 << 10, rd), dest);
        let dumped = producer.join().expect("dump thread panicked");
        restored.and(dumped)
    })
}

/// Removes a tree even if it contains read-only directories.
pub fn remove_tree(p: &Path) -> Result<()> {
    fn open_dirs(p: &Path) -> io::Result<()> {
        let md = fs::symlink_metadata(p)?;
        if md.is_dir() {
            if md.permissions().mode() & 0o700 != 0o700 {
                fs::set_permissions(p, fs::Permissions::from_mode(0o700))?;
            }
            for e in fs::read_dir(p)? {
                let e = e?;
                if e.file_type()?.is_dir() {
                    open_dirs(&e.path())?;
                }
            }
        }
        Ok(())
    }
    match fs::symlink_metadata(p) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e).with_context(|| format!("inspecting {}", p.display())),
        Ok(md) if !md.is_dir() => fs::remove_file(p)?,
        Ok(_) => {
            fs::remove_dir_all(p).or_else(|_| open_dirs(p).and_then(|_| fs::remove_dir_all(p)))?
        }
    }
    Ok(())
}

pub fn os(bytes: &[u8]) -> PathBuf {
    PathBuf::from(std::ffi::OsString::from_vec(bytes.to_vec()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_preserves_the_hash() {
        let t = tempfile::tempdir().unwrap();
        let a = t.path().join("a");
        fs::create_dir_all(a.join("sub/empty")).unwrap();
        fs::write(a.join("f"), b"hello").unwrap();
        fs::write(a.join("sub/big"), vec![7u8; 3 << 20]).unwrap();
        fs::set_permissions(a.join("f"), fs::Permissions::from_mode(0o755)).unwrap();
        std::os::unix::fs::symlink("../nowhere", a.join("sub/l")).unwrap();
        let b = t.path().join("b");
        copy_canonical(&a, &None, &b).unwrap();
        let none = BTreeSet::new();
        assert_eq!(
            summarise(&a, &None, &none).unwrap().hash,
            summarise(&b, &None, &none).unwrap().hash
        );
        assert_eq!(
            fs::metadata(b.join("f")).unwrap().permissions().mode() & 0o777,
            0o555
        );
        assert_eq!(
            fs::metadata(b.join("sub"))
                .unwrap()
                .modified()
                .unwrap()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs(),
            1
        );
    }

    #[test]
    fn filter_drops_entries() {
        let t = tempfile::tempdir().unwrap();
        fs::write(t.path().join("keep"), b"").unwrap();
        fs::write(t.path().join("drop"), b"").unwrap();
        let out = tempfile::tempdir().unwrap();
        let d = out.path().join("x");
        copy_canonical(t.path(), &Some(BTreeSet::from(["keep".into()])), &d).unwrap();
        assert!(d.join("keep").exists() && !d.join("drop").exists());
    }
}
