//! Opening, locking and calling flakes.
use crate::core::flakeref::{Attrs, FlakeRef, Kind};
use crate::core::lock::{self, Decls, Edge, Lock, Resolver, Update};
use crate::eval::{Evaluator, quote};
use crate::fetch::{self, Tree};
use crate::store::write_atomic;
use crate::sys::Sys;
use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;

pub const SYSTEM: &str = "x86_64-linux";

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Package {
    pub attr: String,
    pub name: String,
    #[serde(rename = "drvPath")]
    pub drv_path: String,
    pub outputs: BTreeMap<String, String>,
    pub install: Vec<String>,
    pub main: String,
    /// From the flake's `loader` output, not `packages`.
    #[serde(default)]
    pub loader: bool,
    /// From `drivers`: OpenGL and Vulkan for packages that use them.
    #[serde(default)]
    pub driver: bool,
    /// From `drivers32`: the same for 32-bit programs.
    #[serde(default)]
    pub driver32: bool,
    /// A driver for OpenCL only (the default Mesa's rusticl): big, so it is
    /// there only if a 64-bit program loads OpenCL.
    #[serde(default)]
    pub opencl: bool,
    /// The `env` output; such an entry has no outputs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vars: Option<BTreeMap<String, String>>,
    /// The `gc` output; such an entry has no outputs either.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gc: Option<GcSettings>,
    /// The `homeless` output: its outputs are the store paths it shows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub homeless: Option<crate::homeless::Config>,
}

/// From the profile's `gc` output.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq)]
pub struct GcSettings {
    /// Collect garbage after every sync.
    pub auto: bool,
    /// Generations to keep.
    pub keep: usize,
}

impl Package {
    /// A package of `packages.<system>`, not another output of the profile.
    pub fn is_package(&self) -> bool {
        !self.loader
            && !self.driver
            && !self.driver32
            && self.vars.is_none()
            && self.gc.is_none()
            && self.homeless.is_none()
    }

    /// Store paths a profile links.
    pub fn installed(&self) -> Vec<String> {
        let v: Vec<String> = self
            .install
            .iter()
            .filter_map(|o| self.outputs.get(o).cloned())
            .collect();
        if v.is_empty() {
            self.outputs.values().take(1).cloned().collect()
        } else {
            v
        }
    }
}

/// Attributes Nix exposes on a source tree.
pub fn source_info(locked: &Attrs) -> BTreeMap<String, Value> {
    let mut m = BTreeMap::new();
    if let Some(rev) = locked.get("rev").and_then(Value::as_str) {
        m.insert("rev".into(), rev.into());
        m.insert(
            "shortRev".into(),
            rev.chars().take(7).collect::<String>().into(),
        );
    }
    if let Some(h) = locked.get("narHash") {
        m.insert("narHash".into(), h.clone());
    }
    let t = locked
        .get("lastModified")
        .and_then(Value::as_i64)
        .unwrap_or(1);
    m.insert("lastModified".into(), t.into());
    m.insert("lastModifiedDate".into(), utc_stamp(t).into());
    m
}

/// YYYYMMDDHHMMSS in UTC.
fn utc_stamp(t: i64) -> String {
    let (days, secs) = (t.div_euclid(86400), t.rem_euclid(86400));
    // Civil-from-days (Howard Hinnant).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}{m:02}{d:02}{:02}{:02}{:02}",
        secs / 3600,
        secs / 60 % 60,
        secs % 60
    )
}

/// Where a lock file may be written back to.
pub enum Origin {
    Local(PathBuf),
    Remote,
}

pub struct Flake {
    pub tree: Tree,
    pub dir: String,
    pub lock: Lock,
}

struct Fx<'a> {
    sys: &'a Sys,
    eval: &'a Evaluator,
    /// Already locked inputs; an unchanged revision is not fetched again.
    locked: Vec<Attrs>,
}

/// Is `old` the same remote as `r`, at revision `rev`?
fn same_revision(old: &Attrs, r: &FlakeRef, rev: &str) -> bool {
    FlakeRef::from_attrs(old)
        .is_ok_and(|o| o.kind == r.kind && o.dir == r.dir && o.rev.as_deref() == Some(rev))
}

