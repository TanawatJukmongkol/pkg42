//! pkg42 installed by itself.
//!
//! The profile's pkg42 is copied to home, because the one in the store cannot
//! repair a store that was wiped. The copy also saves building it again: it goes
//! back into the store, under the hash recorded for it.
use crate::core::elf;
use crate::generation::Manifest;
use crate::layout::Layout;
use crate::nar;
use crate::store::{Half, Info, mkdirs, parse_abs, sri, write_atomic};
use crate::sys::Sys;
use anyhow::{Context, Result};
use nix_compat::store_path::StorePath;
use std::collections::BTreeSet;
use std::fs;
use std::io::Read;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

/// The command. Before 0.6.4 it was `pkg42`.
pub const COMMAND: &str = "pkg";
pub const OLD_COMMAND: &str = "pkg42";

/// Link in the directory of shims.
fn link(l: &Layout) -> PathBuf {
    l.shims().join(COMMAND)
}

fn target(name: &str) -> PathBuf {
    Path::new("../self").join(name).join("bin").join(COMMAND)
}

/// Name of the store path the copy in home is of.
pub fn installed(l: &Layout) -> Option<String> {
    let t = fs::read_link(link(l)).ok()?;
    let name = t.strip_prefix("../self").ok()?.iter().next()?.to_str()?;
    fs::metadata(link(l)).is_ok().then(|| name.to_owned())
}

fn is_static(p: &Path) -> bool {
    let mut head = Vec::new();
    fs::File::open(p)
        .and_then(|f| f.take(4096).read_to_end(&mut head))
        .is_ok()
        && elf::is_static(&head)
}

/// Copies the profile's pkg42, if it has one, to home. Needs the lock.
pub fn adopt(sys: &Sys, m: &Manifest) -> Result<()> {
    let l = &sys.layout;
    for path in &m.paths {
        let p = parse_abs(path)?;
        let src = l.store().join(p.to_string());
        let exe = src.join("bin").join(COMMAND);
        // `pkg` is a common name: only pkg42's own package counts.
        if !p.to_string().contains("-pkg42-") || !exe.is_file() {
            continue;
        }
        let name = p.to_string();
        if installed(l).as_ref() == Some(&name) {
            return Ok(());
        }
        let info = sys.store.kept(&p)?.context("not in the store")?;
        if !is_static(&exe) || info.refs()?.iter().any(|r| *r != p) {
            eprintln!("warning: {name} cannot start without the store: not using it outside");
            return Ok(());
        }
        let tmp = l.own().join(format!(".tmp-{name}"));
        let dest = l.own().join(&name);
        mkdirs(&l.own())?;
        nar::remove_tree(&tmp)?;
        nar::copy_canonical(&src, &None, &tmp)?;
        // Also reads back what home has room for.
        let hash = nar::summarise(&tmp, &None, &BTreeSet::new())?.hash;
        anyhow::ensure!(sri(&hash) == info.nar_hash, "{name} is damaged");
        nar::remove_tree(&dest)?;
        fs::rename(&tmp, &dest)?;
        write_atomic(
            &l.own().join(format!("{name}.json")),
            &serde_json::to_vec(&info)?,
        )?;
        mkdirs(&l.shims())?;
        let new = l.shims().join(format!(".{COMMAND}"));
        let _ = fs::remove_file(&new);
        symlink(target(&name), &new)?;
        fs::rename(&new, link(l))?;
        for e in fs::read_dir(l.own())? {
            let e = e?;
            let n = e.file_name();
            if n != *name && n != *format!("{name}.json") {
                nar::remove_tree(&e.path())?;
            }
        }
        return Ok(());
    }
    Ok(())
}

/// Puts the copy back into the store if it is wanted and missing there.
pub fn restore(sys: &Sys, wanted: &[StorePath]) -> Result<()> {
    let l = &sys.layout;
    for p in wanted {
        let src = l.own().join(p.to_string());
        let Ok(json) = fs::read(l.own().join(format!("{p}.json"))) else {
            continue;
        };
        let Ok(info) = serde_json::from_slice::<Info>(&json) else {
            continue;
        };
        if sys.store.has(p, Half::Kept)?
            || info.path != p.to_string()
            || !src.is_dir()
            || sri(&nar::summarise(&src, &None, &BTreeSet::new())?.hash) != info.nar_hash
        {
            continue;
        }
        sys.store.lock()?;
        sys.store
            .place(p, Half::Kept, |tmp| nar::copy_canonical(&src, &None, tmp))?;
        sys.store.register(&info, Half::Kept)?;
    }
    Ok(())
}
