//! Builtins that add things to the store or fetch them. All of them only
//! *record* a source; realisation happens later, if at all.
use super::errors::ImportError;
use super::known::Source;
use super::{EvalState, snix_err};
use crate::core::flakeref::FlakeRef;
use crate::nar;
use nix_compat::nixhash::{HashAlgo, NixHash, Sha256};
use nix_compat::store_path::{
    StorePath, StorePathName, StorePathRef, build_ca_path, build_text_path_from_content_digest,
};
use snix_eval::builtin_macros::builtins;
use snix_eval::builtins::coerce_value_to_path;
use snix_eval::generators::{self, Gen, GenCo};
use snix_eval::{ErrorKind, NixContextElement, NixString, Value};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::rc::Rc;

fn with_context(p: &StorePath) -> Value {
    let s = p.to_absolute_path();
    NixString::new_context_from(NixContextElement::Plain(s.clone()).into(), s).into()
}

fn name_of(bytes: &[u8]) -> Result<&StorePathName, ErrorKind> {
    StorePathName::from_slice(bytes).map_err(snix_err)
}

/// Evaluates a filter over a tree.
async fn filtered(
    state: &EvalState,
    co: &GenCo,
    path: &Path,
    filter: &Value,
) -> Result<BTreeSet<PathBuf>, ErrorKind> {
    let mut keep = BTreeSet::new();
    let mut todo = vec![PathBuf::new()];
    while let Some(rel) = todo.pop() {
        let dir = state.phys(&path.join(&rel))?;
        for e in std::fs::read_dir(dir)? {
            let e = e?;
            let rel = rel.join(e.file_name());
            let t = e.file_type()?;
            let kind = if t.is_dir() {
                "directory"
            } else if t.is_symlink() {
                "symlink"
            } else if t.is_file() {
                "regular"
            } else {
                "unknown"
            };
            let full = path.join(&rel);
            let args = [
                Value::String(full.as_os_str().as_encoded_bytes().into()),
                Value::String(kind.into()),
            ];
            let res = generators::request_call_with(co, filter.clone(), args).await;
            if generators::request_force(co, res).await.as_bool()? {
                if t.is_dir() {
                    todo.push(rel.clone());
                }
                keep.insert(rel);
            }
        }
    }
    Ok(keep)
}

#[allow(clippy::too_many_arguments)]
async fn import(
    state: &EvalState,
    co: &GenCo,
    path: PathBuf,
    name: Option<Vec<u8>>,
    filter: Option<Value>,
    recursive: bool,
    expect: Option<[u8; 32]>,
) -> Result<Value, ErrorKind> {
    let name = match name {
        Some(n) => n,
        None => path
            .file_name()
            .map(|n| n.as_encoded_bytes().to_vec())
            .unwrap_or_default(),
    };
    let name = name_of(&name)?;
    let from = state.phys(&path)?;
    let md = std::fs::symlink_metadata(&from)?;
    let (source, hash) = if recursive {
        let keep = match filter {
            Some(f) if md.is_dir() => Some(filtered(state, co, &path, &f).await?),
            _ => None,
        };
        let h = nar::summarise(&from, &keep, &BTreeSet::new())
            .map_err(snix_any)?
            .hash;
        (Source::Tree { from, keep }, h)
    } else {
        if !md.is_file() {
            return Err(ImportError::FlatImportOfNonFile(path).into());
        }
        let h: [u8; 32] = Sha256::digest_bytes(std::fs::read(&from)?).into();
        (Source::Flat { from }, h)
    };
    if let Some(e) = expect
        && e != hash
    {
        return Err(
            ImportError::HashMismatch(path, NixHash::Sha256(e), NixHash::Sha256(hash)).into(),
        );
    }
    let sp = build_ca_path(name, recursive, &NixHash::Sha256(hash), [], false).to_owned();
    state.known.borrow_mut().sources.insert(sp.clone(), source);
    Ok(with_context(&sp))
}

fn snix_any(e: anyhow::Error) -> ErrorKind {
    snix_err(super::errors::Other(format!("{e:#}")))
}

async fn opt_str(
    co: &GenCo,
    a: &snix_eval::NixAttrs,
    k: &str,
) -> Result<Option<Vec<u8>>, ErrorKind> {
    Ok(match a.select(k) {
        Some(v) => Some(
            generators::request_force(co, v.clone())
                .await
                .to_str()?
                .as_bytes()
                .to_vec(),
        ),
        None => None,
    })
}

