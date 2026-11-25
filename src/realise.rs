//! Makes store paths exist: substitute what the cache has, build the rest.
use crate::build;
use crate::core::plan::{self, Step};
use crate::eval::known::{Known, Source};
use crate::fetch::{self, Scratch};
use crate::nar;
use crate::store::{Info, parse_abs, sri};
use crate::substitute::{self, Remote};
use crate::sys::{Sys, human, par_map};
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
type Deps = BTreeMap<StorePath, BTreeSet<StorePath>>;

fn classify(sys: &Sys, known: &Known, p: &StorePath) -> Result<Step<Remote, StorePath>> {
    if sys.store.info(p)?.is_some() {
        return Ok(Step::Present);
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

fn make_plan(sys: &Sys, known: &Known, wanted: &[StorePath]) -> Result<(Plan, Deps)> {
    let shell = parse_abs(SANDBOX_SHELL)?;
    let (mut plan, mut deps) = (Plan::new(), Deps::new());
    let mut frontier: Vec<StorePath> = wanted.to_vec();
    while !frontier.is_empty() {
        let steps = par_map(&frontier, 24, |p| classify(sys, known, p));
        let mut next = BTreeSet::new();
        for (p, step) in frontier.into_iter().zip(steps) {
            let step = step?;
            let d: BTreeSet<StorePath> = match &step {
                Step::Present => BTreeSet::new(),
                Step::Substitute(r) => r.references.iter().cloned().collect(),
                Step::Materialise => match &known.sources[&p] {
                    Source::Text { refs, .. } => refs.iter().cloned().collect(),
                    _ => BTreeSet::new(),
                },
                Step::Build(drv) => {
                    let mut d = inputs(known, drv)?;
                    d.insert(shell.clone());
                    d
                }
            };
            next.extend(d.iter().cloned());
            plan.insert(p.clone(), step);
            deps.insert(p, d);
        }
        frontier = next.into_iter().filter(|p| !plan.contains_key(p)).collect();
    }
    Ok((plan, deps))
}

pub fn realise(sys: &Sys, known: &Known, wanted: &[StorePath]) -> Result<()> {
    let mut wanted = wanted.to_vec();
    wanted.sort();
    wanted.dedup();
    let missing = par_map(&wanted, 16, |p| sys.store.info(p).map(|i| i.is_none()))
        .into_iter()
        .collect::<Result<Vec<_>>>()?;
    if !missing.contains(&true) {
        return Ok(());
    }
    sys.store.lock()?;
    let (plan, deps) = make_plan(sys, known, &wanted)?;
    let order = plan::topo(&deps).context("dependency cycle")?;
    announce(&plan);
    fetch_all(sys, known, &plan, &order)?;
    for p in &order {
        if let Step::Build(drv) = &plan[p]
            && sys.store.info(p)?.is_none()
        {
            let d = known.drv(drv).expect("planned");
            let inputs = inputs(known, drv)?;
            build::run(sys, d, &inputs, &parse_abs(SANDBOX_SHELL)?)
                .with_context(|| format!("building {}", d.name()))?;
        }
        if sys.store.info(p)?.is_none() {
            // Fetched, but waiting for a path that had to be built first.
            fetch_all(sys, known, &plan, std::slice::from_ref(p))?;
        }
    }
    Ok(())
}

fn announce(plan: &Plan) {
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
    if !subs.is_empty() {
        eprintln!(
            "downloading {} paths ({}, {} unpacked)",
            subs.len(),
            human(subs.iter().map(|r| r.download).sum()),
            human(subs.iter().map(|r| r.nar_size).sum())
        );
    }
    if !builds.is_empty() {
        eprintln!("building {} derivations:", builds.len());
        for d in builds {
            eprintln!("  {d}");
        }
    }
}

/// Fetches in parallel; registers each path once its references are valid, so
/// an interrupted run keeps what it finished.
fn fetch_all(sys: &Sys, known: &Known, plan: &Plan, order: &[StorePath]) -> Result<()> {
    let work: Vec<&StorePath> = order
        .iter()
        .filter(|p| matches!(plan[p], Step::Substitute(_) | Step::Materialise))
        .collect();
    let total = work.len();
    let done = AtomicUsize::new(0);
    let ready: Mutex<Vec<Info>> = Mutex::default();
    let results = par_map(&work, 8, |p| -> Result<()> {
        if sys.store.info(p)?.is_some() {
            return Ok(());
        }
        let info = match &plan[p] {
            Step::Substitute(r) => substitute::install(sys, r)?,
            _ => materialise(sys, p, &known.sources[p])?,
        };
        let n = done.fetch_add(1, Ordering::Relaxed) + 1;
        if sys.verbose || total > 1 {
            eprintln!("[{n}/{total}] {}", p.name());
        }
        let mut q = ready.lock().expect("not poisoned");
        q.push(info);
        while let Some(i) = next_ready(sys, &q)? {
            let info = q.swap_remove(i);
            sys.store.register(&info)?;
        }
        Ok(())
    });
    results.into_iter().collect()
}

fn next_ready(sys: &Sys, q: &[Info]) -> Result<Option<usize>> {
    for (i, info) in q.iter().enumerate() {
        let mut ok = true;
        for r in info.refs()? {
            if r.to_string() != info.path && sys.store.info(&r)?.is_none() {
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

fn materialise(sys: &Sys, p: &StorePath, s: &Source) -> Result<Info> {
    sys.store
        .place(p, |tmp| match s {
            Source::Tree { from, keep } => nar::copy_canonical(from, keep, tmp),
            Source::Flat { from } => put_file(tmp, &std::fs::read(from)?),
            Source::Text { data, .. } => put_file(tmp, data),
            Source::Url { url, hash } => download(sys, url, hash, tmp, false),
            Source::Tarball { url, nar_hash } => {
                let scratch = Scratch::new(&sys.layout.builds())?;
                eprintln!("fetching {url}");
                let (dir, _) = fetch::untar(sys, url, &scratch.0)?;
                let got = nar::summarise(&dir, &None, &BTreeSet::new())?.hash;
                if got != *nar_hash {
                    bail!("{url}: expected {}, got {}", sri(nar_hash), sri(&got));
                }
                nar::copy_canonical(&dir, &None, tmp)
            }
        })
        .with_context(|| format!("adding {p}"))?;
    let sum = nar::summarise(&sys.store.phys(p), &None, &BTreeSet::new())?;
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
    eprintln!("fetching {url}");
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
