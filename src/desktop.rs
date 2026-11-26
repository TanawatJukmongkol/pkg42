//! Launchers and icons of installed packages, where the desktop finds them: in
//! $XDG_DATA_HOME, since the desktop cannot see /nix. Launchers start commands
//! through the shims; icons are links into the store on sgoinfre.
//!
//! Files that pkg42 did not write are never touched.
use crate::generation::Manifest;
use crate::layout::Layout;
use crate::store::{mkdirs, write_atomic};
use anyhow::Result;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

#[derive(Debug, PartialEq, Eq)]
enum Item {
    File(String),
    Link(PathBuf),
}

/// What pkg42 wrote, relative to $XDG_DATA_HOME.
fn owned_list(l: &Layout) -> PathBuf {
    l.state.join("desktop.json")
}

/// Files below `dir`, a path in the store, as (relative path, host file). Links
/// are followed inside the store: the host cannot follow links into /nix.
fn walk(l: &Layout, dir: &str, rel: &Path, out: &mut Vec<(PathBuf, PathBuf)>) {
    let Ok(d) = crate::fhs::host(l, dir) else {
        return;
    };
    for e in fs::read_dir(d).into_iter().flatten().flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let virt = format!("{dir}/{name}");
        let Ok(file) = crate::fhs::host(l, &virt) else {
            continue;
        };
        match fs::metadata(&file) {
            Ok(m) if m.is_dir() => walk(l, &virt, &rel.join(&name), out),
            Ok(_) => out.push((rel.join(&name), file)),
            Err(_) => {}
        }
    }
}

/// Program of an Exec line, and where the rest starts.
fn program(exec: &str) -> Option<(usize, usize)> {
    let mut at = 0;
    loop {
        let rest = &exec[at..];
        let start = at + (rest.len() - rest.trim_start().len());
        let rest = &exec[start..];
        let len = match rest.strip_prefix('"') {
            Some(q) => q.find('"')? + 2,
            None => rest.find(char::is_whitespace).unwrap_or(rest.len()),
        };
        let word = &exec[start..start + len];
        // `env A=1 program`
        if word == "env" || (word.contains('=') && !word.starts_with('"')) {
            at = start + len;
            if at >= exec.len() {
                return None;
            }
            continue;
        }
        return Some((start, start + len));
    }
}

/// A launcher, made to work outside the view.
pub fn rewrite(text: &str, shims: &Path, bins: &BTreeSet<String>, store: &Path) -> String {
    let mut out = String::new();
    for line in text.lines() {
        let fixed = match line.split_once('=') {
            // The desktop would ask D-Bus, and nothing there knows the program.
            Some(("DBusActivatable", _)) => continue,
            Some((k @ ("Exec" | "TryExec"), v)) => match program(v) {
                Some((a, b)) => {
                    let word = v[a..b].trim_matches('"');
                    let name = word.rsplit('/').next().unwrap_or(word);
                    let ours =
                        (word == name || word.starts_with("/nix/store/")) && bins.contains(name);
                    if ours {
                        let shim = shims.join(name).display().to_string();
                        let shim = if shim.contains(char::is_whitespace) {
                            format!("\"{shim}\"")
                        } else {
                            shim
                        };
                        format!("{k}={}{shim}{}", &v[..a], &v[b..])
                    } else {
                        line.to_owned()
                    }
                }
                None => line.to_owned(),
            },
            Some((k @ "Icon", v)) if v.starts_with("/nix/store/") => {
                format!("{k}={}", store.join(&v["/nix/store/".len()..]).display())
            }
            _ => line.to_owned(),
        };
        out += &fixed;
        out.push('\n');
    }
    out
}