fn utf8(v: Vec<u8>) -> Result<String, ErrorKind> {
    String::from_utf8(v).map_err(|_| ErrorKind::Utf8)
}

fn sha256(s: &str) -> Result<[u8; 32], ErrorKind> {
    match NixHash::from_str(s, Some(HashAlgo::Sha256)) {
        Ok(NixHash::Sha256(h)) => Ok(h),
        _ => Err(ErrorKind::InvalidHash(s.to_owned())),
    }
}

struct FetchArgs {
    url: String,
    name: Option<Vec<u8>>,
    hash: [u8; 32],
}

async fn fetch_args(co: &GenCo, args: Value, what: &str) -> Result<FetchArgs, ErrorKind> {
    let impure = || {
        snix_any(anyhow::anyhow!(
            "builtins.{what} needs a sha256 in a flake (pure evaluation)"
        ))
    };
    if args.to_str().is_ok() {
        return Err(impure());
    }
    let a = args.to_attrs()?;
    let url = opt_str(co, &a, "url")
        .await?
        .ok_or_else(|| ErrorKind::AttributeNotFound { name: "url".into() })?;
    let hash = opt_str(co, &a, "sha256").await?.ok_or_else(impure)?;
    Ok(FetchArgs {
        url: utf8(url)?,
        name: opt_str(co, &a, "name").await?,
        hash: sha256(&utf8(hash)?)?,
    })
}

#[builtins(state = "Rc<EvalState>")]
mod import_builtins {
    use super::*;
    use snix_eval::try_cek_to_value;

    #[builtin("path")]
    async fn builtin_path(
        state: Rc<EvalState>,
        co: GenCo,
        args: Value,
    ) -> Result<Value, ErrorKind> {
        let a = args.to_attrs()?;
        let p = generators::request_force(&co, a.select_required("path")?.clone()).await;
        let path = try_cek_to_value!(coerce_value_to_path(&co, p).await?);
        let filter = match a.select("filter") {
            Some(f) => Some(generators::request_force(&co, f.clone()).await),
            None => None,
        };
        let recursive = match a.select("recursive") {
            Some(v) => generators::request_force(&co, v.clone()).await.as_bool()?,
            None => true,
        };
        let expect = match opt_str(&co, &a, "sha256").await? {
            Some(h) if !h.is_empty() => Some(sha256(&utf8(h)?)?),
            _ => None,
        };
        let name = opt_str(&co, &a, "name").await?;
        import(&state, &co, path, name, filter, recursive, expect).await
    }

    #[builtin("filterSource")]
    async fn builtin_filter_source(
        state: Rc<EvalState>,
        co: GenCo,
        #[lazy] filter: Value,
        path: Value,
    ) -> Result<Value, ErrorKind> {
        let path = try_cek_to_value!(coerce_value_to_path(&co, path).await?);
        let filter = generators::request_force(&co, filter).await;
        import(&state, &co, path, None, Some(filter), true, None).await
    }

    #[builtin("storePath")]
    async fn builtin_store_path(
        state: Rc<EvalState>,
        co: GenCo,
        path: Value,
    ) -> Result<Value, ErrorKind> {
        let p = try_cek_to_value!(coerce_value_to_path(&co, path).await?);
        let (sp, _) = StorePathRef::from_absolute_path_full(&p)
            .map_err(|_| ImportError::PathNotAbsoluteOrInvalid(p.clone()))?;
        state.phys(&p)?;
        Ok(Value::String(NixString::new_context_from(
            [NixContextElement::Plain(sp.to_absolute_path())].into(),
            p.as_os_str().as_encoded_bytes(),
        )))
    }

