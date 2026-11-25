//! glibc's ld.so.cache (the format of glibc 2.32 and newer).
use std::cmp::Ordering;
use std::collections::BTreeMap;

const MAGIC: &[u8] = b"glibc-ld.so.cache1.1";
const HEADER: usize = 48;
const ENTRY: usize = 24;
/// 64-bit x86-64 library for glibc.
const FLAGS: u32 = 0x0303;

/// soname -> path. The first entry of a name wins, as in ld.so.
pub fn parse(b: &[u8]) -> BTreeMap<String, String> {
    entries(b).into_iter().rev().collect()
}

fn entries(b: &[u8]) -> Vec<(String, String)> {
    let mut m = Vec::new();
    // Older ldconfigs put another table in front.
    let Some(start) = b.windows(MAGIC.len()).position(|w| w == MAGIC) else {
        return m;
    };
    let b = &b[start..];
    let u32_at =
        |o: usize| -> Option<u32> { Some(u32::from_le_bytes(b.get(o..o + 4)?.try_into().ok()?)) };
    let string = |o: u32| -> Option<String> {
        let s = b.get(o as usize..)?;
        String::from_utf8(s[..s.iter().position(|c| *c == 0)?].to_vec()).ok()
    };
    for i in 0..u32_at(20).unwrap_or(0) as usize {
        let e = HEADER + i * ENTRY;
        let (Some(flags), Some(k), Some(v)) = (u32_at(e), u32_at(e + 4), u32_at(e + 8)) else {
            break;
        };
        // Skips variants for particular CPUs.
        let hwcap = (u32_at(e + 16), u32_at(e + 20));
        if flags == FLAGS
            && hwcap == (Some(0), Some(0))
            && let (Some(k), Some(v)) = (string(k), string(v))
        {
            m.push((k, v));
        }
    }
    m
}

/// glibc's _dl_cache_libcmp: numbers compare by value.
fn libcmp(a: &[u8], b: &[u8]) -> Ordering {
    let number = |s: &[u8]| {
        let n = s.iter().take_while(|c| c.is_ascii_digit()).count();
        let v = s[..n].iter().fold(0u32, |v, c| {
            v.wrapping_mul(10).wrapping_add(u32::from(c - b'0'))
        });
        // glibc computes in int.
        (v as i32, n)
    };
    let (mut a, mut b) = (a, b);
    loop {
        match (a.first(), b.first()) {
            (None, None) => return Ordering::Equal,
            (None, Some(c)) if c.is_ascii_digit() => return Ordering::Less,
            (Some(c), None) if c.is_ascii_digit() => return Ordering::Greater,
            (None, _) => return Ordering::Less,
            (_, None) => return Ordering::Greater,
            (Some(x), Some(y)) => match (x.is_ascii_digit(), y.is_ascii_digit()) {
                (true, true) => {
                    let ((v, n), (w, m)) = (number(a), number(b));
                    if v != w {
                        return v.cmp(&w);
                    }
                    (a, b) = (&a[n..], &b[m..]);
                }
                (true, false) => return Ordering::Greater,
                (false, true) => return Ordering::Less,
                // glibc compares (signed) chars; names are ASCII.
                _ if x != y => return x.cmp(y),
                _ => (a, b) = (&a[1..], &b[1..]),
            },
        }
    }
}

pub fn render(libs: &BTreeMap<String, String>) -> Vec<u8> {
    let mut entries: Vec<(&String, &String)> = libs.iter().collect();
    // ld.so searches a table in descending order.
    entries.sort_by(|a, b| libcmp(b.0.as_bytes(), a.0.as_bytes()));
    let base = HEADER + entries.len() * ENTRY;
    let mut strings = Vec::new();
    let mut add = |s: &str| {
        let at = base + strings.len();
        strings.extend_from_slice(s.as_bytes());
        strings.push(0);
        at as u32
    };
    let mut table = Vec::new();
    for (k, v) in &entries {
        for x in [FLAGS, add(k), add(v), 0, 0, 0] {
            table.extend(x.to_le_bytes());
        }
    }
    let mut out = MAGIC.to_vec();
    out.extend((entries.len() as u32).to_le_bytes());
    out.extend((strings.len() as u32).to_le_bytes());
    out.push(2); // little endian
    out.resize(HEADER, 0);
    out.extend(table);
    out.extend(strings);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn orders_like_glibc() {
        let lt = |a: &str, b: &str| libcmp(a.as_bytes(), b.as_bytes()) == Ordering::Less;
        assert!(lt("libx.so.9", "libx.so.10"));
        assert!(lt("libx.so", "libx.so.1"));
        assert!(lt("liba.so.2", "libb.so.1"));
        assert!(lt("lib-x.so", "lib1.so"));
        assert_eq!(libcmp(b"libx.so.1", b"libx.so.1"), Ordering::Equal);
    }

    #[test]
    fn round_trip() {
        let m: BTreeMap<String, String> = [("libc.so.6", "/a/libc.so.6"), ("libz.so.1", "/b/z")]
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
            .into();
        let b = render(&m);
        assert_eq!(parse(&b), m);
        assert!(parse(b"nonsense").is_empty());
        for end in 0..b.len() {
            parse(&b[..end]);
        }
    }

    /// Our order is the one ldconfig used for the host's own table.
    #[test]
    fn agrees_with_the_host() {
        let b = std::fs::read("/etc/ld.so.cache").unwrap();
        let e = entries(&b);
        assert!(e.iter().any(|(k, _)| k == "libc.so.6"));
        assert!(e.is_sorted_by(|x, y| libcmp(x.0.as_bytes(), y.0.as_bytes()) != Ordering::Less));
    }
}
