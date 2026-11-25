//! Flake references: URL syntax <-> lock file attributes.
use anyhow::{Result, anyhow, bail};
use serde_json::{Map, Value, json};

pub type Attrs = Map<String, Value>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Kind {
    /// github, gitlab or sourcehut
    Forge {
        forge: String,
        owner: String,
        repo: String,
        host: Option<String>,
    },
    Git {
        url: String,
        submodules: bool,
    },
    Tarball {
        url: String,
    },
    Path {
        path: String,
    },
    Indirect {
        id: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FlakeRef {
    pub kind: Kind,
    pub reference: Option<String>,
    pub rev: Option<String>,
    pub dir: Option<String>,
    pub nar_hash: Option<String>,
}

impl FlakeRef {
    fn of(kind: Kind) -> Self {
        Self {
            kind,
            reference: None,
            rev: None,
            dir: None,
            nar_hash: None,
        }
    }

    pub fn path(path: impl Into<String>) -> Self {
        Self::of(Kind::Path { path: path.into() })
    }

    pub fn indirect(id: &str) -> Self {
        Self::of(Kind::Indirect { id: id.to_owned() })
    }

    pub fn dir(&self) -> &str {
        self.dir.as_deref().unwrap_or("")
    }

    /// Is the content fully determined by this reference?
    pub fn is_locked(&self) -> bool {
        self.rev.is_some() || self.nar_hash.is_some()
    }

    pub fn parse(url: &str) -> Result<Self> {
        let (base, query) = url.split_once('?').unwrap_or((url, ""));
        let params: Vec<(String, String)> = query
            .split('&')
            .filter(|s| !s.is_empty())
            .map(|kv| {
                let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
                (k.to_owned(), percent_decode(v))
            })
            .collect();
        let param = |k: &str| params.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
        // Parameters that belong to the flake reference rather than to the remote URL.
        let own = [
            "dir",
            "ref",
            "rev",
            "narHash",
            "submodules",
            "host",
            "shallow",
            "lastModified",
        ];
        let rest: Vec<String> = params
            .iter()
            .filter(|(k, _)| !own.contains(&k.as_str()))
            .map(|(k, v)| format!("{k}={v}"))
            .collect();
        let with_rest = |u: &str| {
            if rest.is_empty() {
                u.to_owned()
            } else {
                format!("{u}?{}", rest.join("&"))
            }
        };

        let (scheme, body) = match base.split_once(':') {
            Some((s, b)) if !s.contains('/') => (s, b),
            _ if base.starts_with(['/', '.']) => ("path", base),
            _ => ("flake", base),
        };
        let mut r = match scheme {
            "github" | "gitlab" | "sourcehut" => {
                let parts: Vec<&str> = body.splitn(3, '/').collect();
                let [owner, repo, tail @ ..] = parts.as_slice() else {
                    bail!("'{url}' should look like {scheme}:owner/repo");
                };
                let mut r = Self::of(Kind::Forge {
                    forge: scheme.into(),
                    owner: percent_decode(owner),
                    repo: (*repo).into(),
                    host: param("host"),
                });
                r.set_version(tail.first().copied());
                r
            }
            "flake" => {
                let mut parts = body.splitn(3, '/');
                let id = parts.next().unwrap_or_default();
                if id.is_empty()
                    || !id
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || "-_".contains(c))
                {
                    bail!("'{url}' is not a flake reference");
                }
                let mut r = Self::indirect(id);
                r.set_version(parts.next());
                if let Some(rev) = parts.next() {
                    r.rev = Some(rev.into());
                }
                r
            }
            "path" => Self::path(body.trim_start_matches("//")),
            s if s.starts_with("git+") => Self::of(Kind::Git {
                url: with_rest(&base["git+".len()..]),
                submodules: param("submodules").is_some_and(|v| v == "1" || v == "true"),
            }),
            s if s.starts_with("tarball+") => Self::of(Kind::Tarball {
                url: with_rest(&base["tarball+".len()..]),
            }),
            "http" | "https" | "file" if is_tarball(base) => Self::of(Kind::Tarball {
                url: with_rest(base),
            }),
            "http" | "https" => bail!("'{url}': use git+{base} for git repositories"),
            s => bail!("unsupported flake reference type '{s}' in '{url}'"),
        };
        r.reference = param("ref").or(r.reference);
        r.rev = param("rev").or(r.rev);
        r.dir = param("dir").filter(|d| !d.is_empty());
        r.nar_hash = param("narHash");
        Ok(r)
    }

    fn set_version(&mut self, v: Option<&str>) {
        match v {
            Some(v) if is_rev(v) => self.rev = Some(v.into()),
            Some(v) if !v.is_empty() => self.reference = Some(percent_decode(v)),
            _ => {}
        }
    }

    pub fn from_attrs(a: &Attrs) -> Result<Self> {
        let s = |k: &str| a.get(k).and_then(Value::as_str).map(str::to_owned);
        let need = |k: &str| s(k).ok_or_else(|| anyhow!("flake reference lacks '{k}': {a:?}"));
        let ty = need("type")?;
        let kind = match ty.as_str() {
            "github" | "gitlab" | "sourcehut" => Kind::Forge {
                forge: ty,
                owner: need("owner")?,
                repo: need("repo")?,
                host: s("host"),
            },
            "git" => Kind::Git {
                url: need("url")?,
                submodules: a
                    .get("submodules")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            },
            "tarball" => Kind::Tarball { url: need("url")? },
            "path" => Kind::Path {
                path: need("path")?,
            },
            "indirect" => Kind::Indirect { id: need("id")? },
            other => bail!("unsupported flake input type '{other}'"),
        };
        Ok(Self {
            kind,
            reference: s("ref"),
            rev: s("rev"),
            dir: s("dir"),
            nar_hash: s("narHash"),
        })
    }

    pub fn to_attrs(&self) -> Attrs {
        let mut a = match &self.kind {
            Kind::Forge {
                forge,
                owner,
                repo,
                host,
            } => {
                let mut a = obj(json!({"type": forge, "owner": owner, "repo": repo}));
                if let Some(h) = host {
                    a.insert("host".into(), json!(h));
                }
                a
            }
            Kind::Git { url, submodules } => {
                let mut a = obj(json!({"type": "git", "url": url}));
                if *submodules {
                    a.insert("submodules".into(), json!(true));
                }
                a
            }
            Kind::Tarball { url } => obj(json!({"type": "tarball", "url": url})),
            Kind::Path { path } => obj(json!({"type": "path", "path": path})),
            Kind::Indirect { id } => obj(json!({"type": "indirect", "id": id})),
        };
        for (k, v) in [
            ("ref", &self.reference),
            ("rev", &self.rev),
            ("dir", &self.dir),
            ("narHash", &self.nar_hash),
        ] {
            if let Some(v) = v {
                a.insert(k.into(), json!(v));
            }
        }
        a
    }

    /// URL of the archive for a forge reference at a fixed revision.
    pub fn archive_url(&self, rev: &str) -> Option<String> {
        let Kind::Forge {
            forge,
            owner,
            repo,
            host,
        } = &self.kind
        else {
            return None;
        };
        let host = |d: &str| host.clone().unwrap_or_else(|| d.into());
        Some(match forge.as_str() {
            "github" => format!(
                "https://{}/{owner}/{repo}/archive/{rev}.tar.gz",
                host("github.com")
            ),
            "gitlab" => format!(
                "https://{}/api/v4/projects/{}%2F{repo}/repository/archive.tar.gz?sha={rev}",
                host("gitlab.com"),
                owner.replace('/', "%2F")
            ),
            _ => format!(
                "https://{}/{owner}/{repo}/archive/{rev}.tar.gz",
                host("git.sr.ht")
            ),
        })
    }

    pub fn clone_url(&self) -> Option<String> {
        match &self.kind {
            Kind::Forge {
                forge,
                owner,
                repo,
                host,
            } => {
                let h = host.clone().unwrap_or_else(|| match forge.as_str() {
                    "github" => "github.com".into(),
                    "gitlab" => "gitlab.com".into(),
                    _ => "git.sr.ht".into(),
                });
                Some(format!("https://{h}/{owner}/{repo}"))
            }
            Kind::Git { url, .. } => Some(url.clone()),
            _ => None,
        }
    }
}

/// `ref#attr.path` -> (reference, attribute path)
pub fn split_installable(s: &str) -> (&str, Vec<String>) {
    let (r, attr) = s.split_once('#').unwrap_or((s, ""));
    (
        r,
        attr.split('.')
            .filter(|p| !p.is_empty())
            .map(str::to_owned)
            .collect(),
    )
}

pub fn is_rev(s: &str) -> bool {
    s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn is_tarball(u: &str) -> bool {
    [
        ".tar", ".tar.gz", ".tgz", ".tar.xz", ".tar.bz2", ".tar.zst", ".zip",
    ]
    .iter()
    .any(|e| u.ends_with(e))
}

fn obj(v: Value) -> Attrs {
    match v {
        Value::Object(m) => m,
        _ => Map::new(),
    }
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let hex = (b[i] == b'%')
            .then(|| b.get(i + 1..i + 3))
            .flatten()
            .and_then(|h| std::str::from_utf8(h).ok())
            .and_then(|h| u8::from_str_radix(h, 16).ok());
        match hex {
            Some(v) => {
                out.push(v);
                i += 3;
            }
            None => {
                out.push(b[i]);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn github_with_branch_rev_and_dir() {
        let r = FlakeRef::parse("github:NixOS/nixpkgs/nixos-26.05?dir=lib").unwrap();
        assert_eq!(r.reference.as_deref(), Some("nixos-26.05"));
        assert_eq!(r.dir(), "lib");
        assert!(!r.is_locked());
        let rev = "0dc498bfe49baeb18b0f9891e800b53bb2603193";
        let r = FlakeRef::parse(&format!("github:NixOS/nixpkgs/{rev}")).unwrap();
        assert_eq!(r.rev.as_deref(), Some(rev));
        assert!(
            r.archive_url(rev)
                .unwrap()
                .ends_with(&format!("{rev}.tar.gz"))
        );
    }

    #[test]
    fn attrs_round_trip() {
        for u in [
            "github:a/b/main",
            "gitlab:a/b?host=gl.example.org",
            "git+https://x.org/r?ref=dev&submodules=1",
            "https://x.org/a.tar.gz",
            "path:/tmp/x?dir=sub",
            "nixpkgs/nixos-26.05",
        ] {
            let r = FlakeRef::parse(u).unwrap();
            assert_eq!(FlakeRef::from_attrs(&r.to_attrs()).unwrap(), r, "{u}");
        }
    }

    #[test]
    fn rejects_unknown() {
        assert!(FlakeRef::parse("hg+https://x").is_err());
        assert!(FlakeRef::parse("github:only").is_err());
        assert!(FlakeRef::parse("").is_err());
    }

    #[test]
    fn installables() {
        assert_eq!(
            split_installable("nixpkgs#a.b"),
            ("nixpkgs", vec!["a".into(), "b".into()])
        );
        assert_eq!(split_installable("."), (".", vec![]));
    }
}
