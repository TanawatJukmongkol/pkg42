//! flake.lock (version 7) and the locking algorithm.
//!
//! The algorithm is pure: every effect (resolving a reference, reading an
//! input's flake.nix or flake.lock) goes through the [`Resolver`] passed in.
use super::flakeref::{Attrs, FlakeRef};
use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Edge {
    Node(String),
    Follows(Vec<String>),
}

fn yes() -> bool {
    true
}
fn is_yes(b: &bool) -> bool {
    *b
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Node {
    #[serde(default = "yes", skip_serializing_if = "is_yes")]
    pub flake: bool,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub inputs: BTreeMap<String, Edge>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locked: Option<Attrs>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original: Option<Attrs>,
}

impl Default for Node {
    fn default() -> Self {
        Self {
            flake: true,
            inputs: BTreeMap::new(),
            locked: None,
            original: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Lock {
    pub nodes: BTreeMap<String, Node>,
    pub root: String,
    pub version: u32,
}

impl Default for Lock {
    fn default() -> Self {
        Self {
            nodes: BTreeMap::from([("root".into(), Node::default())]),
            root: "root".into(),
            version: 7,
        }
    }
}

impl Lock {
    pub fn parse(s: &str) -> Result<Self> {
        let l: Self = serde_json::from_str(s).context("parsing flake.lock")?;
        if !(5..=7).contains(&l.version) {
            bail!("unsupported flake.lock version {}", l.version);
        }
        if !l.nodes.contains_key(&l.root) {
            bail!("flake.lock has no root node");
        }
        Ok(l)
    }

    pub fn render(&self) -> String {
        serde_json::to_string_pretty(self).expect("lock is serialisable") + "\n"
    }

    /// Node key reached by following `path` from the root.
    pub fn walk(&self, path: &[String]) -> Option<&str> {
        self.walk_n(path, 64)
    }

    fn walk_n(&self, path: &[String], fuel: usize) -> Option<&str> {
        let fuel = fuel.checked_sub(1)?;
        path.iter().try_fold(self.root.as_str(), |key, name| {
            match self.nodes.get(key)?.inputs.get(name)? {
                Edge::Node(k) => Some(k.as_str()),
                Edge::Follows(p) => self.walk_n(p, fuel),
            }
        })
    }
}

/// An input as written in a flake.nix.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Decl {
    pub reference: Option<FlakeRef>,
    pub follows: Option<Vec<String>>,
    pub flake: Option<bool>,
    pub inputs: Decls,
}
pub type Decls = BTreeMap<String, Decl>;

/// Parses the output of `inputs.nix`.
pub fn parse_decls(v: &Value) -> Result<Decls> {
    v.as_object()
        .ok_or_else(|| anyhow!("flake inputs must be an attribute set"))?
        .iter()
        .map(|(id, d)| {
            Ok((
                id.clone(),
                parse_decl(d).with_context(|| format!("input '{id}'"))?,
            ))
        })
        .collect()
}

fn parse_decl(v: &Value) -> Result<Decl> {
    let o = v
        .as_object()
        .ok_or_else(|| anyhow!("must be an attribute set"))?;
    let reference = match (o.get("url").and_then(Value::as_str), o.contains_key("type")) {
        (Some(u), false) => Some(FlakeRef::parse(u)?),
        (_, true) => Some(FlakeRef::from_attrs(o)?),
        _ => None,
    };
    Ok(Decl {
        reference,
        follows: o.get("follows").and_then(Value::as_str).map(|s| {
            s.split('/')
                .filter(|p| !p.is_empty())
                .map(str::to_owned)
                .collect()
        }),
        flake: o.get("flake").and_then(Value::as_bool),
        inputs: o
            .get("inputs")
            .map(parse_decls)
            .transpose()?
            .unwrap_or_default(),
    })
}

/// The effects locking needs.
pub trait Resolver {
    /// Pin a reference; returns the `locked` attributes.
    fn lock(&mut self, r: &FlakeRef) -> Result<Attrs>;
    /// Declared inputs of a locked flake.
    fn decls(&mut self, locked: &Attrs) -> Result<Decls>;
    /// The flake.lock shipped with a locked flake, if any.
    fn lockfile(&mut self, locked: &Attrs) -> Result<Option<Lock>>;
}

/// Is `lock` already a valid lock for `decls`? Needs no effects.
pub fn is_current(decls: &Decls, lock: &Lock) -> bool {
    edges_match(decls, lock, &lock.root, &[], true)
}

fn edges_match(decls: &Decls, lock: &Lock, key: &str, prefix: &[String], exact: bool) -> bool {
    let Some(node) = lock.nodes.get(key) else {
        return false;
    };
    (!exact || node.inputs.keys().eq(decls.keys()))
        && decls.iter().all(|(id, d)| {
            if let Some(f) = &d.follows {
                return node.inputs.get(id) == Some(&Edge::Follows([prefix, f].concat()));
            }
            let Some(Edge::Node(k)) = node.inputs.get(id) else {
                // An override that only carries nested overrides may sit on a follows edge.
                return !exact && d.reference.is_none() && d.inputs.is_empty();
            };
            let Some(child) = lock.nodes.get(k) else {
                return false;
            };
            let wanted = match (&d.reference, exact) {
                (Some(r), _) => Some(r.to_attrs()),
                (None, true) => Some(FlakeRef::indirect(id).to_attrs()),
                (None, false) => None,
            };
            wanted.is_none_or(|w| child.original.as_ref() == Some(&w))
                && d.flake.is_none_or(|f| f == child.flake)
                && edges_match(&d.inputs, lock, k, prefix, false)
        })
}

/// Which inputs to refresh even if they are locked already.
pub enum Update<'a> {
    Nothing,
    All,
    Only(&'a [String]),
}

impl Update<'_> {
    fn hits(&self, path: &[String]) -> bool {
        match self {
            Update::Nothing => false,
            Update::All => true,
            Update::Only(ids) => path.first().is_some_and(|p| ids.contains(p)),
        }
    }
}

/// Computes the lock for a flake declaring `decls`.
pub fn lock_flake(
    decls: &Decls,
    old: Option<&Lock>,
    up: &Update,
    fx: &mut dyn Resolver,
) -> Result<Lock> {
    let mut b = Builder {
        lock: Lock::default(),
        overrides: BTreeMap::new(),
        up,
        fx,
    };
    let inputs = b.inputs(decls, &[], old.map(|l| (l, l.root.clone())))?;
    b.lock.nodes.get_mut("root").expect("root exists").inputs = inputs;
    // Follows edges must point somewhere.
    for (key, node) in &b.lock.nodes {
        for (id, e) in &node.inputs {
            if let Edge::Follows(p) = e
                && b.lock.walk(p).is_none()
            {
                bail!(
                    "input '{id}' of '{key}' follows a non-existent input '{}'",
                    p.join("/")
                );
            }
        }
    }
    Ok(b.lock)
}

struct Override {
    decl: Decl,
    /// Where the overriding flake sits; its `follows` are relative to this.
    base: Vec<String>,
}

struct Builder<'a> {
    lock: Lock,
    overrides: BTreeMap<Vec<String>, Override>,
    up: &'a Update<'a>,
    fx: &'a mut dyn Resolver,
}

impl Builder<'_> {
    fn fresh_key(&self, id: &str) -> String {
        std::iter::once(id.to_owned())
            .chain((2..).map(|n| format!("{id}_{n}")))
            .find(|k| !self.lock.nodes.contains_key(k))
            .expect("infinite supply")
    }

    /// Outer flakes register first, so their overrides win.
    fn register(&mut self, at: &[String], decls: &Decls, base: &[String]) {
        for (id, d) in decls {
            let p = [at, std::slice::from_ref(id)].concat();
            self.register(&p, &d.inputs, base);
            self.overrides.entry(p).or_insert_with(|| Override {
                decl: d.clone(),
                base: base.to_vec(),
            });
        }
    }

    fn inputs(
        &mut self,
        decls: &Decls,
        prefix: &[String],
        old: Option<(&Lock, String)>,
    ) -> Result<BTreeMap<String, Edge>> {
        for (id, d) in decls {
            let p = [prefix, std::slice::from_ref(id)].concat();
            self.register(&p, &d.inputs, prefix);
        }
        let mut out = BTreeMap::new();
        for (id, decl) in decls {
            let path = [prefix, std::slice::from_ref(id)].concat();
            if path.len() > 32 {
                bail!("flake inputs nest too deeply at {}", path.join("/"));
            }
            let (decl, base) = match self.overrides.get(&path) {
                Some(o) if o.decl.reference.is_some() || o.decl.follows.is_some() => (
                    Decl {
                        flake: o.decl.flake.or(decl.flake),
                        ..o.decl.clone()
                    },
                    o.base.clone(),
                ),
                _ => (decl.clone(), prefix.to_vec()),
            };
            if let Some(f) = &decl.follows {
                out.insert(id.clone(), Edge::Follows([base, f.clone()].concat()));
                continue;
            }
            let want = decl
                .reference
                .clone()
                .unwrap_or_else(|| FlakeRef::indirect(id));
            let original = want.to_attrs();
            let flake = decl.flake.unwrap_or(true);

            let reusable = old
                .as_ref()
                .filter(|_| !self.up.hits(&path))
                .and_then(|(l, k)| match l.nodes.get(k)?.inputs.get(id)? {
                    Edge::Node(k) => Some((*l, k.clone())),
                    Edge::Follows(p) if prefix.is_empty() => Some((*l, l.walk(p)?.to_owned())),
                    Edge::Follows(_) => None,
                })
                .filter(|(l, k)| l.nodes[k].original.as_ref() == Some(&original));
            let locked = match reusable
                .as_ref()
                .and_then(|(l, k)| l.nodes[k].locked.clone())
            {
                Some(l) => l,
                None => self
                    .fx
                    .lock(&want)
                    .with_context(|| format!("locking input '{}'", path.join("/")))?,
            };

            let key = self.fresh_key(id);
            self.lock.nodes.insert(
                key.clone(),
                Node {
                    flake,
                    inputs: BTreeMap::new(),
                    locked: Some(locked.clone()),
                    original: Some(original),
                },
            );
            if flake {
                let nested = self
                    .fx
                    .decls(&locked)
                    .with_context(|| format!("reading input '{}'", path.join("/")))?;
                let shipped = if reusable.is_none() {
                    self.fx.lockfile(&locked)?
                } else {
                    None
                };
                let old = reusable.or_else(|| shipped.as_ref().map(|l| (l, l.root.clone())));
                let inputs = self.inputs(&nested, &path, old)?;
                self.lock.nodes.get_mut(&key).expect("just inserted").inputs = inputs;
            }
            out.insert(id.clone(), Edge::Node(key));
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A fake world: flakes by URL, plus a counter of network locks.
    #[derive(Default)]
    struct Fake {
        flakes: BTreeMap<String, Value>,
        locks: BTreeMap<String, Lock>,
        calls: Vec<String>,
    }
    fn repo(a: &Attrs) -> String {
        a["repo"].as_str().unwrap().to_owned()
    }
    impl Resolver for Fake {
        fn lock(&mut self, r: &FlakeRef) -> Result<Attrs> {
            let mut a = r.to_attrs();
            self.calls.push(repo(&a));
            a.insert("rev".into(), json!("f".repeat(40)));
            Ok(a)
        }
        fn decls(&mut self, l: &Attrs) -> Result<Decls> {
            parse_decls(self.flakes.get(&repo(l)).unwrap_or(&json!({})))
        }
        fn lockfile(&mut self, l: &Attrs) -> Result<Option<Lock>> {
            Ok(self.locks.get(&repo(l)).cloned())
        }
    }
    fn decls(v: Value) -> Decls {
        parse_decls(&v).unwrap()
    }

    #[test]
    fn locks_transitively_and_reuses() {
        let mut fx = Fake::default();
        fx.flakes
            .insert("a".into(), json!({"n": {"url": "github:o/n"}}));
        let d = decls(json!({"a": {"url": "github:o/a"}, "n": {"url": "github:o/n"}}));
        let l = lock_flake(&d, None, &Update::Nothing, &mut fx).unwrap();
        assert_eq!(l.nodes.len(), 4);
        assert_eq!(l.walk(&["a".into(), "n".into()]), Some("n"));
        assert_eq!(l.walk(&["n".into()]), Some("n_2"));
        assert!(is_current(&d, &l));
        fx.calls.clear();
        assert_eq!(
            lock_flake(&d, Some(&l), &Update::Nothing, &mut fx).unwrap(),
            l
        );
        assert!(fx.calls.is_empty());
        lock_flake(&d, Some(&l), &Update::Only(&["n".into()]), &mut fx).unwrap();
        assert_eq!(fx.calls, ["n"]);
    }

    #[test]
    fn follows_overrides_nested_input() {
        let mut fx = Fake::default();
        fx.flakes
            .insert("a".into(), json!({"n": {"url": "github:o/n"}}));
        let d = decls(json!({
            "a": {"url": "github:o/a", "inputs": {"n": {"follows": "n"}}},
            "n": {"url": "github:o/n"}
        }));
        let l = lock_flake(&d, None, &Update::Nothing, &mut fx).unwrap();
        assert_eq!(l.nodes["a"].inputs["n"], Edge::Follows(vec!["n".into()]));
        assert_eq!(fx.calls, ["a", "n"]);
        assert!(is_current(&d, &l));
        let without = decls(json!({"a": {"url": "github:o/a"}}));
        assert!(!is_current(&without, &l));
    }

    #[test]
    fn nested_follows_is_relative_to_its_flake() {
        let mut fx = Fake::default();
        fx.flakes.insert(
            "a".into(),
            json!({"b": {"url": "github:o/b", "inputs": {"n": {"follows": "n"}}}, "n": {"url": "github:o/n"}}),
        );
        fx.flakes
            .insert("b".into(), json!({"n": {"url": "github:o/n"}}));
        let d = decls(json!({"a": {"url": "github:o/a"}}));
        let l = lock_flake(&d, None, &Update::Nothing, &mut fx).unwrap();
        assert_eq!(
            l.nodes["b"].inputs["n"],
            Edge::Follows(vec!["a".into(), "n".into()])
        );
        assert_eq!(l.walk(&["a".into(), "b".into(), "n".into()]), Some("n"));
    }

    #[test]
    fn uses_the_lock_shipped_with_an_input() {
        let mut fx = Fake::default();
        fx.flakes
            .insert("a".into(), json!({"n": {"url": "github:o/n"}}));
        let inner = lock_flake(
            &decls(json!({"n": {"url": "github:o/n"}})),
            None,
            &Update::Nothing,
            &mut fx,
        )
        .unwrap();
        fx.locks.insert("a".into(), inner);
        fx.calls.clear();
        lock_flake(
            &decls(json!({"a": {"url": "github:o/a"}})),
            None,
            &Update::Nothing,
            &mut fx,
        )
        .unwrap();
        assert_eq!(fx.calls, ["a"]);
    }

    #[test]
    fn dangling_follows_is_an_error() {
        let d = decls(json!({"a": {"follows": "nope"}}));
        assert!(lock_flake(&d, None, &Update::Nothing, &mut Fake::default()).is_err());
    }

    #[test]
    fn cyclic_follows_terminates() {
        let d = decls(json!({"a": {"follows": "b"}, "b": {"follows": "a"}}));
        assert!(lock_flake(&d, None, &Update::Nothing, &mut Fake::default()).is_err());
    }
}
