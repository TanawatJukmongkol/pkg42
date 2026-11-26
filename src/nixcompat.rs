//! A `nix` command for tools that expect one, direnv's `use flake` above all.
//! It knows only what they ask, and is not used if the profile has real Nix.
use crate::devenv;
use crate::flake::SYSTEM;
use crate::layout::Layout;
use crate::sys::Sys;
use anyhow::{Context, Result, bail};
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;

/// The version tools are told, new enough for what they check.
const VERSION: &str = "2.24.0";

/// Whether `nix` should be answered by us.
pub fn wanted(l: &Layout, name: &str) -> bool {
    // The profile's bin is a directory of links into the store.
    name == "nix" && fs::symlink_metadata(l.profiles().join("current/bin/nix")).is_err()
}

/// Global options and how many values each takes.
fn option(a: &str) -> Option<usize> {
    match a {
        "--extra-experimental-features" | "--experimental-features" => Some(1),
        "--option" => Some(2),
        "--no-warn-dirty"
        | "--impure"
        | "--quiet"
        | "-v"
        | "--verbose"
        | "-L"
        | "--print-build-logs"
        | "--accept-flake-config"
        | "--no-write-lock-file" => Some(0),
        _ => None,
    }
}

/// Arguments without global options.
fn plain(args: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match option(&args[i]) {
            Some(n) => i += 1 + n,
            None => {
                out.push(args[i].clone());
                i += 1;
            }
        }
    }
    out
}

/// Directory of a flake reference such as `.`, `./tools`, `path:x#` or `.#default`.
fn flake_dir(r: &str) -> Result<PathBuf> {
    let (path, attr) = r.split_once('#').unwrap_or((r, ""));
    let ok = ["", "default", &format!("devShells.{SYSTEM}.default")].contains(&attr);
    if !ok {
        bail!("only the default devShell is supported, not '#{attr}'");
    }
    let path = path.strip_prefix("path:").unwrap_or(path);
    let path = match path {
        "" => ".",
        p if p.contains(':') => bail!("only local flakes are supported, not '{r}'"),
        p => p,
    };
    let d = fs::canonicalize(path).with_context(|| format!("no directory {path}"))?;
    let found = d.ancestors().find(|a| a.join("flake.nix").is_file());
    found
        .map(Path::to_path_buf)
        .with_context(|| format!("no flake.nix in or above {}", d.display()))
}

pub fn main(layout: Layout, args: Vec<OsString>) -> Result<()> {
    let args: Vec<String> = args
        .into_iter()
        .map(|a| {
            a.into_string()
                .map_err(|a| anyhow::anyhow!("bad argument {a:?}"))
        })
        .collect::<Result<_>>()?;
    let args = plain(&args);
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    match words.as_slice() {
        ["--version"] | ["-V"] => {
            println!("nix (Nix) {VERSION}");
            Ok(())
        }
        ["print-dev-env", rest @ ..] => {
            let mut refs = Vec::new();
            let mut i = 0;
            while i < rest.len() {
                match rest[i] {
                    "--profile" => i += 1,
                    a if a.starts_with('-') => bail!("nix print-dev-env: '{a}' is not supported"),
                    a => refs.push(a),
                }
                i += 1;
            }
            let dir = match refs.as_slice() {
                [] => flake_dir(".")?,
                [r] => flake_dir(r)?,
                _ => bail!("nix print-dev-env: one flake at most"),
            };
            let sys = Rc::new(Sys::new(layout, false));
            devenv::print_dev_env(&sys, &dir)
        }
        // pkg42 keeps environments itself.
        ["profile", "wipe-history", ..] => Ok(()),
        _ => bail!(
            "this `nix` is pkg42's and only serves `nix print-dev-env` (direnv's `use flake`).\n\
             For the rest: pkg42 develop, pkg42 run, pkg42 build"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn global_options_are_skipped() {
        let a: Vec<String> = [
            "--extra-experimental-features",
            "nix-command flakes",
            "print-dev-env",
            "--profile",
            "p",
            "./tools",
        ]
        .map(String::from)
        .into();
        assert_eq!(plain(&a), ["print-dev-env", "--profile", "p", "./tools"]);
    }

    #[test]
    fn flake_references() {
        let t = tempfile::tempdir().unwrap();
        fs::write(t.path().join("flake.nix"), "{}").unwrap();
        fs::create_dir(t.path().join("sub")).unwrap();
        let root = fs::canonicalize(t.path()).unwrap();
        let p = t.path().display().to_string();
        assert_eq!(flake_dir(&p).unwrap(), root);
        assert_eq!(flake_dir(&format!("path:{p}/sub#")).unwrap(), root);
        assert_eq!(flake_dir(&format!("{p}#default")).unwrap(), root);
        assert!(flake_dir(&format!("{p}#other")).is_err());
        assert!(flake_dir("github:a/b").is_err());
    }
}
