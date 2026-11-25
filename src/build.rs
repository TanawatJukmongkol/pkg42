//! Rootless builds in a bubblewrap sandbox.
use crate::core::sandbox::{self, BuildBox};
use crate::fetch::Scratch;
use crate::http::decompress;
use crate::nar;
use crate::progress::Progress;
use crate::realise;
use crate::store::{Half, Info, mkdirs, sri};
use crate::sys::Sys;
use anyhow::{Context, Result, anyhow, bail};
use bstr::ByteSlice;
use nix_compat::derivation::{Derivation, OutputHash, OutputHashMode};
use nix_compat::nixbase32;
use nix_compat::nixhash::{NixHash, NixHashDigester, Sha256};
use nix_compat::store_path::{StorePath, hash_placeholder};
use nix_compat::structured_attrs::write_attrs_sh_file;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ffi::OsString;
use std::fs;
use std::io::{BufRead, BufReader, Seek, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub const JSON_KEY: &str = "__json";
/// Set to "1" in a derivation to run its builder as uid 0 inside the sandbox.
pub const FAKEROOT_KEY: &str = "__fakeroot";

/// The environment and extra files (relative to /build) of a builder.
pub struct Setup {
    pub env: BTreeMap<String, Vec<u8>>,
    pub files: BTreeMap<String, Vec<u8>>,
    pub argv: Vec<String>,
}

/// Translates a derivation into what its builder sees. Pure.
pub fn setup(
    drv: &Derivation,
    cores: usize,
    impure: impl Fn(&str) -> Option<String>,
) -> Result<Setup> {
    let subst = |s: &[u8]| {
        drv.outputs().iter().fold(s.to_vec(), |s, (n, p)| {
            s.replace(hash_placeholder(n.as_str()), p.to_absolute_path())
        })
    };
    let text = |s: &str| String::from_utf8_lossy(&subst(s.as_bytes())).into_owned();
    let mut env: BTreeMap<String, Vec<u8>> = [
        ("HOME", "/homeless-shelter"),
        ("NIX_BUILD_TOP", "/build"),
        ("NIX_LOG_FD", "2"),
        ("NIX_STORE", "/nix/store"),
        ("PATH", "/path-not-set"),
        ("PWD", "/build"),
        ("TEMP", "/build"),
        ("TEMPDIR", "/build"),
        ("TERM", "xterm-256color"),
        ("TMP", "/build"),
        ("TMPDIR", "/build"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_owned(), v.as_bytes().to_vec()))
    .collect();
    env.insert("NIX_BUILD_CORES".into(), cores.to_string().into_bytes());
    let mut files = BTreeMap::new();

    if let Some(json) = drv.environment().get(JSON_KEY) {
        let mut map: serde_json::Map<String, serde_json::Value> =
            serde_json::from_slice(&subst(json)).context("bad structured attributes")?;
        let outs = drv
            .outputs()
            .iter()
            .map(|(n, p)| (n.to_string(), p.to_absolute_path().into()));
        map.insert("outputs".into(), serde_json::Value::Object(outs.collect()));
        files.insert(".attrs.json".into(), serde_json::to_vec(&map)?);
        let mut sh = String::new();
        write_attrs_sh_file(&mut sh, map).map_err(|e| anyhow!("structured attributes: {e}"))?;
        files.insert(".attrs.sh".into(), sh.into_bytes());
        env.insert("NIX_ATTRS_JSON_FILE".into(), b"/build/.attrs.json".to_vec());
        env.insert("NIX_ATTRS_SH_FILE".into(), b"/build/.attrs.sh".to_vec());
    } else {
        env.extend(drv.environment().iter().map(|(k, v)| (k.clone(), subst(v))));
        let as_file = env
            .get("passAsFile")
            .map(|v| v.to_str_lossy().into_owned())
            .unwrap_or_default();
        for k in as_file.split_whitespace() {
            let v = env
                .remove(k)
                .with_context(|| format!("passAsFile names unknown attribute '{k}'"))?;
            let f = format!(
                ".attr-{}",
                nixbase32::encode(Sha256::digest_bytes(k).as_bytes())
            );
            env.insert(format!("{k}Path"), format!("/build/{f}").into_bytes());
            files.insert(f, v);
        }
    }
    if drv.outputs().is_fixed() {
        let names = match drv.environment().get(JSON_KEY) {
            Some(j) => {
                let v: serde_json::Value = serde_json::from_slice(j)?;
                v["impureEnvVars"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .filter_map(|s| s.as_str().map(str::to_owned))
                            .collect()
                    })
                    .unwrap_or_default()
            }
            None => drv
                .environment()
                .get("impureEnvVars")
                .map(|v| {
                    v.to_str_lossy()
                        .split_whitespace()
                        .map(str::to_owned)
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default(),
        };
        for k in names {
            env.insert(k.clone(), impure(&k).unwrap_or_default().into_bytes());
        }
    }
    let argv = std::iter::once(text(drv.command()))
        .chain(drv.arguments().iter().map(|a| text(a)))
        .collect();
    Ok(Setup { env, files, argv })
}

/// Builds `drv`; its input paths must be valid. Registers every output, in the
/// temporary half of the store.
pub fn run(
    sys: &Sys,
    drv: &Derivation,
    inputs: &BTreeSet<StorePath>,
    shell: &StorePath,
) -> Result<()> {
    if drv.command() == "builtin:fetchurl" {
        return builtin_fetchurl(sys, drv);
    }
    if drv.command().starts_with("builtin:") {
        bail!("unsupported builder {}", drv.command());
    }
    if drv.system() != "x86_64-linux" {
        bail!(
            "needs system '{}', this machine is x86_64-linux",
            drv.system()
        );
    }
    eprintln!("building {}", drv.name());
    let closure = sys.store.closure(inputs.iter().cloned())?;
    let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
    let mut st = setup(drv, cores, |k| std::env::var(k).ok())?;
    reference_graphs(sys, drv, &mut st)?;

    let work = Scratch::new(&sys.layout.builds())?;
    let dir = |n: &str| -> Result<PathBuf> {
        let p = work.0.join(n);
        mkdirs(&p)?;
        Ok(p)
    };
    let (store, build, etc) = (dir("store")?, dir("build")?, dir("etc")?);
    for (f, data) in &st.files {
        fs::write(build.join(f), data)?;
    }
    let fakeroot = st.env.get(FAKEROOT_KEY).is_some_and(|v| v == b"1");
    write_etc(&etc, fakeroot)?;

    let mut binds = Vec::new();
    for p in closure.iter() {
        let host = sys.store.phys(p)?;
        let md = fs::symlink_metadata(&host)?;
        if md.is_symlink() {
            std::os::unix::fs::symlink(fs::read_link(&host)?, store.join(p.to_string()))?;
        } else {
            binds.push((host, PathBuf::from(p.to_absolute_path())));
        }
    }
    // Follows the busybox `sh` link, since bwrap binds files.
    let shell = fs::canonicalize(sys.store.phys(shell)?.join("bin/busybox"))?;
    let net_files: Vec<PathBuf> = ["/etc/resolv.conf", "/etc/hosts", "/etc/services"]
        .iter()
        .map(PathBuf::from)
        .filter(|p| p.exists())
        .collect();
    let env: Vec<(String, Vec<u8>)> = st.env.into_iter().collect();
    let mut args = sandbox::builder(&BuildBox {
        store: &store,
        build: &build,
        etc: &etc,
        inputs: &binds,
        shell: &shell,
        network: drv.outputs().is_fixed(),
        fakeroot,
        env: &env,
        net_files: &net_files,
    });
    args.push("--".into());
    args.extend(st.argv.iter().map(OsString::from));
    execute(sys, drv, &args)?;

    let candidates: BTreeMap<String, &StorePath> = closure
        .iter()
        .chain(drv.outputs().store_paths())
        .map(|p| (nixbase32::encode(p.digest()), p))
        .collect();
    let needles: BTreeSet<String> = candidates.keys().cloned().collect();
    let mut infos = Vec::new();
    for (name, p) in drv.outputs().iter() {
        let built = store.join(p.to_string());
        if fs::symlink_metadata(&built).is_err() {
            bail!("builder did not create output '{name}'");
        }
        if let Some(h) = drv.outputs().as_fixed_output_hash() {
            check_fixed(&built, h)?;
        }
        let sum = nar::summarise(&built, &None, &needles)?;
        if drv.outputs().is_fixed() && !sum.refs.is_empty() {
            bail!(
                "fixed output refers to {}",
                candidates[sum.refs.first().expect("non-empty")]
            );
        }
        sys.store
            .place(p, Half::Temp, |tmp| nar::copy_canonical(&built, &None, tmp))?;
        infos.push(Info {
            path: p.to_string(),
            nar_hash: sri(&sum.hash),
            nar_size: sum.size,
            references: sum.refs.iter().map(|h| candidates[h].to_string()).collect(),
            deriver: Some(drv.drv_path().to_string()),
            signatures: vec![],
        });
    }
    register_group(sys, infos)
}

/// Outputs of one derivation may refer to each other, but not in a cycle.
fn register_group(sys: &Sys, infos: Vec<Info>) -> Result<()> {
    let names: BTreeSet<String> = infos.iter().map(|i| i.path.clone()).collect();
    let deps = infos
        .iter()
        .map(|i| {
            let d = i
                .references
                .iter()
                .filter(|r| names.contains(*r))
                .cloned()
                .collect();
            (i.path.clone(), d)
        })
        .collect();
    let order = crate::core::plan::topo(&deps).context("outputs refer to each other in a cycle")?;
    for p in order {
        sys.store.register(
            infos.iter().find(|i| i.path == p).expect("same set"),
            Half::Temp,
        )?;
    }
    Ok(())
}

fn write_etc(etc: &Path, fakeroot: bool) -> Result<()> {
    let (passwd, group) = if fakeroot {
        ("root:x:0:0:Nix build user:/build:/noshell\n", "root:x:0:\n")
    } else {
        (
            "root:x:0:0:Nix build user:/build:/noshell\nnixbld:x:1000:100:Nix build user:/build:/noshell\n",
            "root:x:0:\nnixbld:!:100:\n",
        )
    };
    let nobody = "nobody:x:65534:65534:Nobody:/:/noshell\n";
    fs::write(etc.join("passwd"), format!("{passwd}{nobody}"))?;
    fs::write(etc.join("group"), format!("{group}nogroup:x:65534:\n"))?;
    fs::write(etc.join("hosts"), "127.0.0.1 localhost\n::1 localhost\n")?;
    fs::write(
        etc.join("nsswitch.conf"),
        "hosts: files dns\nservices: files\n",
    )?;
    Ok(())
}

/// Store path a string such as "/nix/store/x-y/bin" lies in.
fn owner(path: &str) -> Result<StorePath> {
    let (sp, _) = nix_compat::store_path::StorePathRef::from_absolute_path_full(Path::new(path))
        .with_context(|| format!("'{path}' is not a store path"))?;
    Ok(sp.to_owned())
}

/// `exportReferencesGraph`: closures of inputs, written for the builder to read.
fn reference_graphs(sys: &Sys, drv: &Derivation, st: &mut Setup) -> Result<()> {
    if drv.environment().contains_key(JSON_KEY) {
        return structured_graphs(sys, st);
    }
    let Some(v) = drv.environment().get("exportReferencesGraph") else {
        return Ok(());
    };
    let v = v.to_str_lossy().into_owned();
    let words: Vec<&str> = v.split_whitespace().collect();
    for pair in words.chunks(2) {
        let [file, path] = pair else {
            bail!("malformed exportReferencesGraph")
        };
        if file.contains('/') || *file == ".." || *file == "." {
            bail!("bad exportReferencesGraph file name '{file}'");
        }
        let mut out = String::new();
        for p in sys.store.closure([owner(path)?])? {
            let info = sys.store.info(&p)?.context("closure is valid")?;
            out += &format!("{}\n\n{}\n", p.to_absolute_path(), info.references.len());
            for r in &info.references {
                out += &format!("/nix/store/{r}\n");
            }
        }
        st.files.insert((*file).to_owned(), out.into_bytes());
    }
    Ok(())
}

fn structured_graphs(sys: &Sys, st: &mut Setup) -> Result<()> {
    use serde_json::{Value, json};
    let Some(data) = st.files.get(".attrs.json") else {
        return Ok(());
    };
    let mut map: serde_json::Map<String, Value> = serde_json::from_slice(data)?;
    let Some(graphs) = map
        .get("exportReferencesGraph")
        .and_then(Value::as_object)
        .cloned()
    else {
        return Ok(());
    };
    for (name, v) in graphs {
        let roots: Vec<&str> = match &v {
            Value::String(s) => vec![s],
            Value::Array(a) => a.iter().filter_map(Value::as_str).collect(),
            _ => bail!("malformed exportReferencesGraph '{name}'"),
        };
        let roots = roots.into_iter().map(owner).collect::<Result<Vec<_>>>()?;
        let mut entries = Vec::new();
        for p in sys.store.closure(roots)? {
            let i = sys.store.info(&p)?.context("closure is valid")?;
            let mut size = 0;
            for q in sys.store.closure([p.clone()])? {
                size += sys.store.info(&q)?.context("closure is valid")?.nar_size;
            }
            let hash = NixHash::from_sri(&i.nar_hash).context("recorded hash")?;
            entries.push(json!({
                "path": p.to_absolute_path(),
                "narHash": hash.to_nix_nixbase32(),
                "narSize": i.nar_size,
                "closureSize": size,
                "references": i.references.iter().map(|r| format!("/nix/store/{r}")).collect::<Vec<_>>(),
            }));
        }
        map.insert(name, entries.into());
    }
    st.files
        .insert(".attrs.json".into(), serde_json::to_vec(&map)?);
    Ok(())
}

fn execute(sys: &Sys, drv: &Derivation, args: &[OsString]) -> Result<()> {
    let split = args
        .iter()
        .position(|a| a == "--")
        .expect("separator present");
    // Options go through a file: they can exceed the argument size limit.
    let mut options = Vec::new();
    for a in &args[..split] {
        options.extend_from_slice(a.as_bytes());
        options.push(0);
    }
    let options = inherited(&sys.layout.builds(), &options)?;
    let filter = inherited(&sys.layout.builds(), &sandbox::no_xattr_filter())?;
    let logs = sys.layout.cache.join("logs");
    mkdirs(&logs)?;
    let log_path = logs.join(format!("{}.log", drv.drv_path()));
    let mut log = fs::File::create(&log_path)?;
    let (rd, wr) = std::io::pipe()?;
    let child = Command::new("bwrap")
        .arg("--seccomp")
        .arg(filter.to_string())
        .arg("--args")
        .arg(options.to_string())
        .args(&args[split..])
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .stdin(Stdio::null())
        .stdout(wr.try_clone()?)
        .stderr(wr)
        .spawn();
    for fd in [options, filter] {
        // SAFETY: we own `fd`; the child has its own copy.
        unsafe { libc::close(fd) };
    }
    let mut child = child.context("running bwrap")?;
    let progress = (!sys.verbose).then(|| Progress::start(drv.name().as_ref()));
    let mut tail: VecDeque<String> = VecDeque::new();
    let mut lines = BufReader::new(rd);
    let mut line = Vec::new();
    while lines.read_until(b'\n', &mut line)? > 0 {
        log.write_all(&line)?;
        let text = line.to_str_lossy().trim_end().to_owned();
        if sys.verbose {
            eprintln!("{}> {text}", drv.name());
        }
        if let Some(p) = &progress {
            p.line(&text);
        }
        if tail.len() == 25 {
            tail.pop_front();
        }
        tail.push_back(text);
        line.clear();
    }
    let status = child.wait()?;
    drop(progress);
    if !status.success() {
        let tail: Vec<String> = tail.into_iter().map(|l| format!("  {l}")).collect();
        bail!(
            "builder failed ({status}); last lines:\n{}\nfull log: {}",
            tail.join("\n"),
            log_path.display()
        );
    }
    Ok(())
}

/// Descriptor of an unnamed file holding `data`, inherited by child processes.
fn inherited(dir: &Path, data: &[u8]) -> Result<libc::c_int> {
    let p = dir.join(format!(".fd-{}", std::process::id()));
    let mut f = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(&p)?;
    fs::remove_file(&p)?;
    f.write_all(data)?;
    f.rewind()?;
    // SAFETY: `f` is open; dup yields a descriptor without CLOEXEC, closed by the caller.
    let fd = unsafe { libc::dup(f.as_raw_fd()) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(fd)
}

/// Hash of a path under a fixed-output mode.
fn fixed_hash(p: &Path, h: &OutputHash) -> Result<NixHash> {
    struct W(NixHashDigester);
    impl Write for W {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.update(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut w = W(NixHashDigester::new(h.hash.algo()));
    match h.mode {
        OutputHashMode::Recursive => nar::dump(p, &None, &mut w)?,
        OutputHashMode::Flat => {
            if !fs::symlink_metadata(p)?.is_file() {
                bail!("flat fixed output must be a regular file");
            }
            std::io::copy(&mut fs::File::open(p)?, &mut w)?;
        }
    }
    Ok(w.0.finalize())
}

fn check_fixed(p: &Path, h: &OutputHash) -> Result<()> {
    let got = fixed_hash(p, h)?;
    if got != h.hash {
        bail!(
            "hash mismatch in fixed output\n  expected {}\n  got      {got}",
            h.hash
        );
    }
    Ok(())
}

fn builtin_fetchurl(sys: &Sys, drv: &Derivation) -> Result<()> {
    let (h, out) = drv
        .outputs()
        .as_fixed_output()
        .context("builtin:fetchurl needs an output hash")?;
    let var = |k: &str| {
        drv.environment()
            .get(k)
            .map(|v| v.to_str_lossy().into_owned())
            .unwrap_or_default()
    };
    let url = var("url");
    let (exec, unpack) = (var("executable") == "1", var("unpack") == "1");
    let at = sys.store.place(out, Half::Temp, |tmp| {
        if unpack {
            eprintln!("fetching {url}");
            let kind = url.rsplit('.').next().unwrap_or_default();
            let kind = if kind == "nar" { "none" } else { kind };
            let plain = decompress(kind, BufReader::new(sys.http.need(&url)?))?;
            nar::restore(&mut BufReader::with_capacity(256 << 10, plain), tmp)?;
        } else {
            realise::download(sys, &url, &h.hash, tmp, exec)?;
        }
        check_fixed(tmp, h)
    })?;
    let sum = nar::summarise(&at, &None, &BTreeSet::new())?;
    sys.store.register(
        &Info {
            path: out.to_string(),
            nar_hash: sri(&sum.hash),
            nar_size: sum.size,
            references: vec![],
            deriver: Some(drv.drv_path().to_string()),
            signatures: vec![],
        },
        Half::Temp,
    )
}
