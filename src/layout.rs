//! Where everything lives. A pure function of the environment.
use std::path::PathBuf;

#[derive(Clone, Debug)]
pub struct Layout {
    /// flake.nix, flake.lock, packages.json (home: survives wipes)
    pub config: PathBuf,
    /// generations and shims (home: a few kilobytes)
    pub state: PathBuf,
    /// the store (sgoinfre: shared between workstations)
    pub root: PathBuf,
    /// sources, build directories, indexes (goinfre: fast, local, disposable)
    pub cache: PathBuf,
    /// $XDG_DATA_HOME: launchers and icons for the desktop
    pub data: PathBuf,
    /// The login script the desktop reads: pkg42 puts the shims in its PATH
    pub login: PathBuf,
}

impl Layout {
    pub fn from_env(get: impl Fn(&str) -> Option<String>) -> Option<Self> {
        let get = |k: &str| get(k).filter(|v| !v.is_empty());
        let home = PathBuf::from(get("HOME")?);
        let or = |k: &str, d: PathBuf| get(k).map_or(d, PathBuf::from);
        Some(Self {
            config: or("PKG42_CONFIG", home.join(".config/pkg42")),
            state: or("PKG42_STATE", home.join(".local/share/pkg42")),
            root: or("PKG42_ROOT", home.join("sgoinfre/pkg42")),
            cache: or("PKG42_CACHE", home.join("goinfre/.pkg42-cache")),
            data: or("XDG_DATA_HOME", home.join(".local/share")),
            login: or("PKG42_LOGIN", home.join(".profile")),
        })
    }

    /// Mounted at /nix when running programs.
    pub fn nix(&self) -> PathBuf {
        self.root.join("nix")
    }
    pub fn store(&self) -> PathBuf {
        self.nix().join("store")
    }
    /// Store of what is not kept, such as compilers for a build.
    pub fn temp(&self) -> PathBuf {
        self.cache.join("nix/store")
    }
    pub fn temp_info(&self) -> PathBuf {
        self.cache.join("nix/var/pkg42/info")
    }
    pub fn var(&self) -> PathBuf {
        self.nix().join("var/pkg42")
    }
    pub fn profiles(&self) -> PathBuf {
        self.var().join("profiles")
    }
    /// One directory per flake source, named like its store path.
    pub fn sources(&self) -> PathBuf {
        self.cache.join("sources")
    }
    pub fn builds(&self) -> PathBuf {
        self.cache.join("build")
    }
    /// Package layers of the FHS view.
    pub fn views(&self) -> PathBuf {
        self.cache.join("fhs")
    }
    pub fn generations(&self) -> PathBuf {
        self.state.join("generations")
    }
    /// Copy of pkg42's own store path, so that it survives a wiped store.
    pub fn own(&self) -> PathBuf {
        self.state.join("self")
    }
    pub fn shims(&self) -> PathBuf {
        self.state.join("bin")
    }
}

/// The current profile, as seen by programs.
pub const PROFILE: &str = "/nix/var/pkg42/profiles/current";

/// Where programs see the commands of packages.
pub const BIN: &str = "/usr/local/bin";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_and_overrides() {
        let l = Layout::from_env(|k| (k == "HOME").then(|| "/h".into())).unwrap();
        assert_eq!(l.store(), PathBuf::from("/h/sgoinfre/pkg42/nix/store"));
        assert_eq!(
            l.sources(),
            PathBuf::from("/h/goinfre/.pkg42-cache/sources")
        );
        let l = Layout::from_env(|k| match k {
            "HOME" => Some("/h".into()),
            "PKG42_ROOT" => Some("/x".into()),
            _ => None,
        })
        .unwrap();
        assert_eq!(l.store(), PathBuf::from("/x/nix/store"));
        assert!(Layout::from_env(|_| None).is_none());
    }
}
