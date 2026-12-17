//! Pure evaluation of Nix code with snix-eval.
//!
//! The only readable files are store paths: flake sources (kept on goinfre) and
//! whatever is already in the store. Reading the output of a derivation realises it.
mod derivation;
mod errors;
mod import;
pub mod known;
pub(crate) mod util;

use crate::fetch::Tree;
use crate::store::{Half, parse};
use crate::sys::Sys;
use crate::vfs;
use anyhow::{Result, anyhow, bail};
use bytes::Bytes;
use known::{Known, Source};
use nix_compat::nixhash::NixHash;
use nix_compat::store_path::{StorePathName, build_ca_path};
use snix_eval::{ErrorKind, EvalIO, EvalMode, Evaluation, FileType, StdIO, Value};
use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap};
use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

const STORE: &str = "/nix/store";

pub struct EvalState {
    pub sys: Rc<Sys>,
    pub known: RefCell<Known>,
    imported: RefCell<HashMap<PathBuf, PathBuf>>,
    roots: RefCell<HashMap<String, PathBuf>>,
}

fn snix_err(e: impl std::error::Error + Send + Sync + 'static) -> ErrorKind {
    ErrorKind::SnixError(Arc::new(e))
}

impl EvalState {
    /// Makes a fetched source readable and usable as a build input.
    pub fn add_tree(&self, t: &Tree) {
        let from = self.sys.layout.sources().join(t.path.to_string());
        self.roots
            .borrow_mut()
            .insert(t.path.to_string(), from.clone());
        self.known
            .borrow_mut()
            .sources
            .insert(t.path.clone(), Source::Tree { from, keep: None });
    }

    /// Host location of a store path's root, realising it if needed.
    fn root(&self, base: &str) -> io::Result<PathBuf> {
        if let Some(p) = self.roots.borrow().get(base) {
            return Ok(p.clone());
        }
        let sp = parse(base).map_err(io::Error::other)?;
        if self
            .sys
            .store
            .info(&sp)
            .map_err(io::Error::other)?
            .is_none()
        {
            let known = self.known.borrow();
            if !known.sources.contains_key(&sp) && known.producer(&sp).is_none() {
                return Err(vfs::outside(&Path::new(STORE).join(base)));
            }
            crate::realise::realise(&self.sys, &known, std::slice::from_ref(&sp), Half::Temp)
                .map_err(|e| io::Error::other(format!("{e:#}")))?;
        }
        let p = self.sys.store.phys(&sp).map_err(io::Error::other)?;
        self.roots.borrow_mut().insert(base.to_owned(), p.clone());
        Ok(p)
    }

    /// Host location of `p`, with symlinks in all but the last component
    /// resolved inside the virtual store.
    pub fn phys(&self, p: &Path) -> io::Result<PathBuf> {
        self.resolve(p, false)
    }

    fn resolve(&self, p: &Path, follow_last: bool) -> io::Result<PathBuf> {
        vfs::resolve(p, follow_last, |base| self.root(base))
    }
}

/// Files that exist only inside the evaluator.
const BUILTIN_FILES: [(&str, &str); 1] = [(
    "/__corepkgs__/fetchurl.nix",
    include_str!("../nix/fetchurl.nix"),
)];

impl EvalIO for EvalState {
    fn path_exists(&self, p: &Path) -> io::Result<bool> {
        if p.starts_with("/__corepkgs__") {
            return Ok(true);
        }
        match self.resolve(p, true) {
            Ok(h) => Ok(h.try_exists().unwrap_or(false)),
            Err(e)
                if e.kind() == io::ErrorKind::NotFound
                    || e.kind() == io::ErrorKind::NotADirectory =>
            {
                Ok(false)
            }
            Err(e) => Err(e),
        }
    }

    fn open(&self, p: &Path) -> io::Result<Box<dyn io::Read>> {
        match BUILTIN_FILES.iter().find(|(n, _)| Path::new(n) == p) {
            Some((_, text)) => Ok(Box::new(text.as_bytes())),
            None => StdIO.open(&self.resolve(p, true)?),
        }
    }

    fn file_type(&self, p: &Path) -> io::Result<FileType> {
        if BUILTIN_FILES.iter().any(|(n, _)| Path::new(n) == p) {
            return Ok(FileType::Regular);
        }
        StdIO.file_type(&self.resolve(p, false)?)
    }

    fn read_dir(&self, p: &Path) -> io::Result<Vec<(Bytes, FileType)>> {
        StdIO.read_dir(&self.resolve(p, true)?)
    }

