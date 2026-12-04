//! pkg42: a rootless, flake-based package manager for 42 workstations.
//!
//! `core` is pure; everything else is the imperative shell around it.
mod build;
mod commands;
mod complete;
mod core;
mod desktop;
mod devenv;
mod eval;
mod fetch;
mod fhs;
mod flake;
mod generation;
mod homeless;
mod http;
mod layout;
mod nar;
mod nixcompat;
mod own;
mod realise;
mod runner;
mod store;
mod substitute;
mod sys;
mod ui;
mod vfs;

use layout::Layout;
use std::ffi::OsString;
use std::path::Path;

fn main() {
    let mut args = std::env::args_os();
    let arg0 = args.next().unwrap_or_default();
    let name = Path::new(&arg0)
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    let args: Vec<OsString> = args.collect();
    let Some(layout) = Layout::from_env(|k| std::env::var(k).ok()) else {
        eprintln!("pkg: HOME is not set");
        std::process::exit(1);
    };
    let result = if let Some(key) = devenv::started_as(&layout) {
        devenv::shim(&layout, &key, &name, args)
    } else if nixcompat::wanted(&layout, &name) {
        // Evaluation can recurse deeply when values are dropped.
        std::thread::Builder::new()
            .stack_size(1 << 30)
            .spawn(move || nixcompat::main(layout, args))
            .expect("spawning a thread")
            .join()
            .unwrap_or_else(|_| Err(anyhow::anyhow!("internal error")))
    } else if !matches!(name.as_str(), own::COMMAND | own::OLD_COMMAND)
        && layout.shims().join(&name).is_symlink()
    {
        runner::shim(&layout, &name, args)
    } else if let Some(r) = runner::entry(&layout, &args) {
        // Namespaces can only be made while there is one thread.
        r
    } else {
        // Evaluation can recurse deeply when values are dropped.
        std::thread::Builder::new()
            .stack_size(1 << 30)
            .spawn(move || commands::main(layout, args))
            .expect("spawning a thread")
            .join()
            .unwrap_or_else(|_| Err(anyhow::anyhow!("internal error")))
    };
    if let Err(e) = result {
        eprintln!("pkg: {e:#}");
        std::process::exit(1);
    }
    // Skips dropping the evaluator's heap.
    std::process::exit(0);
}
