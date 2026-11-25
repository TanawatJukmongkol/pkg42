//! Program interpreter for binaries that were not built by Nix: what nix-ld
//! does, without environment variables. It appears as
//! /lib64/ld-linux-x86-64.so.2 inside the pkg42 view. The kernel maps it next to
//! the program; it maps the real dynamic loader, either the host's or the one
//! of Nix's glibc, and jumps to it. The host's is used unless the program asks
//! for a library or symbol version that only the Nix libraries provide.
//!
//! Freestanding: no libc, and it relocates itself.
#![no_std]
#![no_main]
use core::arch::{asm, global_asm};
use core::ffi::c_void;

/// Line 1: the Nix loader. Line 2: a file it needs. Other lines: what only Nix
/// provides, as "soname" or "soname:VERSION".
const CONFIG: &[u8] = b"/usr/lib/pkg42/loader\0";
const HOST: &[u8] = b"/usr/lib/x86_64-linux-gnu/ld-linux-x86-64.so.2\0";

global_asm!(
    ".globl _start",
    ".hidden _start",
    "_start:",
    "mov rbx, rsp",
    "mov rdi, rsp",
    "xor ebp, ebp",
    "and rsp, -16",
    "push rdi",
    "push rdi",
    "lea rdi, [rip + __ehdr_start]",
    "lea rsi, [rip + _DYNAMIC]",
    "call {relocate}",
    "pop rdi",
    "pop rdi",
    "lea rsi, [rip + _start]",
    "call {main}",
    "mov rsp, rbx",
    "xor edx, edx",
    "jmp rax",
    relocate = sym relocate,
    main = sym start,
);

/// Applies our own relocations. Calls to other functions may need them, so
/// there are none here.
unsafe extern "C" fn relocate(base: usize, dynamic: *const [usize; 2]) {
    unsafe {
        let (mut rela, mut size, mut d) = (0, 0, dynamic);
        loop {
            match d.read() {
                [0, _] => break,
                [7, v] => rela = base + v,
                [8, v] => size = v,
                _ => {}
            }
            d = d.add(1);
        }
        let mut r = rela as *const [usize; 3];
        while (r as usize) < rela + size {
            // Static PIEs have only R_X86_64_RELATIVE.
            let [at, _, addend] = r.read();
            ((base + at) as *mut usize).write_volatile(base + addend);
            r = r.add(1);
        }
    }
}

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    die(b"internal error")
}

#[unsafe(no_mangle)]
unsafe extern "C" fn memset(d: *mut c_void, c: i32, n: usize) -> *mut c_void {
    unsafe { asm!("rep stosb", inout("rdi") d => _, inout("rcx") n => _, in("al") c as u8) };
    d
}

#[unsafe(no_mangle)]
unsafe extern "C" fn memcpy(d: *mut c_void, s: *const c_void, n: usize) -> *mut c_void {
    unsafe { asm!("rep movsb", inout("rdi") d => _, inout("rsi") s => _, inout("rcx") n => _) };
    d
}

#[unsafe(no_mangle)]
unsafe extern "C" fn bcmp(a: *const c_void, b: *const c_void, n: usize) -> i32 {
    for i in 0..n {
        // Volatile, or the compiler would turn this into a call to bcmp.
        let x = unsafe { a.cast::<u8>().add(i).read_volatile() };
        let y = unsafe { b.cast::<u8>().add(i).read_volatile() };
        if x != y {
            return 1;
        }
    }
    0
}

unsafe fn syscall(n: usize, a: [usize; 6]) -> isize {
    let r: isize;
    unsafe {
        asm!("syscall", inlateout("rax") n => r, in("rdi") a[0], in("rsi") a[1],
            in("rdx") a[2], in("r10") a[3], in("r8") a[4], in("r9") a[5],
            lateout("rcx") _, lateout("r11") _)
    };
    r
}

