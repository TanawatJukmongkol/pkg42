//! Makes store paths exist: substitute what the cache has, build the rest.
use crate::build;
use crate::core::plan::{self, Step};
use crate::eval::known::{Known, Source};
use crate::fetch::{self, Scratch};
use crate::nar;
use crate::store::{Half, Info, parse_abs, sri};
use crate::substitute::{self, Remote};
use crate::sys::{Sys, human, par_map};
use crate::ui;
use anyhow::{Context, Result, anyhow, bail};
use nix_compat::nixhash::{NixHash, NixHashDigester};
use nix_compat::store_path::StorePath;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Provides /bin/sh in build sandboxes (static busybox, as in Nix).
pub const SANDBOX_SHELL: &str = "/nix/store/fvmj5qzl6a5zzh2zjn0lnm8iad0swk3q-busybox-1.37.0";

type Plan = BTreeMap<StorePath, Step<Remote, StorePath>>;
/// Paths that are to be kept.
type Kept = BTreeSet<StorePath>;
type Deps = BTreeMap<StorePath, BTreeSet<StorePath>>;

fn classify(
    sys: &Sys,
    known: &Known,
    p: &StorePath,
    half: Half,
) -> Result<Step<Remote, StorePath>> {
    if sys.store.has(p, half)? {
        return Ok(Step::Present);
    }
    if sys.store.has(p, Half::Temp)? {
        return Ok(Step::Keep);
    }
    // Local copies beat the network.
    if let Some(Source::Tree { .. } | Source::Flat { .. } | Source::Text { .. }) =
        known.sources.get(p)
    {
        return Ok(Step::Materialise);
    }
    if let Some(r) = substitute::query(sys, p)? {
        return Ok(Step::Substitute(r));
    }
    if known.sources.contains_key(p) {
        return Ok(Step::Materialise);
    }
    match known.producer(p) {
        Some(d) => Ok(Step::Build(d.drv_path().to_owned())),
        None => bail!("{p} is neither in the binary cache nor buildable"),
    }
}

/// Direct inputs of a derivation.
pub fn inputs(known: &Known, drv: &StorePath) -> Result<BTreeSet<StorePath>> {
    let d = known
        .drv(drv)
        .with_context(|| format!("unknown derivation {drv}"))?;
    let mut out: BTreeSet<StorePath> = d
        .input_sources()
        .iter()
        .filter(|s| known.drv(s).is_none())
        .cloned()
        .collect();
    for (p, names) in d.input_derivations() {
        let i = known
            .drv(p)
            .with_context(|| format!("unknown derivation {p}"))?;
        for n in names {
            out.insert(
                i.outputs()
                    .get(n)
                    .with_context(|| format!("{p} has no output {n}"))?
                    .clone(),
            );
        }
    }
    Ok(out)
}

/// Build inputs are temporary; what a kept path refers to is kept.
fn make_plan(
    sys: &Sys,
    known: &Known,
    wanted: &[StorePath],
    half: Half,
) -> Result<(Plan, Deps, Kept)> {
    let shell = parse_abs(SANDBOX_SHELL)?;
    let (mut plan, mut deps, mut kept) = (Plan::new(), Deps::new(), Kept::new());
    let mut frontier: Vec<(StorePath, Half)> = wanted.iter().map(|p| (p.clone(), half)).collect();
    while !frontier.is_empty() {
        let steps = par_map(&frontier, 24, |(p, h)| classify(sys, known, p, *h));
        let mut next = BTreeMap::new();
        for ((p, half), step) in frontier.into_iter().zip(steps) {
            let step = step?;
            let (d, for_them): (BTreeSet<StorePath>, Half) = match &step {
                Step::Present => (BTreeSet::new(), half),
                Step::Keep => (sys.store.info(&p)?.context("valid")?.refs()?, half),
                Step::Substitute(r) => (r.references.iter().cloned().collect(), half),
                Step::Materialise => match &known.sources[&p] {
                    Source::Text { refs, .. } => (refs.iter().cloned().collect(), half),
                    _ => (BTreeSet::new(), half),
                },
                Step::Build(drv) => {
                    let mut d = inputs(known, drv)?;
                    d.insert(shell.clone());
                    (d, Half::Temp)
                }
            };
            for q in d.iter().filter(|q| **q != p) {
                // Kept wins if both are asked for.
                let h = next.entry(q.clone()).or_insert(for_them);
                if for_them == Half::Kept {
                    *h = Half::Kept;
                }
            }
            if half == Half::Kept {
                kept.insert(p.clone());
            }
            plan.insert(p.clone(), step);
            deps.insert(p, d);
        }
        frontier = next
            .into_iter()
            .filter(|(p, h)| !plan.contains_key(p) || (*h == Half::Kept && !kept.contains(p)))
            .collect();
    }
    Ok((plan, deps, kept))
}