impl Fx<'_> {
    fn file(&self, t: &Tree, dir: &str, name: &str) -> PathBuf {
        let root = self.sys.layout.sources().join(t.path.to_string());
        if dir.is_empty() {
            root.join(name)
        } else {
            root.join(dir).join(name)
        }
    }

    fn read_decls(&self, t: &Tree, dir: &str) -> Result<Decls> {
        self.eval.state.add_tree(t);
        if !self.file(t, dir, "flake.nix").exists() {
            bail!("no flake.nix in {}", describe(&t.locked));
        }
        let path = join(&t.path.to_absolute_path(), dir, "flake.nix");
        let code = format!("({}) {}", include_str!("nix/inputs.nix"), quote(&path));
        lock::parse_decls(&self.eval.json(&code)?)
    }

    fn read_lock(&self, t: &Tree, dir: &str) -> Result<Option<Lock>> {
        match std::fs::read_to_string(self.file(t, dir, "flake.lock")) {
            Ok(s) => Ok(Some(Lock::parse(&s)?)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    fn open(&self, locked: &Attrs) -> Result<(Tree, String)> {
        let r = FlakeRef::from_attrs(locked)?;
        let mut t = fetch::tree(self.sys, &r)?;
        // Keep lastModified and friends exactly as locked.
        t.locked = locked.clone();
        Ok((t, r.dir().to_owned()))
    }
}

fn describe(a: &Attrs) -> String {
    Value::Object(a.clone()).to_string()
}

fn join(root: &str, dir: &str, file: &str) -> String {
    if dir.is_empty() {
        format!("{root}/{file}")
    } else {
        format!("{root}/{dir}/{file}")
    }
}

impl Resolver for Fx<'_> {
    fn lock(&mut self, r: &FlakeRef) -> Result<Attrs> {
        if let Kind::Path { path } = &r.kind
            && !path.starts_with('/')
        {
            bail!(
                "relative path input '{path}' is not supported; use an absolute path or git+file:"
            );
        }
        let Some(rev) = fetch::remote_rev(r)? else {
            return Ok(fetch::tree(self.sys, r)?.locked);
        };
        match self.locked.iter().find(|o| same_revision(o, r, &rev)) {
            Some(l) => Ok(l.clone()),
            None => Ok(fetch::tree(
                self.sys,
                &FlakeRef {
                    rev: Some(rev),
                    ..r.clone()
                },
            )?
            .locked),
        }
    }
    fn decls(&mut self, locked: &Attrs) -> Result<Decls> {
        let (t, dir) = self.open(locked)?;
        self.read_decls(&t, &dir)
    }
    fn lockfile(&mut self, locked: &Attrs) -> Result<Option<Lock>> {
        let (t, dir) = self.open(locked)?;
        self.read_lock(&t, &dir)
    }
}

/// Opens a flake and brings its lock up to date. Local flakes get their
/// flake.lock written back.
pub fn open(sys: &Rc<Sys>, eval: &Evaluator, r: &FlakeRef, up: &Update) -> Result<Flake> {
    let mut tree = fetch::tree(sys, r)?;
    let dir = r.dir().to_owned();
    let mut fx = Fx {
        sys,
        eval,
        locked: vec![],
    };
    let decls = fx.read_decls(&tree, &dir)?;
    let old = fx.read_lock(&tree, &dir)?;
    let current = old.as_ref().is_some_and(|l| lock::is_current(&decls, l));
    if current && matches!(up, Update::Nothing) {
        return Ok(Flake {
            tree,
            dir,
            lock: old.expect("current"),
        });
    }
    fx.locked = old
        .iter()
        .flat_map(|l| l.nodes.values().filter_map(|n| n.locked.clone()))
        .collect();
    let new = lock::lock_flake(&decls, old.as_ref(), up, &mut fx)?;
    let origin = match &r.kind {
        Kind::Path { path } => Origin::Local(Path::new(path).join(&dir)),
        _ => Origin::Remote,
    };
    if let Origin::Local(d) = origin
        && old.as_ref() != Some(&new)
    {
        write_atomic(&d.join("flake.lock"), new.render().as_bytes())
            .with_context(|| format!("writing {}", d.join("flake.lock").display()))?;
        for line in changes(old.as_ref(), &new) {
            eprintln!("{line}");
        }
        // The lock is part of the source.
        tree = fetch::tree(sys, r)?;
        eval.state.add_tree(&tree);
    }
    Ok(Flake {
        tree,
        dir,
        lock: new,
    })
}

fn changes(old: Option<&Lock>, new: &Lock) -> Vec<String> {
    let show = |l: &Lock, id: &str| -> Option<String> {
        let a = l.nodes.get(l.walk(&[id.to_owned()])?)?.locked.clone()?;
        let rev = a.get("rev").or(a.get("narHash"))?.as_str()?.to_owned();
        Some(rev.chars().take(12).collect())
    };
    new.nodes[&new.root]
        .inputs
        .keys()
        .filter_map(|id| {
            let n = show(new, id)?;
            match old.and_then(|o| show(o, id)) {
                Some(o) if o == n => None,
                Some(o) => Some(format!("updated input {id}: {o} -> {n}")),
                None => Some(format!("locked input {id}: {n}")),
            }
        })
        .collect()
}

/// Nix expression for the outputs of `f`. Fetches every input it needs.
pub fn call(sys: &Sys, eval: &Evaluator, f: &Flake) -> Result<String> {
    let mut nodes = String::new();
    for (key, n) in &f.lock.nodes {
        let (tree, dir) = if *key == f.lock.root {
            (f.tree.clone(), f.dir.clone())
        } else {
            let locked = n
                .locked
                .as_ref()
                .ok_or_else(|| anyhow!("input '{key}' is not locked"))?;
            let r = FlakeRef::from_attrs(locked)?;
            let mut t = fetch::tree(sys, &r)?;
            t.locked = locked.clone();
            (t, r.dir().to_owned())
        };
        eval.state.add_tree(&tree);
        let info: String = source_info(&tree.locked)
            .iter()
            .map(|(k, v)| match v {
                Value::String(s) => format!("{k} = {}; ", quote(s)),
                v => format!("{k} = {v}; "),
            })
            .collect();
        let inputs: String = n
            .inputs
            .iter()
            .map(|(id, e)| match e {
                Edge::Node(k) => format!("{} = {}; ", quote(id), quote(k)),
                Edge::Follows(p) => {
                    let p: Vec<String> = p.iter().map(|s| quote(s)).collect();
                    format!("{} = [ {} ]; ", quote(id), p.join(" "))
                }
            })
            .collect();
        nodes += &format!(
            "{} = {{ flake = {}; dir = {}; inputs = {{ {inputs}}}; sourceInfo = {{ outPath = builtins.storePath {}; {info}}}; }};\n",
            quote(key),
            n.flake,
            quote(&dir),
            quote(&tree.path.to_absolute_path()),
        );
    }
    Ok(format!(
        "(({}) {{ root = {}; nodes = {{\n{nodes}}}; }})",
        include_str!("nix/call-flake.nix"),
        quote(&f.lock.root)
    ))
}

/// Evaluates one attribute (`Some`) or the whole package set (`None`).
pub fn packages(
    sys: &Sys,
    eval: &Evaluator,
    f: &Flake,
    attr: Option<&[String]>,
) -> Result<Vec<Package>> {
    let flake = call(sys, eval, f)?;
    let select = include_str!("nix/select.nix");
    let code = match attr {
        None => format!("({select}).all {flake} {}", quote(SYSTEM)),
        Some(p) => {
            let p: Vec<String> = p.iter().map(|s| quote(s)).collect();
            format!(
                "({select}).one {flake} {} [ {} ]",
                quote(SYSTEM),
                p.join(" ")
            )
        }
    };
    Ok(serde_json::from_value(eval.json(&code)?)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stamps() {
        assert_eq!(utc_stamp(0), "19700101000000");
        assert_eq!(utc_stamp(951_782_400), "20000229000000");
        assert_eq!(utc_stamp(1_795_624_605), "20261125163645");
    }

    #[test]
    fn unchanged_revisions_are_recognised() {
        let rev = "0123456789abcdef0123456789abcdef01234567";
        let r = FlakeRef::parse("github:o/r/main").unwrap();
        let old = FlakeRef {
            rev: Some(rev.into()),
            reference: None,
            ..r.clone()
        }
        .to_attrs();
        assert!(same_revision(&old, &r, rev));
        assert!(!same_revision(&old, &r, &"f".repeat(40)));
        assert!(!same_revision(
            &old,
            &FlakeRef::parse("github:o/x").unwrap(),
            rev
        ));
    }

    #[test]
    fn source_info_fields() {
        let a = serde_json::json!({"rev": "0123456789abcdef0123456789abcdef01234567", "narHash": "h", "lastModified": 5});
        let i = source_info(a.as_object().unwrap());
        assert_eq!(i["shortRev"], "0123456");
        assert_eq!(i["lastModifiedDate"], "19700101000005");
    }
}