fn die(msg: &[u8]) -> ! {
    unsafe {
        for m in [b"pkg42 loader: ".as_ptr() as usize, msg.as_ptr() as usize] {
            let n = if m == msg.as_ptr() as usize {
                msg.len()
            } else {
                14
            };
            syscall(1, [2, m, n, 0, 0, 0]);
        }
        syscall(1, [2, b"\n".as_ptr() as usize, 1, 0, 0, 0]);
        loop {
            syscall(231, [127, 0, 0, 0, 0, 0]);
        }
    }
}

fn open(path: *const u8) -> Option<usize> {
    const O_CLOEXEC: usize = 0o2000000;
    let fd = unsafe { syscall(2, [path as usize, O_CLOEXEC, 0, 0, 0, 0]) };
    (fd >= 0).then_some(fd as usize)
}

unsafe fn close(fd: usize) {
    unsafe { syscall(3, [fd, 0, 0, 0, 0, 0]) };
}

const NONE: usize = 0;
const READ: usize = 1;
const WRITE: usize = 2;
const PRIVATE: usize = 2;
const FIXED: usize = 16;
const ANON: usize = 32;

unsafe fn mmap(
    at: usize,
    len: usize,
    prot: usize,
    flags: usize,
    fd: usize,
    off: usize,
) -> Option<usize> {
    let r = unsafe { syscall(9, [at, len, prot, flags, fd, off]) };
    (!(-4095..0).contains(&r)).then_some(r as usize)
}

/// The whole file, mapped.
unsafe fn map_file(path: *const u8) -> Option<&'static [u8]> {
    unsafe {
        let fd = open(path)?;
        let mut stat = [0u64; 18];
        let ok = syscall(5, [fd, stat.as_mut_ptr() as usize, 0, 0, 0, 0]) == 0;
        let len = stat[6] as usize;
        let at = if ok && len > 0 {
            mmap(0, len, READ, PRIVATE, fd, 0)
        } else {
            None
        };
        close(fd);
        Some(core::slice::from_raw_parts(at? as *const u8, len))
    }
}

unsafe fn get<T: Copy>(p: usize) -> T {
    unsafe { (p as *const T).read_unaligned() }
}

unsafe fn cstr(p: usize) -> &'static [u8] {
    unsafe {
        let mut n = 0;
        while get::<u8>(p + n) != 0 {
            n += 1;
        }
        core::slice::from_raw_parts(p as *const u8, n)
    }
}

/// Does `list` (lines) contain `a`, or `a:b`?
fn listed(list: &[u8], a: &[u8], b: Option<&[u8]>) -> bool {
    list.split(|c| *c == b'\n').any(|line| match b {
        None => line == a,
        Some(b) => {
            line.len() == a.len() + 1 + b.len()
                && line.starts_with(a)
                && line.get(a.len()) == Some(&b':')
                && line.ends_with(b)
        }
    })
}

