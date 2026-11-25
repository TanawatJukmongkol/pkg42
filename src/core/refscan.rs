//! Finds store path hashes inside a byte stream.
use std::collections::BTreeSet;

pub const HASH_LEN: usize = 32;

pub fn is_base32(b: u8) -> bool {
    b.is_ascii_digit() || (b.is_ascii_lowercase() && !matches!(b, b'e' | b'o' | b't' | b'u'))
}

/// Streaming scanner; matches may straddle `update` calls.
pub struct Scanner<'a> {
    candidates: &'a BTreeSet<String>,
    run: Vec<u8>,
    pub found: BTreeSet<String>,
}

impl<'a> Scanner<'a> {
    pub fn new(candidates: &'a BTreeSet<String>) -> Self {
        Self {
            candidates,
            run: Vec::new(),
            found: BTreeSet::new(),
        }
    }

    pub fn update(&mut self, data: &[u8]) {
        for &b in data {
            if !is_base32(b) {
                self.run.clear();
                continue;
            }
            if self.run.len() == HASH_LEN * 64 {
                self.run.drain(..HASH_LEN * 63 + 1);
            }
            self.run.push(b);
            if self.run.len() >= HASH_LEN {
                let window = &self.run[self.run.len() - HASH_LEN..];
                if let Ok(s) = std::str::from_utf8(window)
                    && self.candidates.contains(s)
                {
                    self.found.insert(s.to_owned());
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_across_chunk_boundaries() {
        let h = "vmg6xkpgylls4kmzd2di3w4886c34bwp".to_owned();
        let c = BTreeSet::from([h.clone(), "q7p8cvfxi5vplngni9a38n17ykhgcx1d".into()]);
        let text = format!("xx/nix/store/{h}-hello/bin");
        for cut in 0..text.len() {
            let mut s = Scanner::new(&c);
            s.update(&text.as_bytes()[..cut]);
            s.update(&text.as_bytes()[cut..]);
            assert_eq!(s.found, BTreeSet::from([h.clone()]));
        }
    }

    #[test]
    fn finds_inside_long_runs() {
        let h = "vmg6xkpgylls4kmzd2di3w4886c34bwp";
        let c = BTreeSet::from([h.to_owned()]);
        for pad in [0, 31, 2015, 2016, 2047, 2048, 5000] {
            let mut s = Scanner::new(&c);
            s.update(format!("{}{h}", "a".repeat(pad)).as_bytes());
            assert_eq!(s.found.len(), 1, "pad {pad}");
        }
    }
}
