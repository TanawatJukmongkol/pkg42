//! Bubblewrap command lines, as pure functions of their inputs.
use std::ffi::OsString;
use std::path::{Path, PathBuf};

fn push<const N: usize>(v: &mut Vec<OsString>, items: [&dyn AsRef<std::ffi::OsStr>; N]) {
    v.extend(items.iter().map(|i| i.as_ref().to_owned()));
}

pub struct BuildBox<'a> {
    /// Host directory that becomes /nix/store; outputs appear here.
    pub store: &'a Path,
    /// Host directory that becomes /build.
    pub build: &'a Path,
    /// Host directory with passwd, group, hosts, nsswitch.conf.
    pub etc: &'a Path,
    /// (host path, path inside) of every input that can be bind-mounted.
    pub inputs: &'a [(PathBuf, PathBuf)],
    pub shell: &'a Path,
    pub network: bool,
    pub fakeroot: bool,
    pub env: &'a [(String, Vec<u8>)],
    /// Host files to expose when the network is allowed.
    pub net_files: &'a [PathBuf],
}

/// Isolated build: private /build, only declared inputs, no network unless fixed-output.
pub fn builder(b: &BuildBox) -> Vec<OsString> {
    use std::os::unix::ffi::OsStringExt;
    let (uid, gid) = if b.fakeroot {
        ("0", "0")
    } else {
        ("1000", "100")
    };
    let mut a = Vec::new();
    push(
        &mut a,
        [
            &"--unshare-user",
            &"--unshare-ipc",
            &"--unshare-pid",
            &"--unshare-uts",
        ],
    );
    push(
        &mut a,
        [&"--hostname", &"localhost", &"--uid", &uid, &"--gid", &gid],
    );
    push(
        &mut a,
        [
            &"--die-with-parent",
            &"--new-session",
            &"--as-pid-1",
            &"--clearenv",
        ],
    );
    if !b.network {
        push(&mut a, [&"--unshare-net"]);
    }
    push(
        &mut a,
        [
            &"--tmpfs", &"/", &"--dev", &"/dev", &"--proc", &"/proc", &"--tmpfs", &"/tmp",
        ],
    );
    push(
        &mut a,
        [
            &"--bind",
            &b.store,
            &"/nix/store",
            &"--bind",
            &b.build,
            &"/build",
        ],
    );
    for (host, inside) in b.inputs {
        push(&mut a, [&"--ro-bind", host, inside]);
    }
    push(&mut a, [&"--ro-bind", &b.shell, &"/bin/sh"]);
    for f in ["passwd", "group"] {
        push(
            &mut a,
            [&"--ro-bind", &b.etc.join(f), &Path::new("/etc").join(f)],
        );
    }
    if b.network {
        push(
            &mut a,
            [
                &"--ro-bind",
                &b.etc.join("nsswitch.conf"),
                &"/etc/nsswitch.conf",
            ],
        );
        for f in b.net_files {
            push(&mut a, [&"--ro-bind", f, f]);
        }
    } else {
        push(&mut a, [&"--ro-bind", &b.etc.join("hosts"), &"/etc/hosts"]);
    }
    for (k, v) in b.env {
        push(&mut a, [&"--setenv", k, &OsString::from_vec(v.clone())]);
    }
    push(&mut a, [&"--chdir", &"/build"]);
    a
}

/// Seccomp program (classic BPF) that makes extended attributes look
/// unsupported. Files on sgoinfre carry NFSv4 ACLs, which `cp -p` would try and
/// fail to copy to the local disk.
pub fn no_xattr_filter() -> Vec<u8> {
    const LOAD: u16 = 0x20; // BPF_LD | BPF_W | BPF_ABS
    const JEQ: u16 = 0x15; // BPF_JMP | BPF_JEQ | BPF_K
    const JGE: u16 = 0x35; // BPF_JMP | BPF_JGE | BPF_K
    const JGT: u16 = 0x25; // BPF_JMP | BPF_JGT | BPF_K
    const RET: u16 = 0x06; // BPF_RET | BPF_K
    const X86_64: u32 = 0xc000_003e;
    const ALLOW: u32 = 0x7fff_0000;
    const ENOTSUP: u32 = 0x0005_0000 | 95;
    // (code, jump if true, jump if false, operand)
    let program: [(u16, u8, u8, u32); 10] = [
        (LOAD, 0, 0, 4), // architecture
        (JEQ, 0, 6, X86_64),
        (LOAD, 0, 0, 0),  // system call number
        (JGE, 0, 4, 188), // setxattr
        (JGT, 0, 4, 199), // fremovexattr
        (JGE, 0, 2, 463), // setxattrat
        (JGT, 1, 0, 466), // removexattrat
        (RET, 0, 0, ENOTSUP),
        (RET, 0, 0, ALLOW),
        (RET, 0, 0, ENOTSUP),
    ];
    program
        .iter()
        .flat_map(|(code, t, f, k)| {
            let mut b = code.to_ne_bytes().to_vec();
            b.extend([*t, *f]);
            b.extend(k.to_ne_bytes());
            b
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn has(a: &[OsString], seq: &[&str]) -> bool {
        a.windows(seq.len())
            .any(|w| w.iter().zip(seq).all(|(x, y)| x == y))
    }

    fn boxed(network: bool, fakeroot: bool) -> Vec<OsString> {
        let p = Path::new("/h");
        builder(&BuildBox {
            store: p,
            build: p,
            etc: p,
            inputs: &[],
            shell: p,
            network,
            fakeroot,
            env: &[],
            net_files: &[],
        })
    }

    /// Interprets the filter for one system call.
    fn verdict(arch: u32, nr: u32) -> u32 {
        let prog = no_xattr_filter();
        let (mut pc, mut acc) = (0, 0);
        loop {
            let i = &prog[pc * 8..pc * 8 + 8];
            let code = u16::from_ne_bytes([i[0], i[1]]);
            let k = u32::from_ne_bytes([i[4], i[5], i[6], i[7]]);
            let jump = |c: bool| pc + 1 + usize::from(if c { i[2] } else { i[3] });
            pc = match code {
                0x20 => {
                    acc = if k == 4 { arch } else { nr };
                    pc + 1
                }
                0x15 => jump(acc == k),
                0x35 => jump(acc >= k),
                0x25 => jump(acc > k),
                0x06 => return k,
                _ => panic!("unknown opcode"),
            };
        }
    }

    #[test]
    fn filter_hides_exactly_the_xattr_calls() {
        for nr in 0..600 {
            let denied = (188..=199).contains(&nr) || (463..=466).contains(&nr);
            let want = if denied { 0x0005_005f } else { 0x7fff_0000 };
            assert_eq!(verdict(0xc000_003e, nr), want, "syscall {nr}");
            assert_eq!(verdict(0x4000_0003, nr), 0x7fff_0000, "i386 syscall {nr}");
        }
    }

    #[test]
    fn network_only_for_fixed_outputs() {
        assert!(has(&boxed(false, false), &["--unshare-net"]));
        assert!(!has(&boxed(true, false), &["--unshare-net"]));
    }

    #[test]
    fn fakeroot_maps_to_uid_zero() {
        assert!(has(&boxed(false, true), &["--uid", "0", "--gid", "0"]));
        assert!(has(
            &boxed(false, false),
            &["--uid", "1000", "--gid", "100"]
        ));
    }
}