/// Does the program mapped with these program headers need Nix's libraries?
unsafe fn wants_nix(phdr: usize, phnum: usize, list: &[u8]) -> bool {
    unsafe {
        let mut bias = None;
        let mut dynamic = None;
        for i in 0..phnum {
            let p = phdr + i * 56;
            let vaddr: usize = get(p + 16);
            match get::<u32>(p) {
                6 => bias = Some(phdr.wrapping_sub(vaddr)),
                // No PT_PHDR: the headers follow the ELF header.
                1 if bias.is_none() => bias = Some((phdr - 64).wrapping_sub(vaddr)),
                2 => dynamic = Some(vaddr),
                _ => {}
            }
        }
        let (Some(bias), Some(dynamic)) = (bias, dynamic) else {
            return false;
        };
        let dynamic = bias.wrapping_add(dynamic);
        let (mut strtab, mut verneed) = (0, 0);
        let mut d = dynamic;
        while get::<usize>(d) != 0 {
            match get::<usize>(d) {
                5 => strtab = bias.wrapping_add(get(d + 8)),
                0x6fff_fffe => verneed = bias.wrapping_add(get(d + 8)),
                _ => {}
            }
            d += 16;
        }
        if strtab == 0 {
            return false;
        }
        d = dynamic;
        while get::<usize>(d) != 0 {
            if get::<usize>(d) == 1 && listed(list, cstr(strtab + get::<usize>(d + 8)), None) {
                return true;
            }
            d += 16;
        }
        let mut n = verneed;
        while n != 0 {
            let file = cstr(strtab + get::<u32>(n + 4) as usize);
            let mut a = n + get::<u32>(n + 8) as usize;
            for _ in 0..get::<u16>(n + 2) {
                let weak = get::<u16>(a + 4) & 2 != 0;
                let version = cstr(strtab + get::<u32>(a + 8) as usize);
                if !weak && listed(list, file, Some(version)) {
                    return true;
                }
                a += get::<u32>(a + 12) as usize;
            }
            let next = get::<u32>(n + 12) as usize;
            n = if next == 0 { 0 } else { n + next };
        }
        false
    }
}

struct Image {
    base: usize,
    entry: usize,
    phdr: usize,
    phnum: usize,
}

/// Maps an ELF file, anywhere.
unsafe fn map_elf(path: *const u8) -> Option<Image> {
    unsafe {
        const PAGE: usize = 4096;
        let down = |x: usize| x & !(PAGE - 1);
        let up = |x: usize| down(x + PAGE - 1);
        let fd = open(path)?;
        let mut head = [0u64; 256];
        let h = head.as_mut_ptr() as usize;
        let got = syscall(0, [fd, h, 2048, 0, 0, 0]);
        let phoff: usize = get(h + 32);
        let phnum = get::<u16>(h + 56) as usize;
        if got < 64 || get::<u32>(h) != 0x464c_457f || phoff + phnum * 56 > got as usize {
            close(fd);
            return None;
        }
        let loads = || {
            (0..phnum)
                .map(move |i| h + phoff + i * 56)
                .filter(|p| get::<u32>(*p) == 1)
        };
        let lo = down(loads().map(|p| get::<usize>(p + 16)).min()?);
        let hi = up(loads()
            .map(|p| get::<usize>(p + 16) + get::<usize>(p + 40))
            .max()?);
        let base = mmap(0, hi - lo, NONE, PRIVATE | ANON, usize::MAX, 0)?.wrapping_sub(lo);
        for p in loads() {
            let flags: u32 = get(p + 4);
            let (off, vaddr): (usize, usize) = (get(p + 8), get(p + 16));
            let (filesz, memsz): (usize, usize) = (get(p + 32), get(p + 40));
            // PF_X, PF_W, PF_R to PROT_READ, PROT_WRITE, PROT_EXEC
            let prot = (flags as usize & 4) >> 2 | flags as usize & 2 | (flags as usize & 1) << 2;
            let start = down(base.wrapping_add(vaddr));
            let file_end = base.wrapping_add(vaddr) + filesz;
            let mem_end = base.wrapping_add(vaddr) + memsz;
            if filesz > 0 {
                mmap(
                    start,
                    file_end - start,
                    prot,
                    PRIVATE | FIXED,
                    fd,
                    down(off),
                )?;
            }
            if memsz > filesz {
                let page = up(file_end);
                if prot & WRITE != 0 && filesz > 0 {
                    memset(file_end as *mut c_void, 0, page.min(up(mem_end)) - file_end);
                }
                let from = if filesz > 0 { page } else { start };
                if up(mem_end) > from {
                    mmap(
                        from,
                        up(mem_end) - from,
                        prot,
                        PRIVATE | FIXED | ANON,
                        usize::MAX,
                        0,
                    )?;
                }
            }
        }
        close(fd);
        Some(Image {
            base,
            entry: base.wrapping_add(get(h + 24)),
            phdr: base.wrapping_add(lo + phoff),
            phnum,
        })
    }
}

