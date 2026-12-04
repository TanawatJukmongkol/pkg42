//! homeless-mgr's part of the view: read-only files under / and in home, and the
//! dotfiles of each package in an overlay of its own, instead of in home.
//!
//! The profile's `homeless.<system>` output says what (see select.nix); this
//! decides it for one program, and `runner` mounts it.
use crate::flake::Package;
use crate::layout::Layout;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

/// Where a homeless view keeps the real home, for the overlays of programs
/// started inside it: the home it shows may be another package's overlay.
pub const HIDDEN: &str = "/run/pkg42/home";

/// What the profile's `homeless` output says, checked by select.nix.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Config {
    /// Absolute path (not under /nix, /home, ...) to the store path shown there.
    #[serde(default)]
    pub root: BTreeMap<String, String>,
    /// Path relative to home to the store path shown there.
    #[serde(default)]
    pub files: BTreeMap<String, String>,
    #[serde(default)]
    pub redirect: Redirect,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Redirect {
    /// Every package, but `except`.
    pub all: bool,
    /// With `all` false: these packages only.
    #[serde(default)]
    pub only: Vec<String>,
    #[serde(default)]
    pub except: Vec<String>,
}

/// The manifest's part.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Home {
    #[serde(flatten)]
    pub config: Config,
    /// The store paths of `root` and `files`, which must stay in the store.
    pub paths: Vec<String>,
    /// Store path base name (hash-name) to the package that has it, so that a
    /// command can be traced to its package.
    pub owners: BTreeMap<String, String>,
}

impl Home {
    pub fn of(packages: &[Package]) -> Option<Self> {
        let (entry, config) = packages
            .iter()
            .find_map(|p| Some((p, p.homeless.clone()?)))?;
        let mut owners = BTreeMap::new();
        for p in packages.iter().filter(|p| p.is_package()) {
            for o in p.outputs.values() {
                owners.insert(base(o).to_owned(), p.attr.clone());
            }
        }
        Some(Self {
            config,
            paths: entry.installed(),
            owners,
        })
    }

    /// Does `pkg` keep its dotfiles in an overlay?
    pub fn redirected(&self, pkg: &str) -> bool {
        let r = &self.config.redirect;
        if r.all {
            !r.except.iter().any(|e| e == pkg)
        } else {
            r.only.iter().any(|e| e == pkg)
        }
    }

    /// The package of a command in the profile, `profile` being the profile
    /// directory: the store path its link leads into.
    pub fn owner(&self, profile: &Path, command: &str) -> Option<String> {
        let mut at = profile.to_owned();
        for c in ["bin", command] {
            at.push(c);
            if let Ok(t) = fs::read_link(&at)
                && let Ok(rest) = t.strip_prefix("/nix/store")
            {
                let b = rest.iter().next()?.to_str()?;
                return self.owners.get(b).cloned();
            }
        }
        None
    }

    /// The packages whose overlays are kept.
    pub fn installed(&self) -> std::collections::BTreeSet<String> {
        self.owners.values().map(|n| dir_name(n)).collect()
    }
}

fn base(p: &str) -> &str {
    p.trim_start_matches("/nix/store/")
        .split('/')
        .next()
        .unwrap_or_default()
}

/// Where the overlays of packages are kept: in home, by decision, so that they
/// follow the user between workstations. Views also show them at /nix/overlay.
pub fn overlays(l: &Layout) -> PathBuf {
    l.state.join("overlay")
}

/// Directory name for a package: its name, with what could not be one encoded.
pub fn dir_name(pkg: &str) -> String {
    let mut s = String::new();
    for (i, b) in pkg.bytes().enumerate() {
        let plain = b.is_ascii_alphanumeric() || b"+-_".contains(&b) || (b == b'.' && i > 0);
        if plain {
            s.push(b as char);
        } else {
            s.push_str(&format!("%{b:02X}"));
        }
    }
    s
}