    fn import_path(&self, p: &Path) -> io::Result<PathBuf> {
        if let Some(s) = self.imported.borrow().get(p) {
            return Ok(s.clone());
        }
        let from = self.resolve(p, false)?;
        let hash = crate::nar::summarise(&from, &None, &BTreeSet::new())
            .map_err(|e| io::Error::other(format!("{e:#}")))?
            .hash;
        let name = StorePathName::from_os_str(p.file_name().unwrap_or_default())
            .map_err(io::Error::other)?;
        let sp = build_ca_path(name, true, &NixHash::Sha256(hash), [], false).to_owned();
        let out = PathBuf::from(sp.to_absolute_path());
        self.known
            .borrow_mut()
            .sources
            .insert(sp, Source::Tree { from, keep: None });
        self.imported.borrow_mut().insert(p.to_owned(), out.clone());
        Ok(out)
    }

    fn store_dir(&self) -> Option<String> {
        Some(STORE.into())
    }

    /// Pure evaluation: the environment is empty, except for
    /// `NIXPKGS_ALLOW_UNFREE`, which nixpkgs' own config reads via
    /// `builtins.getEnv` to gate unfree packages.
    fn get_env(&self, key: &OsStr) -> Option<OsString> {
        if key == "NIXPKGS_ALLOW_UNFREE" {
            std::env::var_os(key)
        } else {
            None
        }
    }
}

pub struct Evaluator {
    pub state: Rc<EvalState>,
}

impl Evaluator {
    pub fn new(sys: Rc<Sys>) -> Self {
        Self {
            state: Rc::new(EvalState {
                sys,
                known: RefCell::default(),
                imported: RefCell::default(),
                roots: RefCell::default(),
            }),
        }
    }

    /// Evaluates `code` and returns it as JSON.
    pub fn json(&self, code: &str) -> Result<serde_json::Value> {
        let io: Rc<dyn EvalIO> = self.state.clone();
        let eval = Evaluation::builder(io)
            .enable_import()
            .mode(EvalMode::Strict)
            .nix_path(Some("nix=/__corepkgs__".into()))
            .add_builtins(
                snix_eval::builtins::impure_builtins()
                    .into_iter()
                    .filter(|(n, _)| !matches!(*n, "currentTime" | "currentSystem")),
            )
            .add_builtins(derivation::derivation_builtins::builtins(
                self.state.clone(),
            ))
            .add_src_builtin("derivation", include_str!("../nix/derivation.nix"))
            .add_builtins(import::import_builtins(self.state.clone()))
            .build();
        let r = eval.evaluate(format!("builtins.toJSON ({code})"), None);
        if !r.errors.is_empty() {
            let text: Vec<String> = r.errors.iter().map(|e| e.fancy_format_str()).collect();
            let text = text.join("\n");
            if self.state.sys.verbose {
                bail!("evaluation failed\n{text}");
            }
            bail!(
                "evaluation failed (-L shows the full trace)\n{}",
                innermost(&text)
            );
        }
        match r.value {
            Some(Value::String(s)) => Ok(serde_json::from_slice(s.as_bytes())?),
            Some(Value::Catchable(c)) => bail!("evaluation failed: {c}"),
            v => Err(anyhow!("unexpected evaluation result: {v:?}")),
        }
    }
}

/// The error itself, without the trace that led to it. Snippets of generated
/// code are dropped as well.
fn innermost(trace: &str) -> String {
    let at = trace.rfind("\nerror").map_or(0, |i| i + 1);
    let err = trace[at..].trim_end();
    match err.split_once("\n  --> [code]") {
        Some((head, _)) => head.to_owned(),
        None => err.to_owned(),
    }
}

/// Nix string literal.
pub fn quote(s: &str) -> String {
    let body = s
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace("${", "\\${")
        .replace('\n', "\\n");
    format!("\"{body}\"")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn traces_are_shortened() {
        assert_eq!(
            innermost("note: a\n | x\nerror[E1]: b\n  --> f\n\n"),
            "error[E1]: b\n  --> f"
        );
        assert_eq!(
            innermost("note\nerror[E1]: b\n  --> [code]:1:1\n | junk"),
            "error[E1]: b"
        );
        assert_eq!(innermost("plain"), "plain");
    }

    #[test]
    fn quoting_neutralises_interpolation() {
        assert_eq!(quote("a\"${b}\\"), "\"a\\\"\\${b}\\\\\"");
    }
}
