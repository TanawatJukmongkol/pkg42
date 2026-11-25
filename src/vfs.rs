//! Resolves /nix/store paths to host paths without /nix being mounted.
use std::ffi::OsString;
use std::io;
use std::path::{Component, Path, PathBuf};

const STORE: &str = "/nix/store";

pub fn outside(p: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::NotFound,
        format!("{} is not in the store (evaluation is pure)", p.display()),
    )
}

fn components(p: &Path) -> io::Result<Vec<OsString>> {
    if !p.is_absolute() {
        return Err(outside(p));
    }
    Ok(p.components()
        .rev()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_owned()),
            Component::ParentDir => Some("..".into()),
            _ => None,
        })
        .collect())
}

/// Host path of `p`. `root` maps a store path's base name to its host location.
/// Symlinks are resolved inside the virtual store, so nothing escapes it.
pub fn resolve(
    p: &Path,
    follow_last: bool,
    root: impl Fn(&str) -> io::Result<PathBuf>,
) -> io::Result<PathBuf> {
    let mut todo = components(p)?;
    let mut virt = PathBuf::from("/");
    let mut host = PathBuf::new();
    let mut hops = 0;
    while let Some(c) = todo.pop() {
        if c == ".." {
            virt.pop();
            host.pop();
            continue;
        }
        virt.push(&c);
        match virt.components().count() {
            // "/", "nix", "store"
            ..=3 if Path::new(STORE).starts_with(&virt) => continue,
            ..=3 => return Err(outside(p)),
            4 => host = root(c.to_str().ok_or_else(|| outside(p))?)?,
            _ => host.push(&c),
        }
        if todo.is_empty() && !follow_last {
            break;
        }
        if std::fs::symlink_metadata(&host)?.is_symlink() {
            hops += 1;
            if hops > 64 {
                return Err(io::Error::other(format!(
                    "too many symlinks in {}",
                    p.display()
                )));
            }
            let target = std::fs::read_link(&host)?;
            virt.pop();
            todo.extend(components(&virt.join(target))?);
            virt = PathBuf::from("/");
            host = PathBuf::new();
        }
    }
    if virt.components().count() < 4 {
        return Err(outside(p));
    }
    Ok(host)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::symlink;

    #[test]
    fn follows_links_between_store_paths_and_never_escapes() {
        let t = tempfile::tempdir().unwrap();
        let d = t.path();
        fs::create_dir_all(d.join("a/real")).unwrap();
        fs::create_dir_all(d.join("b")).unwrap();
        fs::write(d.join("a/real/f"), "x").unwrap();
        symlink("/nix/store/a/real", d.join("b/link")).unwrap();
        symlink("../../a/real", d.join("b/rel")).unwrap();
        symlink("/etc/passwd", d.join("b/evil")).unwrap();
        symlink("loop", d.join("b/loop")).unwrap();
        let r = |p: &str, f| resolve(Path::new(p), f, |n| Ok(d.join(n)));
        assert_eq!(r("/nix/store/b/link/f", true).unwrap(), d.join("a/real/f"));
        assert_eq!(r("/nix/store/b/evil", false).unwrap(), d.join("b/evil"));
        assert!(r("/nix/store/b/evil", true).is_err());
        assert!(r("/nix/store/b/loop", true).is_err());
        assert!(r("/nix/store/b/../../../etc/passwd", true).is_err());
        assert!(r("/etc/passwd", true).is_err());
        assert!(r("/nix/store", true).is_err());
    }

    #[test]
    fn dotdot_stays_inside_a_path() {
        let t = tempfile::tempdir().unwrap();
        fs::create_dir_all(t.path().join("a/x")).unwrap();
        fs::write(t.path().join("a/f"), "").unwrap();
        let p = resolve(Path::new("/nix/store/a/x/../f"), true, |n| {
            Ok(t.path().join(n))
        })
        .unwrap();
        assert_eq!(p, t.path().join("a/f"));
    }
}
