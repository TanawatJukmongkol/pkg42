//! Ordering of realisation work.
use std::collections::{BTreeMap, BTreeSet};

/// What has to happen for one store path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Step<S, B> {
    Present,
    /// Copy from the temporary half of the store.
    Keep,
    Materialise,
    Substitute(S),
    Build(B),
}

/// Depth-first topological order, dependencies first. `None` on a cycle.
pub fn topo<K: Ord + Clone>(deps: &BTreeMap<K, BTreeSet<K>>) -> Option<Vec<K>> {
    let mut done = BTreeSet::new();
    let mut order = Vec::new();
    for root in deps.keys() {
        let mut active = BTreeSet::new();
        // Explicit stack: closures can be deep.
        let mut stack = vec![(root.clone(), false)];
        while let Some((k, expanded)) = stack.pop() {
            if expanded {
                active.remove(&k);
                if done.insert(k.clone()) {
                    order.push(k);
                }
                continue;
            }
            if done.contains(&k) {
                continue;
            }
            if !active.insert(k.clone()) {
                return None;
            }
            stack.push((k.clone(), true));
            for d in deps.get(&k).into_iter().flatten() {
                if *d == k || done.contains(d) {
                    continue;
                }
                if active.contains(d) {
                    return None;
                }
                stack.push((d.clone(), false));
            }
        }
    }
    Some(order)
}

/// Everything reachable from `roots`.
pub fn closure<K: Ord + Clone, E>(
    roots: impl IntoIterator<Item = K>,
    mut refs: impl FnMut(&K) -> Result<BTreeSet<K>, E>,
) -> Result<BTreeSet<K>, E> {
    let mut seen = BTreeSet::new();
    let mut todo: Vec<K> = roots.into_iter().collect();
    while let Some(k) = todo.pop() {
        if seen.insert(k.clone()) {
            todo.extend(refs(&k)?.into_iter().filter(|r| !seen.contains(r)));
        }
    }
    Ok(seen)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn g(e: &[(&str, &[&str])]) -> BTreeMap<String, BTreeSet<String>> {
        e.iter()
            .map(|(k, v)| (k.to_string(), v.iter().map(|s| s.to_string()).collect()))
            .collect()
    }

    #[test]
    fn orders_dependencies_first() {
        let o = topo(&g(&[("a", &["b", "c"]), ("b", &["c"]), ("c", &[])])).unwrap();
        assert_eq!(o, ["c", "b", "a"]);
    }

    #[test]
    fn diamond_and_self_reference() {
        let o = topo(&g(&[
            ("a", &["a", "b", "c"]),
            ("b", &["d"]),
            ("c", &["d"]),
            ("d", &["d"]),
        ]))
        .unwrap();
        assert_eq!(o.len(), 4);
        assert_eq!(o[0], "d");
        assert_eq!(o[3], "a");
    }

    #[test]
    fn detects_cycles() {
        assert!(topo(&g(&[("a", &["b"]), ("b", &["a"])])).is_none());
    }
}
