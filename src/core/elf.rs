//! The little of ELF that matters for choosing libraries.
use std::collections::BTreeSet;
use std::io;

/// A shared library for x86-64.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Library {
    pub soname: Option<String>,
    /// Symbol versions it defines.
    pub versions: BTreeSet<String>,
}

fn u16_at(b: &[u8], o: usize) -> Option<u64> {
    Some(u16::from_le_bytes(b.get(o..o + 2)?.try_into().ok()?).into())
}
fn u32_at(b: &[u8], o: usize) -> Option<u64> {
    Some(u32::from_le_bytes(b.get(o..o + 4)?.try_into().ok()?).into())
}
fn u64_at(b: &[u8], o: usize) -> Option<u64> {
    Some(u64::from_le_bytes(b.get(o..o + 8)?.try_into().ok()?))
}

/// Parses what `read(offset, length)` returns parts of; it may return less at
/// the end of the file. `None` if it is not an x86-64 shared library.
pub fn library(
    mut read: impl FnMut(u64, usize) -> io::Result<Vec<u8>>,
) -> io::Result<Option<Library>> {
    const SHARED: u64 = 3;
    const X86_64: u64 = 62;
    let h = read(0, 64)?;
    if !h.starts_with(b"\x7fELF\x02\x01")
        || u16_at(&h, 16) != Some(SHARED)
        || u16_at(&h, 18) != Some(X86_64)
    {
        return Ok(None);
    }
    let (Some(phoff), Some(phnum)) = (u64_at(&h, 32), u16_at(&h, 56)) else {
        return Ok(None);
    };
    let ph = read(phoff, phnum as usize * 56)?;
    let mut loads = Vec::new();
    let mut dynamic = None;
    for p in ph.as_chunks::<56>().0 {
        let f = |o| u64_at(p, o).expect("56 bytes");
        let (off, vaddr, size) = (f(8), f(16), f(32));
        match u32_at(p, 0) {
            Some(1) => loads.push((off, vaddr, size)),
            Some(2) => dynamic = Some((off, size)),
            _ => {}
        }
    }
    let Some((off, size)) = dynamic else {
        return Ok(None);
    };
    // Offset and bytes left in the segment.
    let locate = |v: u64| {
        loads
            .iter()
            .find(|(_, a, n)| (*a..a.saturating_add(*n)).contains(&v))
            .map(|(o, a, n)| (o + (v - a), n - (v - a)))
    };
    let (mut strtab, mut strsz, mut soname, mut verdef) = (None, 0, None, None);
    let dynamic = read(off, size.min(1 << 20) as usize)?;
    for d in dynamic.as_chunks::<16>().0 {
        let v = u64_at(d, 8).expect("16 bytes");
        match u64_at(d, 0).expect("16 bytes") {
            0 => break,
            5 => strtab = locate(v),
            10 => strsz = v,
            14 => soname = Some(v),
            0x6fff_fffc => verdef = locate(v),
            _ => {}
        }
    }
    let Some((strtab, _)) = strtab else {
        return Ok(None);
    };
    let strings = read(strtab, strsz.min(64 << 20) as usize)?;
    let string = |o: u64| -> Option<String> {
        let s = strings.get(usize::try_from(o).ok()?..)?;
        let s = &s[..s.iter().position(|c| *c == 0)?];
        Some(String::from_utf8_lossy(s).into_owned())
    };
    let mut versions = BTreeSet::new();
    if let Some((off, left)) = verdef {
        let b = read(off, left.min(1 << 20) as usize)?;
        let mut at = 0;
        while let (Some(flags), Some(aux), Some(next)) =
            (u16_at(&b, at + 2), u32_at(&b, at + 12), u32_at(&b, at + 16))
        {
            // The base definition is the library's name.
            if flags & 1 == 0 {
                versions.extend(u32_at(&b, at + aux as usize).and_then(string));
            }
            if next == 0 {
                break;
            }
            at += next as usize;
        }
    }
    Ok(Some(Library {
        soname: soname.and_then(string),
        versions,
    }))
}

/// Can this program start without a dynamic loader? Takes its first bytes.
pub fn is_static(head: &[u8]) -> bool {
    const INTERP: u64 = 3;
    let (Some(phoff), Some(phnum)) = (u64_at(head, 32), u16_at(head, 56)) else {
        return false;
    };
    head.starts_with(b"\x7fELF\x02\x01")
        && (0..phnum).all(|i| {
            usize::try_from(phoff.saturating_add(i * 56))
                .ok()
                .and_then(|o| u32_at(head, o))
                .is_some_and(|t| t != INTERP)
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::FileExt;

    fn parse(p: &str) -> Option<Library> {
        let f = std::fs::File::open(p).unwrap();
        library(|off, n| {
            let mut b = vec![0; n];
            let got = f.read_at(&mut b, off)?;
            b.truncate(got);
            Ok(b)
        })
        .unwrap()
    }

    #[test]
    fn reads_the_host_libc() {
        let Some(l) = parse("/lib/x86_64-linux-gnu/libc.so.6") else {
            panic!("not a library")
        };
        assert_eq!(l.soname.as_deref(), Some("libc.so.6"));
        assert!(l.versions.contains("GLIBC_2.2.5"));
        assert!(!l.versions.contains("libc.so.6"));
    }

    #[test]
    fn tells_static_programs() {
        assert!(is_static(include_bytes!(concat!(
            env!("OUT_DIR"),
            "/ld.so"
        ))));
        assert!(!is_static(&std::fs::read("/usr/bin/env").unwrap()));
        assert!(!is_static(b"#!/bin/sh"));
        assert!(!is_static(b""));
    }

    #[test]
    fn rejects_other_files() {
        assert_eq!(parse("/etc/passwd"), None);
        // Truncated anywhere: no panic.
        let b = std::fs::read("/lib/x86_64-linux-gnu/libdl.so.2").unwrap();
        for end in (0..b.len()).step_by(97) {
            let _ = library(|off, n| {
                let b = &b[..end];
                let from = (off as usize).min(b.len());
                Ok(b[from..from.saturating_add(n).min(b.len())].to_vec())
            });
        }
    }
}