    #[builtin("toFile")]
    async fn builtin_to_file(
        state: Rc<EvalState>,
        co: GenCo,
        name: Value,
        content: Value,
    ) -> Result<Value, ErrorKind> {
        if name.is_catchable() {
            return Ok(name);
        }
        if content.is_catchable() {
            return Ok(content);
        }
        let name = name.to_str()?;
        let content = content.to_contextful_str()?;
        if content.iter_ctx_derivation().count() > 0
            || content.iter_ctx_single_outputs().count() > 0
        {
            return Err(ErrorKind::UnexpectedContext);
        }
        let refs = content
            .iter_ctx_plain()
            .map(|p| StorePath::from_absolute_path(p.as_bytes()).map_err(snix_err))
            .collect::<Result<Vec<_>, _>>()?;
        let sp = build_text_path_from_content_digest(
            name_of(name.as_bytes())?,
            Sha256::digest_bytes(content.as_bytes()),
            refs.iter().map(|r| r.as_ref()),
        )
        .to_owned();
        let source = Source::Text {
            data: content.as_bytes().to_vec(),
            refs,
        };
        state.known.borrow_mut().sources.insert(sp.clone(), source);
        Ok(with_context(&sp))
    }

    #[builtin("fetchurl")]
    async fn builtin_fetchurl(
        state: Rc<EvalState>,
        co: GenCo,
        args: Value,
    ) -> Result<Value, ErrorKind> {
        let f = fetch_args(&co, args, "fetchurl").await?;
        let name = f.name.unwrap_or_else(|| {
            f.url
                .trim_end_matches('/')
                .rsplit('/')
                .next()
                .unwrap_or_default()
                .as_bytes()
                .to_vec()
        });
        let hash = NixHash::Sha256(f.hash);
        let sp = build_ca_path(name_of(&name)?, false, &hash, [], false).to_owned();
        state
            .known
            .borrow_mut()
            .sources
            .insert(sp.clone(), Source::Url { url: f.url, hash });
        Ok(with_context(&sp))
    }

    #[builtin("fetchTarball")]
    async fn builtin_fetch_tarball(
        state: Rc<EvalState>,
        co: GenCo,
        args: Value,
    ) -> Result<Value, ErrorKind> {
        let f = fetch_args(&co, args, "fetchTarball").await?;
        let name = f.name.unwrap_or_else(|| b"source".to_vec());
        let sp =
            build_ca_path(name_of(&name)?, true, &NixHash::Sha256(f.hash), [], false).to_owned();
        let source = Source::Tarball {
            url: f.url,
            nar_hash: f.hash,
        };
        state.known.borrow_mut().sources.insert(sp.clone(), source);
        Ok(with_context(&sp))
    }

    #[builtin("fetchTree")]
    async fn builtin_fetch_tree(
        state: Rc<EvalState>,
        co: GenCo,
        args: Value,
    ) -> Result<Value, ErrorKind> {
        let (json, _) = args.into_contextful_json(&co).await?;
        let r = match &json {
            serde_json::Value::String(s) => FlakeRef::parse(s),
            serde_json::Value::Object(o) => FlakeRef::from_attrs(o),
            _ => Err(anyhow::anyhow!("fetchTree expects an attribute set")),
        };
        fetch_locked(&state, &r.map_err(snix_any)?)
    }

    #[builtin("fetchGit")]
    async fn builtin_fetch_git(
        state: Rc<EvalState>,
        co: GenCo,
        args: Value,
    ) -> Result<Value, ErrorKind> {
        let (json, _) = args.into_contextful_json(&co).await?;
        let serde_json::Value::Object(mut o) = json else {
            return Err(snix_any(anyhow::anyhow!(
                "builtins.fetchGit needs a rev in a flake"
            )));
        };
        o.insert("type".into(), "git".into());
        fetch_locked(&state, &FlakeRef::from_attrs(&o).map_err(snix_any)?)
    }
}

fn fetch_locked(state: &EvalState, r: &FlakeRef) -> Result<Value, ErrorKind> {
    if !r.is_locked() {
        return Err(snix_any(anyhow::anyhow!(
            "fetching '{}' needs a rev or narHash in a flake (pure evaluation)",
            serde_json::Value::Object(r.to_attrs())
        )));
    }
    let t = crate::fetch::tree(&state.sys, r).map_err(snix_any)?;
    state.add_tree(&t);
    let mut attrs: Vec<(String, Value)> = vec![("outPath".into(), with_context(&t.path))];
    for (k, v) in crate::flake::source_info(&t.locked) {
        attrs.push((
            k,
            match v {
                serde_json::Value::Number(n) => Value::Integer(n.as_i64().unwrap_or_default()),
                serde_json::Value::String(s) => s.into(),
                _ => continue,
            },
        ));
    }
    Ok(Value::Attrs(snix_eval::NixAttrs::from_iter(attrs)))
}

pub use import_builtins::builtins as import_builtins;