/// The package whose overlay `upper` is, if it is one of ours:
/// `.../overlay/<name>/upper`.
pub fn upper_of(upper: &str) -> Option<&str> {
    let rest = upper.strip_suffix("/upper")?;
    let (dir, name) = rest.rsplit_once('/')?;
    dir.ends_with("/overlay").then_some(name)
}

/// What home a program gets.
#[derive(Debug)]
pub struct Plan {
    /// $HOME, without links.
    pub home: PathBuf,
    /// The real home, as seen from here: `home` outside a view, HIDDEN inside.
    pub real: PathBuf,
    /// The overlay directory, holding `upper` and `work`, if dotfiles go there.
    pub overlay: Option<PathBuf>,
    /// Paths in home that stay real besides the top-level entries that are not
    /// dot entries: pkg42's own directories.
    pub keep: Vec<PathBuf>,
    /// Read-only files: path relative to home, and what to show there, as seen
    /// from here.
    pub files: Vec<(PathBuf, PathBuf)>,
}

impl Plan {
    /// For package `pkg` (none: a shell, or a command that is not a package).
    /// `inside`: we are in a homeless view already. `host` gives the path of a
    /// store path from here.
    pub fn new(
        l: &Layout,
        h: &Home,
        pkg: Option<&str>,
        inside: bool,
        host: impl Fn(&str) -> Option<PathBuf>,
    ) -> anyhow::Result<Self> {
        let var = std::env::var_os("HOME").unwrap_or_default();
        let home = fs::canonicalize(&var)?;
        let real = if inside {
            PathBuf::from(HIDDEN)
        } else {
            home.clone()
        };
        // Paths in home as seen from here.
        let here = |p: &Path| -> PathBuf {
            let p = fs::canonicalize(p).unwrap_or_else(|_| p.to_owned());
            match p.strip_prefix(&home) {
                Ok(rel) if inside => real.join(rel),
                _ => p,
            }
        };
        let keep = [&l.config, &l.state]
            .iter()
            .filter_map(|p| {
                let p = fs::canonicalize(p).ok()?;
                p.strip_prefix(&home).ok().map(Path::to_owned)
            })
            .collect();
        let overlay = match pkg {
            Some(p) if h.redirected(p) => Some(here(&overlays(l)).join(dir_name(p))),
            _ => None,
        };
        let files = h
            .config
            .files
            .iter()
            .filter_map(|(rel, p)| Some((PathBuf::from(rel), host(p)?)))
            .collect();
        Ok(Self {
            home,
            real,
            overlay,
            keep,
            files,
        })
    }

    /// The name of the overlay, if any.
    pub fn name(&self) -> Option<String> {
        Some(
            self.overlay
                .as_ref()?
                .file_name()?
                .to_string_lossy()
                .into_owned(),
        )
    }
}

/// The overlay mounted at `home` in this namespace, by `/proc/self/mountinfo`:
/// `Some(None)` for the real home, `None` if this cannot be told.
pub fn current(home: &Path) -> Option<Option<String>> {
    let info = fs::read_to_string("/proc/self/mountinfo").ok()?;
    let want = home.to_str()?;
    let last = info
        .lines()
        .rfind(|line| line.split(' ').nth(4).is_some_and(|m| unescape(m) == want));
    let Some(line) = last else {
        return Some(None);
    };
    let (_, after) = line.split_once(" - ")?;
    let mut f = after.split(' ');
    let (fstype, _, opts) = (f.next()?, f.next()?, f.next()?);
    if fstype != "overlay" {
        return Some(None);
    }
    let upper = opts
        .split(',')
        .find_map(|o| o.strip_prefix("upperdir="))
        .map(unescape)?;
    Some(upper_of(&upper).map(str::to_owned))
}