/// Makes `wanted` valid: in the kept half, with all they need, or anywhere.
pub fn realise(sys: &Sys, known: &Known, wanted: &[StorePath], half: Half) -> Result<()> {
    let mut wanted = wanted.to_vec();
    wanted.sort();
    wanted.dedup();
    let present = par_map(&wanted, 16, |p| sys.store.has(p, half))
        .into_iter()
        .collect::<Result<Vec<_>>>()?;
    if !present.contains(&false) {
        return Ok(());
    }
    sys.store.lock()?;
    let (plan, deps, kept) = make_plan(sys, known, &wanted, half)?;
    let order = plan::topo(&deps).context("dependency cycle")?;
    let half_of = |p: &StorePath| match kept.contains(p) {
        true => Half::Kept,
        false => Half::Temp,
    };
    let _frame = announce(&plan);
    fetch_all(sys, known, &plan, &kept, &order)?;
    for p in &order {
        if let Step::Build(drv) = &plan[p] {
            let d = known.drv(drv).expect("planned");
            let mut built = None;
            if !sys.store.has(p, Half::Temp)? {
                let inputs = inputs(known, drv)?;
                build::run(sys, d, &inputs, &parse_abs(SANDBOX_SHELL)?)
                    .with_context(|| format!("building {}", d.name()))?;
                built = Some(d.name().as_ref());
            }
            ui::done(&p.to_string(), false, built);
            // Results are built on goinfre.
            if kept.contains(p) {
                sys.store.keep(p)?;
            }
        }
        if !sys.store.has(p, half_of(p))? {
            // Fetched, but waiting for a path that had to be built first.
            fetch_all(sys, known, &plan, &kept, std::slice::from_ref(p))?;
        }
    }
    Ok(())
}

/// "hello-2.12" of "/nix/store/<hash>-hello-2.12.drv".
fn drv_name(d: &StorePath) -> String {
    d.name().to_string().trim_end_matches(".drv").to_owned()
}

/// The first `n` and how many more.
fn summary(names: &[String], n: usize) -> String {
    let mut s = names.iter().take(n).cloned().collect::<Vec<_>>().join(", ");
    if names.len() > n {
        s += &format!(" and {} more", names.len() - n);
    }
    s
}

/// Says what is going to happen, and starts the progress bar for it.
fn announce(plan: &Plan) -> ui::Frame {
    let subs: Vec<&Remote> = plan
        .values()
        .filter_map(|s| {
            if let Step::Substitute(r) = s {
                Some(r)
            } else {
                None
            }
        })
        .collect();
    let builds: BTreeSet<&StorePath> = plan
        .values()
        .filter_map(|s| {
            if let Step::Build(d) = s {
                Some(d)
            } else {
                None
            }
        })
        .collect();
    let download: u64 = subs.iter().map(|r| r.download).sum();
    if !subs.is_empty() {
        ui::say(&format!(
            "downloading {} paths ({}, {} unpacked)",
            subs.len(),
            human(subs.iter().map(|r| r.download).sum()),
            human(subs.iter().map(|r| r.nar_size).sum())
        ));
    }
    if !builds.is_empty() {
        // Names only; crates and the like can be many.
        let names: Vec<String> = builds.iter().map(|d| drv_name(d)).collect();
        ui::say(&format!(
            "building {} derivations: {}",
            names.len(),
            summary(&names, 8)
        ));
    }
    let work = plan
        .values()
        .filter(|s| !matches!(s, Step::Present))
        .count();
    ui::begin(work as u64, download)
}