/// Makes the launchers and icons match the profile.
pub fn install(l: &Layout, m: &Manifest, bins: &BTreeSet<String>) -> Result<()> {
    let mut want: BTreeMap<PathBuf, Item> = BTreeMap::new();
    for path in &m.paths {
        let mut apps = Vec::new();
        walk(
            l,
            &format!("{path}/share/applications"),
            Path::new(""),
            &mut apps,
        );
        apps.retain(|(p, _)| p.extension().is_some_and(|e| e == "desktop"));
        if apps.is_empty() {
            // Icon themes on their own would be thousands of links.
            continue;
        }
        for (a, file) in apps {
            let Ok(text) = fs::read_to_string(&file) else {
                continue;
            };
            let text = rewrite(&text, &l.shims(), bins, &l.store());
            let to = Path::new("applications").join(&a);
            want.entry(to).or_insert(Item::File(text));
        }
        for dir in ["share/icons", "share/pixmaps"] {
            let mut icons = Vec::new();
            walk(l, &format!("{path}/{dir}"), Path::new(""), &mut icons);
            for (i, file) in icons {
                want.entry(Path::new("icons").join(&i))
                    .or_insert(Item::Link(file));
            }
        }
    }
    let old: BTreeSet<PathBuf> = fs::read(owned_list(l))
        .ok()
        .and_then(|s| serde_json::from_slice(&s).ok())
        .unwrap_or_default();
    // Everything that may become ours is recorded before it exists.
    let all: BTreeSet<PathBuf> = old.iter().chain(want.keys()).cloned().collect();
    mkdirs(&l.state)?;
    write_atomic(&owned_list(l), &serde_json::to_vec(&all)?)?;
    let mut mine = BTreeSet::new();
    let mut changed = false;
    // Icons first: a desktop that sees a launcher before its icon remembers it
    // without one.
    let (icons, apps): (Vec<_>, Vec<_>) = want.iter().partition(|(r, _)| r.starts_with("icons"));
    for (rel, item) in icons.into_iter().chain(apps) {
        let at = l.data.join(rel);
        let current = match fs::symlink_metadata(&at) {
            Err(_) => None,
            Ok(m) if m.file_type().is_symlink() => fs::read_link(&at).ok().map(Item::Link),
            Ok(_) => fs::read_to_string(&at).ok().map(Item::File),
        };
        if current.is_some() && !old.contains(rel) {
            // The user's.
            continue;
        }
        mine.insert(rel.clone());
        if current.as_ref() == Some(item) {
            continue;
        }
        changed = true;
        if let Some(d) = at.parent() {
            mkdirs(d)?;
        }
        match item {
            Item::File(text) => write_atomic(&at, text.as_bytes())?,
            Item::Link(target) => {
                let tmp = at.with_file_name(format!(".pkg42-{}", std::process::id()));
                let _ = fs::remove_file(&tmp);
                symlink(target, &tmp)?;
                fs::rename(&tmp, &at)?;
            }
        }
    }
    for rel in old.difference(&mine) {
        let at = l.data.join(rel);
        if fs::symlink_metadata(&at).is_ok() {
            changed = true;
            fs::remove_file(&at)?;
            // Empty directories we may have made.
            let mut d = at.parent();
            while let Some(p) = d.filter(|p| *p != l.data && p.starts_with(&l.data)) {
                if fs::remove_dir(p).is_err() {
                    break;
                }
                d = p.parent();
            }
        }
    }
    write_atomic(&owned_list(l), &serde_json::to_vec(&mine)?)?;
    if changed {
        refresh(&l.data, &want);
    }
    Ok(())
}

const BEGIN: &str = "# >>> pkg42 >>>";
const END: &str = "# <<< pkg42 <<<";

/// `text` with pkg42's block for the shims in it, replaced or appended. `None`
/// if the block has lost its end: then the file is left as it is.
fn with_block(text: &str, shims: &Path) -> Option<String> {
    let dir = shims.display().to_string().replace('\'', r"'\''");
    let block = format!(
        "{BEGIN}\n\
         # The desktop cannot see pkg42's view: it finds the commands of packages\n\
         # through their shims. `pkg42 sync` writes this block; edit outside it.\n\
         case \":$PATH:\" in *':{dir}:'*) ;; *) PATH='{dir}':$PATH; export PATH ;; esac\n\
         {END}\n"
    );
    let line = |l: &str| {
        text.match_indices(l)
            .find(|&(i, _)| i == 0 || text[..i].ends_with('\n'))
    };
    let Some((a, _)) = line(BEGIN) else {
        let sep = match text {
            "" => "",
            t if t.ends_with("\n\n") => "",
            t if t.ends_with('\n') => "\n",
            _ => "\n\n",
        };
        return Some(format!("{text}{sep}{block}"));
    };
    let (b, _) = line(END).filter(|&(b, _)| b > a)?;
    let rest = text[b + END.len()..]
        .strip_prefix('\n')
        .unwrap_or(&text[b + END.len()..]);
    Some(format!("{}{block}{rest}", &text[..a]))
}