/// Octal escapes of mountinfo: \040 is a space.
fn unescape(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\'
            && i + 3 < b.len()
            && b[i + 1..i + 4].iter().all(|c| (b'0'..=b'7').contains(c))
        {
            let v = (b[i + 1] - b'0') * 64 + (b[i + 2] - b'0') * 8 + (b[i + 3] - b'0');
            out.push(v);
            i += 4;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Overlay directories: name and path.
pub fn list(l: &Layout) -> Vec<(String, PathBuf)> {
    let mut v: Vec<(String, PathBuf)> = fs::read_dir(overlays(l))
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .map(|e| (e.file_name().to_string_lossy().into_owned(), e.path()))
        .collect();
    v.sort();
    v
}

/// Is a view using the overlay `name` now?
pub fn in_use(name: &str, mounts: &[String]) -> bool {
    let needle = format!("/overlay/{name}/upper");
    mounts.iter().any(|m| {
        m.lines().any(|l| {
            l.split(',')
                .any(|o| o.starts_with("upperdir=") && unescape(o).ends_with(&needle))
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn home(all: bool, names: &[&str]) -> Home {
        let names: Vec<String> = names.iter().map(|s| s.to_string()).collect();
        Home {
            config: Config {
                redirect: Redirect {
                    all,
                    only: if all { vec![] } else { names.clone() },
                    except: if all { names } else { vec![] },
                },
                ..Default::default()
            },
            ..Default::default()
        }
    }

    #[test]
    fn who_is_redirected() {
        let h = home(true, &["ghostty"]);
        assert!(h.redirected("vesktop"));
        assert!(!h.redirected("ghostty"));
        let h = home(false, &["vesktop"]);
        assert!(h.redirected("vesktop"));
        assert!(!h.redirected("ghostty"));
    }

    #[test]
    fn names_are_safe() {
        assert_eq!(dir_name("zen-browser"), "zen-browser");
        assert_eq!(dir_name("python3Packages.foo"), "python3Packages.foo");
        assert_eq!(dir_name(".x/y"), "%2Ex%2Fy");
        assert_eq!(dir_name("a,b c"), "a%2Cb%20c");
    }

    #[test]
    fn overlays_are_recognised() {
        assert_eq!(
            upper_of("/oldroot/home/u/.local/share/pkg42/overlay/vesktop/upper"),
            Some("vesktop")
        );
        assert_eq!(upper_of("/x/up"), None);
        assert_eq!(upper_of("/x/other/vesktop/upper"), None);
        assert_eq!(unescape(r"/a\040b"), "/a b");
        let m = ["1 2 0:1 / /home/u rw - overlay overlay rw,lowerdir=/run/pkg42/home,upperdir=/run/pkg42/home/.local/share/pkg42/overlay/mpv/upper,workdir=/w,userxattr".to_owned()];
        assert!(in_use("mpv", &m));
        assert!(!in_use("vesktop", &m));
    }

    #[test]
    fn owners_by_link() {
        let d = std::env::temp_dir().join(format!("pkg42-owner-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(d.join("one")).unwrap();
        std::os::unix::fs::symlink("/nix/store/aaa-hello-2.12/bin", d.join("one/bin")).unwrap();
        fs::create_dir_all(d.join("two/bin")).unwrap();
        std::os::unix::fs::symlink(
            "/nix/store/bbb-vesktop-1/bin/vesktop",
            d.join("two/bin/vesktop"),
        )
        .unwrap();
        let mut h = Home::default();
        h.owners.insert("aaa-hello-2.12".into(), "hello".into());
        h.owners.insert("bbb-vesktop-1".into(), "vesktop".into());
        assert_eq!(h.owner(&d.join("one"), "hello").as_deref(), Some("hello"));
        assert_eq!(
            h.owner(&d.join("two"), "vesktop").as_deref(),
            Some("vesktop")
        );
        assert_eq!(h.owner(&d.join("two"), "nothing"), None);
        fs::remove_dir_all(&d).unwrap();
    }
}
