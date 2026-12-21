//! The command line.
use crate::core::flakeref::{FlakeRef, Kind, split_installable};
use crate::core::lock::{Lock, Update};
use crate::core::plan;
use crate::core::profile as pure;
use crate::devenv;
use crate::eval::Evaluator;
use crate::eval::known::Known;
use crate::fhs;
use crate::flake::{self, Package};
use crate::generation::{self as gens, Manifest};
use crate::homeless;
use crate::http::decompress;
use crate::layout::Layout;
use crate::own;
use crate::realise;
use crate::runner;
use crate::store::{Half, mkdirs, parse, parse_abs, write_atomic};
use crate::sys::{Sys, human};
use anyhow::{Context, Result, anyhow, bail};
use nix_compat::nixhash::Sha256;
use nix_compat::store_path::StorePath;
use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fs;
use std::io::Read;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::rc::Rc;

const HELP: &str = "\
pkg - pkg42, rootless flake package manager for 42 workstations

  init [REF]               create ~/.config/pkg42/flake.nix; REF is a flake that
                           provides pkg42, which then installs itself
  add NAME...              add nixpkgs packages and install them
  remove NAME...           remove packages
  sync                     make the store match the flake (also after a wipe)
  update [INPUT...]        update flake inputs, then sync
  list [-q]                installed packages and their sizes (-q: names only)
  search TEXT              search nixpkgs
  run REF#PKG [ARGS...]    run a package without installing it
  shell -p PKG... [-- CMD...]    shell (or command) with packages in PATH;
                           PKG is a nixpkgs name or REF#PKG
  build REF#PKG...         build or download, print store paths
  generations              list generations
  rollback [N]             go back to the previous (or given) generation
  gc [--keep N] [--cache]  delete unused store paths (and local caches)
  env [SHELL]              code for ~/.zshrc, ~/.bashrc or config.fish: keeps the
                           environment up to date, also in projects (like direnv)
  allow, deny [DIR]        trust a project's flake.nix and load its devShell there
  reload                   make the devShell of this project again
  develop [-c CMD...]      devShell of this project, without the above
  doctor                   check this workstation

REF is a flake reference: `.`, `nixpkgs`, `github:owner/repo/branch`, ...
Options: -L show build logs, --fakeroot run as uid 0 (run and shell).
Files: ~/.config/pkg42 (config), ~/.local/share/pkg42 (generations, shims),
~/sgoinfre/pkg42 (store), ~/goinfre/.pkg42-cache (caches, build inputs and what
run, shell and build fetch); override them with
PKG42_CONFIG, PKG42_STATE, PKG42_ROOT and PKG42_CACHE.
";