/// Puts the shims in the PATH of the desktop session, which reads `l.login` at
/// login. Follows a link to the file, as dotfile managers make them.
pub fn login(l: &Layout) -> Result<()> {
    use anyhow::{Context, bail};
    use std::io::ErrorKind::NotFound;
    let at = match fs::canonicalize(&l.login) {
        Ok(p) => p,
        Err(e) if e.kind() == NotFound && fs::symlink_metadata(&l.login).is_err() => {
            l.login.clone()
        }
        Err(e) => return Err(e).with_context(|| format!("reading {}", l.login.display())),
    };
    let (old, perm) = match fs::read_to_string(&at) {
        Ok(s) => (s, fs::metadata(&at).ok().map(|m| m.permissions())),
        Err(e) if e.kind() == NotFound => (String::new(), None),
        Err(e) => return Err(e).with_context(|| format!("reading {}", at.display())),
    };
    let Some(new) = with_block(&old, &l.shims()) else {
        bail!(
            "{} has `{BEGIN}` but no `{END}` after it; not touching it",
            at.display()
        );
    };
    if new != old {
        write_atomic(&at, new.as_bytes())?;
        if let Some(p) = perm {
            fs::set_permissions(&at, p)?;
        }
        eprintln!(
            "{}: the desktop finds installed commands after the next login",
            at.display()
        );
    }
    Ok(())
}

/// Tells the desktop, if the host has the tools for it.
fn refresh(data: &Path, want: &BTreeMap<PathBuf, Item>) {
    let apps = data.join("applications");
    let _ = Command::new("update-desktop-database")
        .arg("-q")
        .arg(&apps)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    // GTK notices new icons when the directory of their theme changes.
    let themes: BTreeSet<PathBuf> = want
        .keys()
        .filter_map(|r| {
            let mut c = r.iter();
            (c.next()? == "icons").then(|| Some(data.join("icons").join(c.next()?)))?
        })
        .collect();
    for t in themes.iter().filter(|t| t.is_dir()) {
        touch(t);
    }
    touch(&data.join("icons"));
    touch(&apps);
}

fn touch(p: &Path) {
    use std::os::unix::ffi::OsStrExt;
    let Ok(c) = std::ffi::CString::new(p.as_os_str().as_bytes()) else {
        return;
    };
    // SAFETY: `c` is a valid C string; null times mean now.
    unsafe { libc::utimensat(libc::AT_FDCWD, c.as_ptr(), std::ptr::null(), 0) };
}

#[cfg(test)]
mod tests {
    use super::*;

    const GHOSTTY: &str = "[Desktop Entry]\nName=Ghostty\nTryExec=/nix/store/abc-ghostty/bin/ghostty\nExec=/nix/store/abc-ghostty/bin/ghostty --gtk-single-instance=true\nIcon=com.mitchellh.ghostty\nDBusActivatable=true\n\n[Desktop Action new-window]\nExec=env A=1 ghostty -e x\n";

    #[test]
    fn launchers_use_shims() {
        let bins = BTreeSet::from(["ghostty".to_owned()]);
        let t = rewrite(GHOSTTY, Path::new("/h/bin"), &bins, Path::new("/s"));
        assert!(t.contains("\nTryExec=/h/bin/ghostty\n"));
        assert!(t.contains("\nExec=/h/bin/ghostty --gtk-single-instance=true\n"));
        assert!(t.contains("\nExec=env A=1 /h/bin/ghostty -e x\n"));
        assert!(!t.contains("DBusActivatable"));
        assert!(t.contains("Icon=com.mitchellh.ghostty\n"));
        let other = rewrite(
            "Exec=firefox %u\nIcon=/nix/store/x/i.png\n",
            Path::new("/h"),
            &bins,
            Path::new("/s"),
        );
        assert_eq!(other, "Exec=firefox %u\nIcon=/s/x/i.png\n");
        assert_eq!(program("\"/a b/c\" d"), Some((0, 8)));
        assert_eq!(program("env"), None);
    }

