//! Tab completion: `pkg complete -- WORDS...` prints candidates for the last
//! word, one per line, with a tab before a description. Candidates that end in
//! `#` or `/` are not finished: the shell adds no space after them.
use crate::commands::{index_path, names_file};
use crate::generation as gens;
use crate::sys::Sys;
use anyhow::Result;
use std::fs;
use std::io::Write;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};

const COMMANDS: [(&str, &str); 22] = [
    ("add", "install nixpkgs packages"),
    ("remove", "uninstall packages"),
    ("sync", "make the store match the flake"),
    ("update", "update flake inputs, then sync"),
    ("list", "installed packages and their sizes"),
    ("search", "search nixpkgs"),
    ("run", "run a package without installing it"),
    ("shell", "shell with packages"),
    ("develop", "devShell of this project"),
    ("build", "build or download"),
    ("generations", "list generations"),
    ("rollback", "go back a generation"),
    ("gc", "delete unused packages"),
    ("env", "shell hook for your shell's startup file"),
    ("allow", "trust this project's flake.nix"),
    ("deny", "stop trusting this project's flake.nix"),
    ("reload", "make this project's devShell again"),
    ("doctor", "check this workstation"),
    ("init", "create the profile flake"),
    ("help", "usage"),
    ("--version", "version"),
    ("-L", "show build logs"),
];
/// Enough for any prefix worth completing.
const LIMIT: usize = 2000;
/// A missing index used to make every Tab spawn a background download, with
/// no limit on how many ran at once, and was suspected of freezing a
/// workstation that way. `fetch_index_later` now checks a lock first so at
/// most one download is ever in flight; this flag can stay on.
pub const ENABLED: bool = true;

pub fn run(sys: &Sys, words: &[String]) -> Result<()> {
    if !ENABLED {
        return Ok(());
    }
    let out = candidates(sys, words);
    let mut o = std::io::stdout().lock();
    for c in out {
        writeln!(o, "{c}")?;
    }
    Ok(())
}

fn candidates(sys: &Sys, words: &[String]) -> Vec<String> {
    let empty = String::new();
    let cur = words.last().unwrap_or(&empty);
    let words: Vec<&String> = words
        .iter()
        .filter(|w| !w.starts_with('-') || *w == cur)
        .collect();
    let starts = |s: &&str| s.starts_with(cur.as_str());
    if words.len() <= 1 {
        return COMMANDS
            .iter()
            .filter(|(c, _)| starts(c))
            .map(|(c, d)| format!("{c}\t{d}"))
            .collect();
    }
    let options = |o: &[&'static str]| -> Vec<String> {
        o.iter()
            .filter(|s| starts(s))
            .map(|s| (*s).to_owned())
            .collect()
    };
    match words[0].as_str() {
        "add" => packages(sys, cur, ""),
        "remove" | "rm" => installed(sys)
            .into_iter()
            .filter(|p| p.starts_with(cur.as_str()))
            .collect(),
        "run" | "shell" | "build" => {
            if cur.starts_with('-') {
                return options(if words[0].as_str() == "shell" {
                    &["--fakeroot", "-p", "--", "-L"]
                } else {
                    &["--fakeroot", "-L"]
                });
            }
            match cur.split_once('#') {
                Some(("nixpkgs", p)) => packages(sys, p, "nixpkgs#"),
                Some(_) => vec![],
                None => options(&["nixpkgs#", ".#"]),
            }
        }
        "rollback" => gens::list(&sys.layout)
            .unwrap_or_default()
            .iter()
            .rev()
            .filter_map(|n| {
                let m = gens::manifest(&sys.layout, *n).ok()?;
                let s = n.to_string();
                s.starts_with(cur.as_str())
                    .then(|| format!("{s}\t{}", m.names.join(" ")))
            })
            .collect(),
        "env" => options(&["zsh", "bash", "fish"]),
        "gc" => options(&["--keep", "--cache"]),
        "list" | "ls" => options(&["-q"]),
        "allow" | "deny" => dirs(cur),
        "update" => inputs(sys)
            .into_iter()
            .filter(|i| i.starts_with(cur.as_str()))
            .collect(),
        _ => vec![],
    }
}

fn installed(sys: &Sys) -> Vec<String> {
    fs::read(sys.layout.config.join("packages.json"))
        .ok()
        .and_then(|s| serde_json::from_slice(&s).ok())
        .unwrap_or_default()
}