/// What `ld.so [OPTIONS] PROGRAM` is asked to run.
unsafe fn program(argv: *const usize) -> Option<usize> {
    unsafe {
        let mut i = 1;
        while *argv.add(i) != 0 {
            let a = cstr(*argv.add(i));
            if !a.starts_with(b"--") {
                return Some(*argv.add(i));
            }
            let has_value = [
                &b"--library-path"[..],
                b"--inhibit-rpath",
                b"--audit",
                b"--preload",
                b"--argv0",
                b"--glibc-hwcaps-prepend",
                b"--glibc-hwcaps-mask",
            ];
            i += 1;
            if has_value.contains(&a) && *argv.add(i) != 0 {
                i += 1;
            }
        }
        None
    }
}

/// Returns the address to jump to.
unsafe extern "C" fn start(sp: *mut usize, own_entry: usize) -> usize {
    unsafe {
        let argv = sp.add(1);
        let envp = argv.add(*sp + 1);
        let mut p = envp;
        let mut forced = 0u8;
        while *p != 0 {
            let v = cstr(*p);
            if v.starts_with(b"PKG42_LD=") {
                forced = v.get(9).copied().unwrap_or(0);
            }
            p = p.add(1);
        }
        let mut aux = p.add(1);
        let (mut phdr, mut phnum, mut entry, mut base) = (0, 0, 0, core::ptr::null_mut());
        while *aux != 0 {
            match *aux {
                3 => phdr = *aux.add(1),
                5 => phnum = *aux.add(1),
                7 => base = aux.add(1),
                9 => entry = *aux.add(1),
                23 if *aux.add(1) != 0 => forced = 0,
                _ => {}
            }
            aux = aux.add(2);
        }
        // Run as a command, as ldd does.
        let command = entry == own_entry;
        if command {
            phnum = 0;
            if let Some(image) = program(argv).and_then(|f| map_elf(f as *const u8)) {
                (phdr, phnum) = (image.phdr, image.phnum);
            }
        }
        let mut path = [0u8; 512];
        let mut nix = false;
        if let Some(conf) = map_file(CONFIG.as_ptr())
            && let Some(nl) = conf.iter().position(|c| *c == b'\n')
        {
            let rest = conf.get(nl + 1..).unwrap_or(&[]);
            let end = rest.iter().position(|c| *c == b'\n').unwrap_or(0);
            let (needed, list) = (
                rest.get(..end).unwrap_or(&[]),
                rest.get(end..).unwrap_or(&[]),
            );
            nix = nl < path.len()
                && match forced {
                    b'n' => true,
                    b'h' => false,
                    _ => wants_nix(phdr, phnum, list),
                };
            // The store may have been wiped.
            nix = nix && end < path.len();
            if nix {
                memcpy(path.as_mut_ptr().cast(), needed.as_ptr().cast(), end);
                match open(path.as_ptr()) {
                    Some(fd) => close(fd),
                    None => nix = false,
                }
                memset(path.as_mut_ptr().cast(), 0, path.len());
                memcpy(path.as_mut_ptr().cast(), conf.as_ptr().cast(), nl);
            }
            syscall(11, [conf.as_ptr() as usize, conf.len(), 0, 0, 0, 0]);
        }
        // The host's loader also serves if the other cannot be mapped.
        for p in [path.as_ptr(), HOST.as_ptr()] {
            if p == path.as_ptr() && !nix {
                continue;
            }
            if command {
                syscall(59, [p as usize, argv as usize, envp as usize, 0, 0, 0]);
            } else if let Some(image) = map_elf(p) {
                if base.is_null() {
                    die(b"no AT_BASE");
                }
                *base = image.base;
                return image.entry;
            }
        }
        die(b"cannot load a dynamic loader")
    }
}