pub fn main(layout: Layout, args: Vec<OsString>) -> Result<()> {
    let mut args: Vec<String> = args
        .into_iter()
        .map(|a| a.into_string().map_err(|a| anyhow!("bad argument {a:?}")))
        .collect::<Result<_>>()?;
    if args.is_empty() {
        print!("{HELP}");
        return Ok(());
    }
    let cmd = args.remove(0);
    // `run` and `shell` pass trailing words through: only look at leading options there.
    let own = match cmd.as_str() {
        "complete" => 0,
        // Options may follow the packages; the command begins after `--` (or `-c`).
        "shell" => args.iter().take_while(|a| *a != "--" && *a != "-c").count(),
        "run" | "develop" => args
            .iter()
            .take_while(|a| a.starts_with('-') && *a != "-c")
            .count(),
        _ => args.len(),
    };
    let mut flag = |names: &[&str]| {
        let at = args
            .iter()
            .take(own)
            .position(|a| names.contains(&a.as_str()));
        at.map(|i| args.remove(i)).is_some()
    };
    let verbose = flag(&["-L", "--logs"]);
    let fakeroot = matches!(cmd.as_str(), "run" | "shell") && flag(&["--fakeroot"]);
    let sys = Rc::new(Sys::new(layout, verbose));
    match cmd.as_str() {
        "init" => init(&sys, args.first()),
        "add" => edit(&sys, &args, true),
        "remove" | "rm" => edit(&sys, &args, false),
        "sync" => sync(&sys, &Update::Nothing),
        "update" => sync(
            &sys,
            &if args.is_empty() {
                Update::All
            } else {
                Update::Only(&args)
            },
        ),
        "list" | "ls" => list(&sys, args.iter().any(|a| a == "-q")),
        "complete" => crate::complete::run(&sys, args.get(1..).unwrap_or(&[])),
        "search" => search(&sys, &args),
        "run" => run(&sys, &args, fakeroot),
        "shell" => shell(&sys, &args, fakeroot),
        "build" => build(&sys, &args),
        "generations" => generations(&sys),
        "rollback" => rollback(&sys, args.first()),
        "gc" => gc(&sys, &args),
        "env" => devenv::hook(&sys.layout, args.first()),
        "export" => devenv::export(&sys, args.first().map_or("", String::as_str)),
        "allow" => devenv::allow(&sys.layout, args.first(), true),
        "deny" => devenv::allow(&sys.layout, args.first(), false),
        "reload" => devenv::reload(&sys.layout),
        "develop" => develop(&sys, &args),
        "doctor" => doctor(&sys),
        "help" | "-h" | "--help" => {
            print!("{HELP}");
            Ok(())
        }
        "--version" | "-V" => {
            println!("pkg {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        c => bail!("unknown command '{c}' (see pkg help)"),
    }
}

/// The initial flake.nix. Lines marked `@self` make pkg42 install itself.
fn template(own: Option<&str>) -> String {
    include_str!("nix/template.nix")
        .lines()
        .filter_map(|l| match (l.split_once(" # @self"), own) {
            (None, _) => Some(format!("{l}\n")),
            (Some((l, _)), Some(url)) => Some(format!("{}\n", l.replace("@url@", url))),
            (Some(_), None) => None,
        })
        .collect()
}

fn init(sys: &Sys, own: Option<&String>) -> Result<()> {
    let own = match own {
        None => None,
        Some(s) => Some(match installable(sys, s)?.0.kind {
            // Absolute, because the new flake is somewhere else.
            Kind::Path { path } if Path::new(&path).join(".git").exists() => {
                format!("git+file://{path}")
            }
            Kind::Path { path } => format!("path:{path}"),
            _ => s.clone(),
        }),
    };
    if let Some(bad) = own.as_ref().filter(|u| u.contains(['"', '\\', '$', '#'])) {
        bail!("'{bad}' cannot be used as an input");
    }
    let f = sys.layout.config.join("flake.nix");
    if f.exists() {
        bail!("{} exists already", f.display());
    }
    mkdirs(&sys.layout.config)?;
    write_atomic(&f, template(own.as_deref()).as_bytes())?;
    let p = sys.layout.config.join("packages.json");
    if !p.exists() {
        write_atomic(&p, b"[]\n")?;
    }
    println!("created {}", f.display());
    println!("next: pkg sync, pkg add ripgrep");
    Ok(())
}

fn read_packages(sys: &Sys) -> Result<Vec<String>> {
    let p = sys.layout.config.join("packages.json");
    let s =
        fs::read(&p).with_context(|| format!("reading {} (run `pkg init` first)", p.display()))?;
    serde_json::from_slice(&s).with_context(|| format!("{} must be a list of names", p.display()))
}

fn edit(sys: &Rc<Sys>, names: &[String], add: bool) -> Result<()> {
    if names.is_empty() {
        bail!("which packages?");
    }
    let names: Vec<String> = names
        .iter()
        .map(|n| n.trim_start_matches("nixpkgs#").to_owned())
        .collect();
    if let Some(bad) = names.iter().find(|n| n.contains(['#', ':', '/'])) {
        bail!(
            "'{bad}' is not a nixpkgs name; add other flakes as inputs in {}",
            sys.layout.config.join("flake.nix").display()
        );
    }
    let old = read_packages(sys)?;
    if add {
        known_names(sys, &names)?;
    }
    if !add && let Some(n) = names.iter().find(|n| !old.contains(n)) {
        bail!("'{n}' is not in packages.json");
    }
    let new = if add {
        pure::with_packages(&old, &names)
    } else {
        pure::without_packages(&old, &names)
    };
    let file = sys.layout.config.join("packages.json");
    let write =
        |l: &[String]| write_atomic(&file, (serde_json::to_string_pretty(l)? + "\n").as_bytes());
    write(&new)?;
    // A typo must not leave a broken configuration behind.
    sync(sys, &Update::Nothing).inspect_err(|_| {
        let _ = write(&old);
    })
}

/// Refuses names that the search index, if there is one already, does not know:
/// before packages.json is written, so that even a sync that gets killed cannot
/// leave a typo behind.
fn known_names(sys: &Sys, names: &[String]) -> Result<()> {
    let Ok(text) = fs::read_to_string(names_file(&index_path(sys))) else {
        return Ok(());
    };
    let index: Vec<&str> = text.lines().collect();
    for n in names {
        if index.binary_search(&n.as_str()).is_ok() {
            continue;
        }
        let near: Vec<&str> = index
            .iter()
            .filter(|i| i.contains(n.as_str()))
            .take(5)
            .copied()
            .collect();
        match near.is_empty() {
            true => bail!("nixpkgs has no package '{n}' (pkg search {n})"),
            false => bail!(
                "nixpkgs has no package '{n}'; did you mean: {}",
                near.join(", ")
            ),
        }
    }
    Ok(())
}

/// Evaluates an installable, going through the evaluation cache. The evaluator
/// is returned when it ran, because builds need its derivations.
fn evaluate(
    sys: &Rc<Sys>,
    r: &FlakeRef,
    up: &Update,
    attr: Option<&[String]>,
    half: Half,
) -> Result<(Vec<Package>, Evaluator)> {
    let eval = Evaluator::new(sys.clone());
    let f = flake::open(sys, &eval, r, up)?;
    let key = Sha256::digest_display(format_args!(
        "{}|{:x}|{}|{}|{}|{:?}",
        env!("CARGO_PKG_VERSION"),
        Sha256::digest_bytes(include_bytes!("nix/select.nix")),
        f.tree.path,
        f.dir,
        f.lock.render(),
        attr
    ));
    let file = sys.layout.cache.join("eval").join(format!("{key:x}.json"));
    if let Ok(s) = fs::read(&file)
        && let Ok(pkgs) = serde_json::from_slice::<Vec<Package>>(&s)
        && realise_packages(sys, &pkgs, &Known::default(), half, true)?
    {
        return Ok((pkgs, eval));
    }
    eprintln!("evaluating...");
    let pkgs = flake::packages(sys, &eval, &f, attr)?;
    mkdirs(&sys.layout.cache.join("eval"))?;
    write_atomic(&file, &serde_json::to_vec(&pkgs)?)?;
    Ok((pkgs, eval))
}

/// Realises what profiles need. With `only_check`, just reports whether it is all there.
fn realise_packages(
    sys: &Sys,
    pkgs: &[Package],
    known: &Known,
    half: Half,
    only_check: bool,
) -> Result<bool> {
    let paths = |kind: (bool, bool), opencl: bool| -> Result<Vec<StorePath>> {
        pkgs.iter()
            .filter(|p| (p.driver, p.driver32) == kind && (opencl || !p.opencl))
            .flat_map(Package::installed)
            .map(|p| parse_abs(&p))
            .collect()
    };
    let mut graphics = None;
    for kind in [(false, false), (true, false), (false, true)] {
        let needed = if kind == (false, false) || paths(kind, true)?.is_empty() {
            true
        } else {
            let g = match graphics {
                Some(g) => g,
                None => *graphics.insert(uses_graphics(sys, pkgs)?),
            };
            if kind.0 { g.wide } else { g.narrow }
        };
        let opencl = graphics.is_some_and(|g| g.opencl);
        let paths = paths(kind, opencl)?;
        if paths.is_empty() || !needed {
            continue;
        }
        if only_check {
            for p in &paths {
                if !sys.store.has(p, half)? {
                    return Ok(false);
                }
            }
        } else {
            if half == Half::Kept {
                own::restore(sys, &paths)?;
            }
            realise::realise(sys, known, &paths, half)?;
        }
    }
    Ok(true)
}

/// Which drivers the closure loads.
#[derive(Clone, Copy, Debug, Default)]
struct Graphics {
    /// OpenGL, Vulkan or OpenCL, from 64-bit programs.
    wide: bool,
    /// The same from 32-bit programs.
    narrow: bool,
    /// OpenCL from 64-bit programs.
    opencl: bool,
}

/// Does anything in the closure load OpenGL, Vulkan or OpenCL drivers, as 64-bit
/// and as 32-bit programs? They are too big to have otherwise. Steam's closure
/// has both.
fn uses_graphics(sys: &Sys, pkgs: &[Package]) -> Result<Graphics> {
    let roots = pkgs
        .iter()
        .filter(|p| !p.driver && !p.driver32)
        .flat_map(Package::installed)
        .map(|p| parse_abs(&p))
        .collect::<Result<Vec<_>>>()?;
    let mut g = Graphics::default();
    for p in sys.store.closure(roots)? {
        let n = p.name().to_string();
        let lib = if n.starts_with("libglvnd-") {
            "lib/libGL.so.1"
        } else if n.starts_with("vulkan-loader-") {
            "lib/libvulkan.so.1"
        } else if n.starts_with("ocl-icd-") {
            "lib/libOpenCL.so.1"
        } else {
            continue;
        };
        // The name says nothing about the word size; the ELF class does.
        let abs = p.to_absolute_path();
        if elf_class(&sys.layout, &format!("{abs}/{lib}")) == Some(1) {
            g.narrow = true;
        } else {
            g.wide = true;
            g.opencl |= lib == "lib/libOpenCL.so.1";
        }
    }
    Ok(g)
}

/// 1 for 32-bit, 2 for 64-bit, if `p` is an ELF file in the store.
fn elf_class(l: &crate::layout::Layout, p: &str) -> Option<u8> {
    use std::io::Read;
    let mut head = [0u8; 5];
    std::fs::File::open(crate::fhs::host(l, p).ok()?)
        .ok()?
        .read_exact(&mut head)
        .ok()?;
    (head[..4] == *b"\x7fELF").then_some(head[4])
}

fn obtain(
    sys: &Rc<Sys>,
    r: &FlakeRef,
    up: &Update,
    attr: Option<&[String]>,
) -> Result<Vec<Package>> {
    // The profile is kept, single packages are not.
    let half = match attr {
        None => Half::Kept,
        Some(_) => Half::Temp,
    };
    let (pkgs, eval) = evaluate(sys, r, up, attr, half)?;
    realise_packages(sys, &pkgs, &eval.state.known.borrow(), half, false)?;
    Ok(pkgs)
}

fn config_ref(sys: &Sys) -> Result<FlakeRef> {
    if !sys.layout.config.join("flake.nix").exists() {
        bail!(
            "no {} (run `pkg init` first)",
            sys.layout.config.join("flake.nix").display()
        );
    }
    Ok(FlakeRef::path(sys.layout.config.to_string_lossy()))
}

fn sync(sys: &Rc<Sys>, up: &Update) -> Result<()> {
    let pkgs = obtain(sys, &config_ref(sys)?, up, None)?;
    let mut m = Manifest::of(&pkgs);
    let g = uses_graphics(sys, &pkgs)?;
    if !g.wide {
        m.drivers.clear();
    }
    if !g.opencl {
        let cl: Vec<String> = pkgs
            .iter()
            .filter(|p| p.opencl)
            .flat_map(Package::installed)
            .collect();
        m.drivers.retain(|d| !cl.contains(d));
    }
    if !g.narrow {
        m.drivers32.clear();
    }
    // The default drivers come from the flake's `nixpkgs` input; a profile that
    // gets nixpkgs some other way has none, and OpenGL fails at run time.
    for (uses, none, out) in [
        (g.wide, m.drivers.is_empty(), "drivers"),
        (g.narrow, m.drivers32.is_empty(), "drivers32"),
    ] {
        if uses && none {
            eprintln!(
                "warning: programs here use OpenGL, Vulkan or OpenCL, but the profile has \
                 no {out}: it has no `nixpkgs` input to take Mesa from. Give it a \
                 `{out}.<system>` output (a list of driver packages)."
            );
        }
    }
    sys.store.lock()?;
    let before = own::installed(&sys.layout);
    own::adopt(sys, &m)?;
    if own::installed(&sys.layout) != before {
        // The new pkg42 may want something else. Nothing is recorded yet, so that
        // an upgrade is one generation.
        resync(sys)?;
    }
    let n = gens::record(&sys.layout, &m)?;
    let bins = switch(sys, n, &m)?;
    println!(
        "generation {n}: {} packages, {bins} commands",
        m.names.len()
    );
    if let Some(g) = m.gc.filter(|g| g.auto) {
        // The new generation is in place; a failure here loses nothing.
        if let Err(e) = collect(sys, g.keep, false) {
            eprintln!("warning: automatic gc failed: {e:#}");
        }
    }
    if std::env::var_os(devenv::STATE).is_none() {
        let own = sys.layout.shims().join(own::COMMAND);
        let me = match own.exists() {
            true => own.display().to_string(),
            false => own::COMMAND.into(),
        };
        println!("put this in ~/.zshrc, or open a new shell if it is:  eval \"$({me} env)\"");
    }
    Ok(())
}

/// Lets the pkg42 that has just been installed do it again.
fn resync(sys: &Sys) -> Result<()> {
    const ONCE: &str = "PKG42_RESYNC";
    if std::env::var_os(ONCE).is_some() {
        return Ok(());
    }
    eprintln!("installed another pkg42, which takes over");
    let e = Command::new(sys.layout.shims().join(own::COMMAND))
        .arg("sync")
        .env(ONCE, "1")
        .exec();
    Err(e).context("running the installed pkg42")
}

/// Switches to a generation; returns the number of commands.
fn switch(sys: &Sys, n: u32, m: &Manifest) -> Result<usize> {
    own::adopt(sys, m)?;
    let bins = gens::activate(&sys.layout, n, m)?;
    fhs::layer(&sys.layout, &[])?;
    Ok(bins)
}

/// Packages and what they take up on sgoinfre.
fn list(sys: &Sys, names_only: bool) -> Result<()> {
    let l = &sys.layout;
    let n = gens::current(l).context("nothing installed yet")?;
    let m = gens::manifest(l, n)?;
    if names_only {
        for p in m.names {
            println!("{p}");
        }
        return Ok(());
    }
    // Outputs are named after their package: hello-2.12, hello-2.12-man.
    let of = |name: &str| -> Vec<String> {
        m.paths
            .iter()
            .filter(|p| {
                let base = p.trim_start_matches("/nix/store/");
                let pname = base.split_once('-').map_or("", |(_, n)| n);
                pname == name || pname.starts_with(&format!("{name}-"))
            })
            .cloned()
            .collect()
    };
    let mut rows: Vec<(String, Vec<String>)> = m.names.iter().map(|n| (n.clone(), of(n))).collect();
    if !m.loader.is_empty() {
        rows.push(("(libraries for other programs)".into(), m.loader.clone()));
    }
    if !m.drivers.is_empty() {
        rows.push(("(graphics drivers)".into(), m.drivers.clone()));
    }
    if !m.drivers32.is_empty() {
        rows.push(("(32-bit graphics drivers)".into(), m.drivers32.clone()));
    }
    let mut closures = Vec::new();
    for (_, paths) in &rows {
        let roots = paths
            .iter()
            .map(|p| parse_abs(p))
            .collect::<Result<Vec<_>>>()?;
        closures.push(sys.store.closure(roots).ok());
    }
    let mut users: std::collections::HashMap<&StorePath, usize> = Default::default();
    for c in closures.iter().flatten() {
        for p in c {
            *users.entry(p).or_default() += 1;
        }
    }
    let size = |p: &StorePath| sys.store.kept(p).ok().flatten().map_or(0, |i| i.nar_size);
    let width = rows.iter().map(|r| r.0.len()).max().unwrap_or(0);
    println!("{:width$}  {:>10}  {:>10}", "", "with deps", "only its");
    for ((name, _), c) in rows.iter().zip(&closures) {
        match c {
            Some(c) => {
                let all: u64 = c.iter().map(size).sum();
                let own: u64 = c.iter().filter(|p| users[p] == 1).map(size).sum();
                println!("{name:width$}  {:>10}  {:>10}", human(all), human(own));
            }
            None => println!("{name:width$}  {:>10}", "missing: run `pkg sync`"),
        }
    }
    let total: u64 = users.keys().map(|p| size(p)).sum();
    println!(
        "{:width$}  {:>10}",
        format!("{} packages", m.names.len()),
        human(total)
    );
    list_overlays(l, &m);
    Ok(())
}

/// What the overlays of packages (homeless) take up in home.
fn list_overlays(l: &Layout, m: &Manifest) {
    let dirs = homeless::list(l);
    if dirs.is_empty() {
        return;
    }
    let kept = m
        .homeless
        .as_ref()
        .map(|h| h.installed())
        .unwrap_or_default();
    println!(
        "\ndotfiles of packages, in {}:",
        homeless::overlays(l).display()
    );
    let width = dirs.iter().map(|d| d.0.len()).max().unwrap_or(0);
    let mut total = 0;
    for (name, dir) in &dirs {
        let size = gens::dir_size(dir);
        total += size;
        let note = if m.homeless.is_none() {
            "  (homeless is off)"
        } else if !kept.contains(name) {
            "  (not installed: `pkg gc` deletes it)"
        } else {
            ""
        };
        println!("{name:width$}  {:>10}{note}", human(size));
    }
    println!("{:width$}  {:>10}", "in home", human(total));
}

/// Deletes, after asking, the overlays of packages that no generation has.
fn collect_overlays(l: &Layout) -> Result<()> {
    let mut kept = BTreeSet::new();
    for n in gens::list(l)? {
        match gens::manifest(l, n)?.homeless {
            Some(h) => kept.extend(h.installed()),
            // Without homeless, nothing says which are not needed.
            None => return Ok(()),
        }
    }
    if kept.is_empty() {
        return Ok(());
    }
    let mounts = fhs::mounts();
    let mut gone: Vec<(String, PathBuf)> = homeless::list(l)
        .into_iter()
        .filter(|(n, _)| !kept.contains(n))
        .collect();
    gone.retain(|(n, _)| {
        let busy = homeless::in_use(n, &mounts);
        if busy {
            println!("the dotfiles of {n} are in use by a running program: kept");
        }
        !busy
    });
    if gone.is_empty() {
        return Ok(());
    }
    println!("dotfiles of packages that are no longer installed:");
    for (name, dir) in &gone {
        println!("  {name}  {}", human(gens::dir_size(dir)));
    }
    use std::io::IsTerminal;
    if !std::io::stdin().is_terminal() {
        println!("kept: run `pkg gc` in a terminal to delete them");
        return Ok(());
    }
    print!("delete them? [y/N] ");
    std::io::Write::flush(&mut std::io::stdout())?;
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    if !matches!(answer.trim(), "y" | "Y" | "yes") {
        println!("kept them");
        return Ok(());
    }
    for (name, dir) in &gone {
        crate::nar::remove_tree(dir)?;
        println!("deleted the dotfiles of {name}");
    }
    Ok(())
}

/// Parses an installable; ids resolve to the inputs of the user's own flake first.
fn installable(sys: &Sys, s: &str) -> Result<(FlakeRef, Vec<String>)> {
    let (r, attr) = split_installable(s);
    let r = if r.is_empty() { "." } else { r };
    let local = r == "." || r == ".." || r.starts_with(['/', '.', '~']) || r.starts_with("path:");
    if local {
        let (p, dir) = r
            .trim_start_matches("path:")
            .split_once("?dir=")
            .unwrap_or((r.trim_start_matches("path:"), ""));
        let p = fs::canonicalize(p).with_context(|| format!("no such directory '{p}'"))?;
        let mut f = FlakeRef::path(p.to_string_lossy());
        f.dir = (!dir.is_empty()).then(|| dir.to_owned());
        return Ok((f, attr));
    }
    let f = FlakeRef::parse(r)?;
    if let Kind::Indirect { id } = &f.kind
        && f.reference.is_none()
        && f.rev.is_none()
        && let Ok(text) = fs::read_to_string(sys.layout.config.join("flake.lock"))
    {
        let lock = Lock::parse(&text)?;
        let node = lock
            .walk(std::slice::from_ref(id))
            .and_then(|k| lock.nodes.get(k));
        if let Some(locked) = node.and_then(|n| n.locked.as_ref()) {
            return Ok((FlakeRef::from_attrs(locked)?, attr));
        }
    }
    Ok((f, attr))
}

fn get(sys: &Rc<Sys>, s: &str) -> Result<Package> {
    let (r, attr) = installable(sys, s)?;
    obtain(sys, &r, &Update::Nothing, Some(&attr))?
        .pop()
        .context("no such package")
}

fn build(sys: &Rc<Sys>, refs: &[String]) -> Result<()> {
    let here = [".".to_owned()];
    for s in if refs.is_empty() { &here[..] } else { refs } {
        for p in get(sys, s)?.installed() {
            println!("{}", sys.store.phys(&parse_abs(&p)?)?.display());
        }
    }
    Ok(())
}

fn run(sys: &Rc<Sys>, args: &[String], fakeroot: bool) -> Result<()> {
    let (s, rest) = args.split_first().context("run what?")?;
    let rest = if rest.first().is_some_and(|a| a == "--") {
        &rest[1..]
    } else {
        rest
    };
    let p = get(sys, s)?;
    let paths = p.installed();
    let bin = format!(
        "{}/bin/{}",
        paths.first().context("package has no output")?,
        p.main
    );
    let argv: Vec<OsString> = std::iter::once(bin.into())
        .chain(rest.iter().map(Into::into))
        .collect();
    // Its package decides its home (homeless).
    runner::reenter(&argv, &paths, fakeroot, Some(&p.attr))
}

/// `shell -p PKG... -- CMD...`, or the older `shell REF#PKG... -c CMD...`.
fn shell(sys: &Rc<Sys>, args: &[String], fakeroot: bool) -> Result<()> {
    let at = args
        .iter()
        .position(|a| a == "--" || a == "-c")
        .unwrap_or(args.len());
    let mut path = Vec::new();
    for s in shell_packages(&args[..at])? {
        path.extend(get(sys, &s)?.installed());
    }
    let argv: Vec<OsString> = match args.get(at + 1..) {
        Some(c) if !c.is_empty() => c.iter().map(Into::into).collect(),
        _ => vec![std::env::var_os("SHELL").unwrap_or_else(|| "/bin/sh".into())],
    };
    runner::reenter(&argv, &path, fakeroot, None)
}

/// What `shell` gets: after `-p`, a bare name is an attribute of nixpkgs.
fn shell_packages(words: &[String]) -> Result<Vec<String>> {
    let mut names = false;
    let mut v = Vec::new();
    for w in words {
        if w == "-p" || w == "--packages" {
            names = true;
        } else if w.starts_with('-') {
            bail!("unknown option '{w}'");
        } else if names && !w.contains('#') && !w.starts_with(['.', '/', '~']) {
            v.push(format!("nixpkgs#{w}"));
        } else {
            v.push(w.clone());
        }
    }
    Ok(v)
}

fn develop(sys: &Rc<Sys>, args: &[String]) -> Result<()> {
    let argv: Vec<OsString> = match args.split_first() {
        Some((c, rest)) if c == "-c" && !rest.is_empty() => rest.iter().map(Into::into).collect(),
        Some((a, _)) => bail!("unexpected '{a}'"),
        None => vec![std::env::var_os("SHELL").unwrap_or_else(|| "/bin/sh".into())],
    };
    devenv::develop(sys, &argv)
}

fn generations(sys: &Sys) -> Result<()> {
    let cur = gens::current(&sys.layout);
    for n in gens::list(&sys.layout)? {
        let m = gens::manifest(&sys.layout, n)?;
        println!(
            "{n}{} {}",
            if Some(n) == cur { " *" } else { "  " },
            m.names.join(" ")
        );
    }
    Ok(())
}

fn rollback(sys: &Rc<Sys>, to: Option<&String>) -> Result<()> {
    let cur = gens::current(&sys.layout).context("no generations yet")?;
    let n = match to {
        Some(s) => s
            .parse()
            .with_context(|| format!("'{s}' is not a generation number"))?,
        None => gens::list(&sys.layout)?
            .into_iter()
            .rfind(|n| *n < cur)
            .context("no earlier generation")?,
    };
    let m = gens::manifest(&sys.layout, n)?;
    gens::restore_config(&sys.layout, n)?;
    let paths: Vec<StorePath> = m.roots().map(|p| parse_abs(p)).collect::<Result<_>>()?;
    own::restore(sys, &paths)?;
    // Usually everything is in the store or the cache; locally built paths may need evaluation.
    if realise::realise(sys, &Known::default(), &paths, Half::Kept).is_err() {
        obtain(sys, &config_ref(sys)?, &Update::Nothing, None)?;
    }
    sys.store.lock()?;
    let bins = switch(sys, n, &m)?;
    println!("generation {n}: {bins} commands");
    Ok(())
}

/// How the temporary store shows up in mount tables.
fn temp_name(l: &Layout) -> String {
    let p = l.temp();
    fs::canonicalize(&p).unwrap_or(p).display().to_string()
}

fn gc(sys: &Sys, args: &[String]) -> Result<()> {
    let keep = match args.iter().position(|a| a == "--keep") {
        Some(i) => args
            .get(i + 1)
            .and_then(|s| s.parse().ok())
            .context("--keep needs a number")?,
        // What the profile says, else 3.
        None => gens::current(&sys.layout)
            .and_then(|n| gens::manifest(&sys.layout, n).ok())
            .and_then(|m| m.gc)
            .map_or(3, |g| g.keep),
    };
    collect(sys, keep, true)?;
    collect_overlays(&sys.layout)?;
    if args.iter().any(|a| a == "--cache") {
        let l = &sys.layout;
        let size = gens::dir_size(&l.cache);
        for d in ["sources", "build", "logs", "eval", "index"] {
            crate::nar::remove_tree(&l.cache.join(d))?;
        }
        println!("cleared local caches, freed {}", human(size));
    }
    Ok(())
}

/// Deletes all but the newest `keep` generations and what only they need. With
/// `temp`, also empties the temporary store on goinfre, which holds the shells
/// of `pkg develop` and direnv: an automatic gc leaves it alone.
fn collect(sys: &Sys, keep: usize, temp: bool) -> Result<()> {
    sys.store.lock()?;
    let l = &sys.layout;
    let used: Vec<u32> = gens::current(l)
        .into_iter()
        .chain(gens::active(l))
        .collect();
    for n in pure::expired(&gens::list(l)?, &used, keep) {
        gens::remove(l, n)?;
        println!("removed generation {n}");
    }
    let mut roots = BTreeSet::new();
    for n in gens::list(l)? {
        for p in gens::manifest(l, n)?.roots() {
            roots.insert(parse_abs(p)?);
        }
    }
    let live = plan::closure(roots, |p| match sys.store.kept(p)? {
        Some(i) => i.refs(),
        None => Ok(BTreeSet::new()),
    })?;
    let (mut count, mut freed) = (0, 0);
    for name in sys.store.list()? {
        match parse(&name) {
            Ok(p) if live.contains(&p) && sys.store.kept(&p)?.is_some() => {}
            Ok(p) => {
                freed += sys.store.kept(&p)?.map_or(0, |i| i.nar_size);
                sys.store.delete(&p)?;
                count += 1;
            }
            Err(_) => crate::nar::remove_tree(&l.store().join(&name))?,
        }
    }
    sys.store.sweep()?;
    fhs::sweep(l)?;
    println!("sgoinfre: deleted {count} paths, freed {}", human(freed));
    if !temp {
        return Ok(());
    }
    if fhs::mounts().iter().any(|m| m.contains(&*temp_name(l))) {
        println!("goinfre: temporary packages are in use, keeping them");
    } else {
        println!("goinfre: freed {}", human(sys.store.clear_temp()?));
        devenv::clear(l)?;
    }
    Ok(())
}

/// The package index of the user's nixpkgs: [name, version, description].
/// Downloaded if older than a week. `wait`: block until a download already in
/// progress (elsewhere) finishes, instead of returning whatever is on disk.
pub fn index(sys: &Sys, wait: bool) -> Result<PathBuf> {
    let channel = search_channel(sys);
    let dir = sys.layout.cache.join("index");
    let f = dir.join(format!("{channel}.json"));
    let is_fresh = |f: &Path| {
        fs::metadata(f)
            .and_then(|m| m.modified())
            .is_ok_and(|t| t.elapsed().is_ok_and(|e| e.as_secs() < 7 * 86400))
    };
    if is_fresh(&f) {
        return Ok(f);
    }
    mkdirs(&dir)?;
    // At most one download at a time: an unguarded one here once let every Tab
    // press spawn its own, piling up until the workstation froze.
    let how = if wait {
        libc::LOCK_EX
    } else {
        libc::LOCK_EX | libc::LOCK_NB
    };
    let Ok(_lock) = crate::fetch::lock_file(&f.with_extension("lock"), how) else {
        // Already being fetched; the holder will leave a result for next time.
        return Ok(f);
    };
    if is_fresh(&f) {
        return Ok(f);
    }
    eprintln!("downloading the package index of {channel}...");
    let body = sys.http.need(&format!(
        "https://channels.nixos.org/{channel}/packages.json.br"
    ))?;
    let mut s = Vec::new();
    decompress("br", body)?.read_to_end(&mut s)?;
    let v: serde_json::Value = serde_json::from_slice(&s)?;
    let slim: Vec<[&str; 3]> = v["packages"]
        .as_object()
        .context("unexpected index format")?
        .iter()
        .map(|(k, p)| {
            [
                k.as_str(),
                p["version"].as_str().unwrap_or(""),
                p["meta"]["description"].as_str().unwrap_or(""),
            ]
        })
        .collect();
    let mut names: Vec<&str> = slim.iter().map(|e| e[0]).collect();
    names.sort_unstable();
    write_atomic(&names_file(&f), (names.join("\n") + "\n").as_bytes())?;
    write_atomic(&f, &serde_json::to_vec(&slim)?)?;
    Ok(f)
}

/// Sorted names only, for completion.
pub fn names_file(index: &Path) -> PathBuf {
    index.with_extension("names")
}

/// Where the index would be, without downloading it.
pub fn index_path(sys: &Sys) -> PathBuf {
    let channel = search_channel(sys);
    sys.layout
        .cache
        .join("index")
        .join(format!("{channel}.json"))
}

fn search(sys: &Sys, words: &[String]) -> Result<()> {
    if words == ["--index-only"] {
        return index(sys, false).map(drop);
    }
    if words.is_empty() {
        bail!("search for what?");
    }
    let f = index(sys, true)?;
    let index: Vec<[String; 3]> = serde_json::from_slice(&fs::read(&f)?)?;
    let words: Vec<String> = words.iter().map(|w| w.to_lowercase()).collect();
    let mut hits: Vec<(usize, &[String; 3])> = index
        .iter()
        .filter_map(|e| {
            let name = e[0].to_lowercase();
            let hay = format!("{name} {}", e[2].to_lowercase());
            words.iter().all(|w| hay.contains(w)).then(|| {
                let rank = if name == words[0] {
                    0
                } else if name.starts_with(&words[0]) {
                    1
                } else if name.contains(&words[0]) {
                    2
                } else {
                    3
                };
                (rank, e)
            })
        })
        .collect();
    hits.sort_by(|a, b| (a.0, a.1[0].len(), &a.1[0]).cmp(&(b.0, b.1[0].len(), &b.1[0])));
    for (_, [name, version, desc]) in hits.iter().take(40) {
        println!("{name} {version}\n    {desc}");
    }
    if hits.len() > 40 {
        println!("... and {} more", hits.len() - 40);
    }
    Ok(())
}

/// Channel matching the nixpkgs branch of the user's flake.
fn search_channel(sys: &Sys) -> String {
    fs::read_to_string(sys.layout.config.join("flake.lock"))
        .ok()
        .and_then(|s| Lock::parse(&s).ok())
        .and_then(|l| {
            let o = l
                .nodes
                .get(l.walk(&["nixpkgs".to_owned()])?)?
                .original
                .clone()?;
            Some(o.get("ref")?.as_str()?.to_owned())
        })
        .filter(|b| b.starts_with("nixos-"))
        .unwrap_or_else(|| "nixos-unstable".into())
}

fn doctor(sys: &Sys) -> Result<()> {
    let l = &sys.layout;
    let mut bad = 0;
    let mut check = |what: &str, r: std::result::Result<String, String>| match r {
        Ok(m) => println!("ok    {what}: {m}"),
        Err(m) => {
            bad += 1;
            println!("FAIL  {what}: {m}");
        }
    };
    check(
        "user namespaces",
        Command::new("bwrap")
            .args([
                "--unshare-user",
                "--unshare-net",
                "--ro-bind",
                "/",
                "/",
                "true",
            ])
            .output()
            .map_err(|e| format!("bwrap: {e}"))
            .and_then(|o| {
                if o.status.success() {
                    Ok("bwrap works".into())
                } else {
                    Err(String::from_utf8_lossy(&o.stderr).trim().to_owned())
                }
            }),
    );
    check(
        "FHS view",
        Command::new("/proc/self/exe")
            .arg0(own::COMMAND)
            .arg(runner::PROBE)
            .output()
            .map_err(|e| e.to_string())
            .and_then(|o| {
                if o.status.success() {
                    Ok("overlay mounts work".into())
                } else {
                    Err(String::from_utf8_lossy(&o.stderr).trim().to_owned())
                }
            }),
    );
    check(
        "git",
        Command::new("git")
            .arg("--version")
            .output()
            .map_err(|e| e.to_string())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned()),
    );
    for (what, dir) in [
        ("store", &l.root),
        ("cache", &l.cache),
        ("config", &l.config),
        ("state", &l.state),
    ] {
        check(
            what,
            probe(dir)
                .map(|s| format!("{} ({s} free)", dir.display()))
                .map_err(|e| format!("{}: {e:#}", dir.display())),
        );
    }
    check(
        "binary cache",
        sys.http
            .text(&format!("{}/nix-cache-info", crate::substitute::CACHE))
            .map_err(|e| format!("{e:#}"))
            .and_then(|t| {
                t.map(|_| crate::substitute::CACHE.to_owned())
                    .ok_or_else(|| "unavailable".into())
            }),
    );
    check(
        "pkg42 itself",
        Ok(own::installed(l).unwrap_or_else(|| "not installed by its own profile".into())),
    );
    let home = gens::dir_size(&l.config) + gens::dir_size(&l.state);
    check(
        "home usage",
        if home < 50 << 20 {
            Ok(human(home))
        } else {
            Err(format!("{} (over 50 MiB)", human(home)))
        },
    );
    if let Some(n) = gens::current(l) {
        let missing = gens::manifest(l, n)?
            .roots()
            .map(|p| Ok(!sys.store.has(&parse_abs(p)?, Half::Kept)?))
            .collect::<Result<Vec<bool>>>()?
            .into_iter()
            .filter(|m| *m)
            .count();
        check(
            "profile",
            if missing == 0 {
                Ok(format!("generation {n} complete"))
            } else {
                Err(format!("{missing} packages missing: run `pkg sync`"))
            },
        );
    }
    if bad > 0 {
        bail!("{bad} problem(s)");
    }
    Ok(())
}

/// Writes a file to `dir` and returns the free space.
fn probe(dir: &Path) -> Result<String> {
    use std::os::unix::ffi::OsStrExt;
    mkdirs(dir)?;
    let f = dir.join(format!(".probe-{}", std::process::id()));
    fs::write(&f, b"x")?;
    fs::remove_file(&f)?;
    let c = std::ffi::CString::new(dir.as_os_str().as_bytes())?;
    // SAFETY: `c` is a valid C string and `s` is writable.
    let s = unsafe {
        let mut s: libc::statvfs = std::mem::zeroed();
        if libc::statvfs(c.as_ptr(), &mut s) != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        s
    };
    Ok(human(s.f_bavail * s.f_frsize))
}

#[cfg(test)]
mod tests {
    use super::{shell_packages, template};

    #[test]
    fn shell_names_are_nixpkgs() {
        let w = |v: &[&str]| shell_packages(&v.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        assert_eq!(
            w(&["-p", "jq", "nixpkgs#gdb", ".#x", "github:a/b#c"]).unwrap(),
            ["nixpkgs#jq", "nixpkgs#gdb", ".#x", "github:a/b#c"]
        );
        // Without -p, words are references as before.
        assert_eq!(w(&["nixpkgs#jq"]).unwrap(), ["nixpkgs#jq"]);
        assert!(w(&["-x"]).is_err());
    }

    #[test]
    fn template_with_and_without_itself() {
        let t = template(Some("git+file:///x"));
        assert!(t.contains("inputs.pkg42.url = \"git+file:///x\";\n"));
        assert!(t.contains("inherit (inputs.pkg42.packages.${system}) pkg42;\n"));
        assert!(!t.contains("@self") && !t.contains("@url@"));
        assert!(!template(None).contains("pkg42 ="));
        assert!(!template(None).contains("inputs.pkg42"));
    }
}
