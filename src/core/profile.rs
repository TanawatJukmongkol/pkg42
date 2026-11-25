//! Merging package trees into one profile tree.
use std::collections::BTreeMap;

/// A node of a package tree. Directories are listed lazily.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Kind {
    Dir,
    Leaf,
}

/// The merged tree: a symlink target, or a real directory.
#[derive(Debug, PartialEq, Eq)]
pub enum Tree {
    Link(String),
    Dir(BTreeMap<String, Tree>),
}

#[derive(Debug, PartialEq, Eq)]
pub struct Conflict {
    pub path: String,
    pub kept: String,
    pub dropped: String,
}

/// Merges `sources` (absolute paths, highest priority first). A directory that
/// only one package provides becomes a single link, unless `real(path)`.
pub fn merge<E>(
    at: &str,
    sources: &[String],
    stat: &impl Fn(&str) -> Result<Kind, E>,
    list: &impl Fn(&str) -> Result<Vec<String>, E>,
    conflicts: &mut Vec<Conflict>,
    real: &impl Fn(&str) -> bool,
) -> Result<Tree, E> {
    let kinds = sources
        .iter()
        .map(|s| stat(s))
        .collect::<Result<Vec<_>, E>>()?;
    let Some((first, rest)) = sources.split_first() else {
        return Ok(Tree::Dir(BTreeMap::new()));
    };
    if kinds[0] == Kind::Leaf || (rest.is_empty() && !real(at)) {
        conflicts.extend(rest.iter().map(|d| Conflict {
            path: at.to_owned(),
            kept: first.clone(),
            dropped: d.clone(),
        }));
        return Ok(Tree::Link(first.clone()));
    }
    let mut children: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (s, k) in sources.iter().zip(&kinds) {
        match k {
            Kind::Leaf => conflicts.push(Conflict {
                path: at.to_owned(),
                kept: first.clone(),
                dropped: s.clone(),
            }),
            Kind::Dir => {
                for name in list(s)? {
                    let p = format!("{s}/{name}");
                    children.entry(name).or_default().push(p);
                }
            }
        }
    }
    let mut dir = BTreeMap::new();
    for (name, srcs) in children {
        let p = if at.is_empty() {
            name.clone()
        } else {
            format!("{at}/{name}")
        };
        dir.insert(name, merge(&p, &srcs, stat, list, conflicts, real)?);
    }
    Ok(Tree::Dir(dir))
}

/// Next generation number.
pub fn next_generation(existing: &[u32]) -> u32 {
    existing.iter().max().map_or(1, |m| m + 1)
}

/// Generation a profile directory ("gen-N.I") belongs to.
pub fn generation_of(dir: &str) -> Option<u32> {
    dir.strip_prefix("gen-")?.split('.').next()?.parse().ok()
}

/// Generations `gc` removes: all but the newest `keep`, never one in `used`.
pub fn expired(existing: &[u32], used: &[u32], keep: usize) -> Vec<u32> {
    let mut g = existing.to_vec();
    g.sort_unstable_by(|a, b| b.cmp(a));
    g.into_iter()
        .skip(keep.max(1))
        .filter(|n| !used.contains(n))
        .collect()
}

/// `add`/`remove` on the managed package list: sorted, without duplicates.
pub fn with_packages(current: &[String], add: &[String]) -> Vec<String> {
    let mut v = [current, add].concat();
    v.sort();
    v.dedup();
    v
}

pub fn without_packages(current: &[String], remove: &[String]) -> Vec<String> {
    current
        .iter()
        .filter(|p| !remove.contains(p))
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(files: &[&str], srcs: &[&str]) -> (Tree, Vec<Conflict>) {
        let files: Vec<String> = files.iter().map(|s| s.to_string()).collect();
        let is_dir = |p: &str| files.iter().any(|f| f.starts_with(&format!("{p}/")));
        let stat = |p: &str| Ok::<_, ()>(if is_dir(p) { Kind::Dir } else { Kind::Leaf });
        let list = |p: &str| {
            let mut v: Vec<String> = files
                .iter()
                .filter_map(|f| f.strip_prefix(&format!("{p}/")))
                .map(|r| r.split('/').next().unwrap().to_owned())
                .collect();
            v.dedup();
            Ok(v)
        };
        let srcs: Vec<String> = srcs.iter().map(|s| s.to_string()).collect();
        let mut c = vec![];
        (
            merge("", &srcs, &stat, &list, &mut c, &str::is_empty).unwrap(),
            c,
        )
    }

    #[test]
    fn links_whole_directories_when_unique() {
        let (t, c) = run(&["/a/bin/x", "/b/bin/y", "/b/share/man/m"], &["/a", "/b"]);
        assert!(c.is_empty());
        let Tree::Dir(d) = t else { panic!() };
        assert_eq!(d["share"], Tree::Link("/b/share".into()));
        let Tree::Dir(bin) = &d["bin"] else { panic!() };
        assert_eq!(bin["x"], Tree::Link("/a/bin/x".into()));
        assert_eq!(bin["y"], Tree::Link("/b/bin/y".into()));
    }

    #[test]
    fn first_package_wins_conflicts() {
        let (t, c) = run(&["/a/bin/x", "/b/bin/x"], &["/a", "/b"]);
        let Tree::Dir(d) = t else { panic!() };
        let Tree::Dir(bin) = &d["bin"] else { panic!() };
        assert_eq!(bin["x"], Tree::Link("/a/bin/x".into()));
        assert_eq!(
            c,
            [Conflict {
                path: "bin/x".into(),
                kept: "/a/bin/x".into(),
                dropped: "/b/bin/x".into()
            }]
        );
    }

    #[test]
    fn single_package_still_gets_a_real_root() {
        let (t, _) = run(&["/a/bin/x"], &["/a"]);
        assert_eq!(
            t,
            Tree::Dir(BTreeMap::from([(
                "bin".into(),
                Tree::Link("/a/bin".into())
            )]))
        );
    }

    #[test]
    fn gc_keeps_current() {
        assert_eq!(expired(&[1, 2, 3, 4], &[1], 2), [2]);
        assert_eq!(expired(&[1, 2], &[2], 0), [1]);
        assert_eq!(generation_of("gen-12.3"), Some(12));
        assert_eq!(generation_of(".tmp-gen-1"), None);
        assert_eq!(next_generation(&[]), 1);
    }

    #[test]
    fn package_list_edits() {
        let l = vec!["b".to_string()];
        assert_eq!(with_packages(&l, &["a".into(), "b".into()]), ["a", "b"]);
        assert!(without_packages(&l, &["b".into()]).is_empty());
    }
}