fn inputs(sys: &Sys) -> Vec<String> {
    fs::read_to_string(sys.layout.config.join("flake.lock"))
        .ok()
        .and_then(|s| crate::core::lock::Lock::parse(&s).ok())
        .map(|l| l.nodes[&l.root].inputs.keys().cloned().collect())
        .unwrap_or_default()
}

/// Names in the package index that start with `prefix`.
fn packages(sys: &Sys, prefix: &str, put: &str) -> Vec<String> {
    let index = index_path(sys);
    let names = names_file(&index);
    if !names.exists() && index.exists() {
        // An index from before names were kept.
        let _ = write_names(&index, &names);
    }
    let Ok(text) = fs::read_to_string(&names) else {
        fetch_index_later(&index);
        return vec![];
    };
    // Sorted: the matches are together.
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.partition_point(|l| *l < prefix);
    lines[start..]
        .iter()
        .take_while(|l| l.starts_with(prefix))
        .take(LIMIT)
        .map(|l| format!("{put}{l}"))
        .collect()
}

fn write_names(index: &Path, names: &Path) -> Result<()> {
    let v: Vec<[String; 3]> = serde_json::from_slice(&fs::read(index)?)?;
    let mut n: Vec<&str> = v.iter().map(|e| e[0].as_str()).collect();
    n.sort_unstable();
    crate::store::write_atomic(names, (n.join("\n") + "\n").as_bytes())
}

/// Completion must not wait for a download; the next one will have it.
/// At most one fetch runs at a time: every Tab press otherwise ends up here,
/// and spawning one unguarded helper per keystroke is what used to pile up
/// background downloads until the workstation froze. Check-then-spawn has a
/// race (two fetches can still start together), but `commands::index` holds
/// the same lock while downloading, so a second spawn just finds it busy and
/// returns without doing anything.
fn fetch_index_later(index: &Path) {
    let lock = index.with_extension("lock");
    let Some(dir) = lock.parent() else { return };
    let _ = fs::create_dir_all(dir);
    match crate::fetch::lock_file(&lock, libc::LOCK_EX | libc::LOCK_NB) {
        Ok(held) => drop(held), // nobody else is fetching right now
        Err(_) => return,       // a fetch is already in flight; don't pile on
    }
    let _ = Command::new("/proc/self/exe")
        .arg0(crate::own::COMMAND)
        .args(["search", "--index-only"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn();
}

fn dirs(cur: &str) -> Vec<String> {
    let (dir, part) = match cur.rfind('/') {
        Some(i) => (&cur[..=i], &cur[i + 1..]),
        None => ("", cur),
    };
    let read = if dir.is_empty() { "." } else { dir };
    let mut v: Vec<String> = fs::read_dir(read)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| n.starts_with(part) && (!n.starts_with('.') || part.starts_with('.')))
        .map(|n| format!("{dir}{n}/"))
        .collect();
    v.sort();
    v
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::Layout;

    fn sys(home: &Path) -> Sys {
        let h = home.display().to_string();
        Sys::new(
            Layout::from_env(|k| (k == "HOME").then(|| h.clone())).unwrap(),
            false,
        )
    }

    #[test]
    fn commands_packages_and_generations() {
        let t = tempfile::tempdir().unwrap();
        let s = sys(t.path());
        let w = |v: &[&str]| candidates(&s, &v.iter().map(|x| (*x).to_owned()).collect::<Vec<_>>());
        assert_eq!(w(&["rem"]), ["remove\tuninstall packages"]);
        let index = index_path(&s);
        fs::create_dir_all(index.parent().unwrap()).unwrap();
        fs::write(
            names_file(&index),
            "hello\nhello-wayland\nhtop\npython3Packages.requests\n",
        )
        .unwrap();
        assert_eq!(w(&["add", "hel"]), ["hello", "hello-wayland"]);
        assert_eq!(w(&["add", "-L", "ht"]), ["htop"]);
        assert_eq!(
            w(&["shell", "nixpkgs#py"]),
            ["nixpkgs#python3Packages.requests"]
        );
        assert_eq!(w(&["run", ""]), ["nixpkgs#", ".#"]);
        fs::create_dir_all(&s.layout.config).unwrap();
        fs::write(s.layout.config.join("packages.json"), r#"["htop","jq"]"#).unwrap();
        assert_eq!(w(&["remove", "j"]), ["jq"]);
        assert_eq!(w(&["env", ""]), ["zsh", "bash", "fish"]);
    }
}