    #[test]
    fn login_block() {
        let s = Path::new("/h/s");
        let b = with_block("", s).unwrap();
        assert!(b.starts_with(BEGIN) && b.ends_with(&format!("{END}\n")));
        assert!(b.contains("*':/h/s:'*) ;; *) PATH='/h/s':$PATH;"));
        // Appended after the user's lines, and kept in place when it changes.
        let t = with_block("export A=1", s).unwrap();
        assert_eq!(t, format!("export A=1\n\n{b}"));
        assert_eq!(with_block(&t, s).unwrap(), t);
        let around = format!("x\n{BEGIN}\nold\n{END}\ny\n");
        assert_eq!(with_block(&around, s).unwrap(), format!("x\n{b}y\n"));
        assert_eq!(with_block(&format!("{BEGIN}\nhalf\n"), s), None);
        assert!(
            with_block("", Path::new("/a'b"))
                .unwrap()
                .contains(r"'/a'\''b'")
        );
    }

    #[test]
    fn login_follows_links() {
        let t = tempfile::tempdir().unwrap();
        let home = t.path().display().to_string();
        let l = Layout::from_env(|k| (k == "HOME").then(|| home.clone())).unwrap();
        login(&l).unwrap();
        let first = fs::read_to_string(&l.login).unwrap();
        assert!(first.contains(&l.shims().display().to_string()));
        let real = t.path().join("dotfiles-profile");
        fs::rename(&l.login, &real).unwrap();
        symlink(&real, &l.login).unwrap();
        login(&l).unwrap();
        assert!(
            fs::symlink_metadata(&l.login)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read_to_string(&real).unwrap(), first);
    }

    #[test]
    fn installs_and_removes_only_its_own() {
        let t = tempfile::tempdir().unwrap();
        let home = t.path().display().to_string();
        let l = Layout::from_env(|k| (k == "HOME").then(|| home.clone())).unwrap();
        let pkg = l.store().join("abc-ghostty");
        fs::create_dir_all(pkg.join("share/applications")).unwrap();
        fs::create_dir_all(pkg.join("share/icons/hicolor/16x16/apps")).unwrap();
        fs::write(pkg.join("share/applications/g.desktop"), GHOSTTY).unwrap();
        fs::create_dir_all(l.store().join("def-unwrapped/lib")).unwrap();
        fs::write(l.store().join("def-unwrapped/lib/g.png"), "png").unwrap();
        // As wrappers do it: links into another store path.
        std::os::unix::fs::symlink(
            "/nix/store/def-unwrapped/lib/g.png",
            pkg.join("share/icons/hicolor/16x16/apps/g.png"),
        )
        .unwrap();
        let user = l.data.join("applications/mine.desktop");
        fs::create_dir_all(user.parent().unwrap()).unwrap();
        fs::write(&user, "keep").unwrap();
        let taken = l.data.join("applications/g.desktop");
        let m = Manifest {
            paths: vec!["/nix/store/abc-ghostty".into()],
            ..Manifest::default()
        };
        let bins = BTreeSet::from(["ghostty".to_owned()]);
        install(&l, &m, &bins).unwrap();
        assert!(
            fs::read_to_string(&taken)
                .unwrap()
                .contains("/.local/share/pkg42/bin/ghostty")
        );
        let icon = l.data.join("icons/hicolor/16x16/apps/g.png");
        assert_eq!(fs::read_to_string(&icon).unwrap(), "png");
        install(&l, &Manifest::default(), &bins).unwrap();
        assert!(!taken.exists() && fs::symlink_metadata(&icon).is_err());
        assert!(!l.data.join("icons/hicolor").exists());
        assert_eq!(fs::read_to_string(&user).unwrap(), "keep");
        // A file of the user's with the same name stays the user's.
        fs::write(&taken, "theirs").unwrap();
        install(&l, &m, &bins).unwrap();
        assert_eq!(fs::read_to_string(&taken).unwrap(), "theirs");
        install(&l, &Manifest::default(), &bins).unwrap();
        assert_eq!(fs::read_to_string(&taken).unwrap(), "theirs");
    }
}