/// Fetches in parallel; registers each path once its references are valid, so
/// an interrupted run keeps what it finished.
fn fetch_all(
    sys: &Sys,
    known: &Known,
    plan: &Plan,
    kept: &Kept,
    order: &[StorePath],
) -> Result<()> {
    let work: Vec<&StorePath> = order
        .iter()
        .filter(|p| {
            matches!(
                plan[p],
                Step::Substitute(_) | Step::Materialise | Step::Keep
            )
        })
        .collect();
    let total = work.len();
    let done = AtomicUsize::new(0);
    let ready: Mutex<Vec<(Info, Half)>> = Mutex::default();
    let results = par_map(&work, 8, |p| -> Result<()> {
        let half = match kept.contains(p) {
            true => Half::Kept,
            false => Half::Temp,
        };
        if sys.store.has(p, half)? {
            ui::done(&p.to_string(), false, None);
            return Ok(());
        }
        let info = match &plan[p] {
            Step::Substitute(r) => substitute::install(sys, r, half)?,
            Step::Keep => sys.store.copy_to_kept(p)?,
            _ => materialise(sys, p, &known.sources[p], half)?,
        };
        let n = done.fetch_add(1, Ordering::Relaxed) + 1;
        if sys.verbose || total > 1 {
            ui::note(&format!("[{n}/{total}] {}", p.name()));
        }
        ui::done(&p.to_string(), matches!(plan[p], Step::Substitute(_)), None);
        let mut q = ready.lock().expect("not poisoned");
        q.push((info, half));
        while let Some(i) = next_ready(sys, &q)? {
            let (info, half) = q.swap_remove(i);
            sys.store.register(&info, half)?;
        }
        Ok(())
    });
    results.into_iter().collect()
}

fn next_ready(sys: &Sys, q: &[(Info, Half)]) -> Result<Option<usize>> {
    for (i, (info, half)) in q.iter().enumerate() {
        let mut ok = true;
        for r in info.refs()? {
            if r.to_string() != info.path && !sys.store.has(&r, *half)? {
                ok = false;
                break;
            }
        }
        if ok {
            return Ok(Some(i));
        }
    }
    Ok(None)
}

fn materialise(sys: &Sys, p: &StorePath, s: &Source, half: Half) -> Result<Info> {
    let at = sys
        .store
        .place(p, half, |tmp| match s {
            Source::Tree { from, keep } => nar::copy_canonical(from, keep, tmp),
            Source::Flat { from } => put_file(tmp, &std::fs::read(from)?),
            Source::Text { data, .. } => put_file(tmp, data),
            Source::Url { url, hash } => download(sys, url, hash, tmp, false),
            Source::Tarball { url, nar_hash } => {
                let scratch = Scratch::new(&sys.layout.builds())?;
                ui::note(&format!("fetching {url}"));
                let (dir, _) = fetch::untar(sys, url, &scratch.0)?;
                let got = nar::summarise(&dir, &None, &BTreeSet::new())?.hash;
                if got != *nar_hash {
                    bail!("{url}: expected {}, got {}", sri(nar_hash), sri(&got));
                }
                nar::copy_canonical(&dir, &None, tmp)
            }
        })
        .with_context(|| format!("adding {p}"))?;
    let sum = nar::summarise(&at, &None, &BTreeSet::new())?;
    Ok(Info {
        path: p.to_string(),
        nar_hash: sri(&sum.hash),
        nar_size: sum.size,
        references: match s {
            Source::Text { refs, .. } => refs.iter().map(ToString::to_string).collect(),
            _ => vec![],
        },
        deriver: None,
        signatures: vec![],
    })
}

fn put_file(dest: &Path, data: &[u8]) -> Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o444)
        .open(dest)?;
    f.write_all(data)?;
    nar::set_mtime(dest)
}

/// Downloads a file, checking its flat hash.
pub fn download(sys: &Sys, url: &str, hash: &NixHash, dest: &Path, exec: bool) -> Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    ui::note(&format!("fetching {url}"));
    let mut body = sys.http.need(url)?;
    let mode = if exec { 0o555 } else { 0o444 };
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(dest)?;
    let mut h = NixHashDigester::new(hash.algo());
    let mut buf = vec![0u8; 256 << 10];
    loop {
        let n = body
            .read(&mut buf)
            .with_context(|| format!("reading {url}"))?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
        f.write_all(&buf[..n])?;
    }
    drop(f);
    nar::set_mtime(dest)?;
    let got = h.finalize();
    // An executable is hashed as a NAR; the caller verifies that one.
    if !exec && got != *hash {
        return Err(anyhow!("{url}: expected {hash}, got {got}"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_lists_are_cut() {
        let v: Vec<String> = (1..=10).map(|i| format!("p{i}")).collect();
        assert_eq!(summary(&v[..2], 8), "p1, p2");
        assert_eq!(summary(&v, 3), "p1, p2, p3 and 7 more");
        let d = crate::store::parse("0123456789abcdfghijklmnpqrsvwxyz-hello-2.12.drv").unwrap();
        assert_eq!(drv_name(&d), "hello-2.12");
    }
}
