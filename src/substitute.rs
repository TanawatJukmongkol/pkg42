//! Binary cache client. Nothing unsigned or with a wrong hash gets in.
use crate::http::decompress;
use crate::nar::{self, Hashing};
use crate::store::{Half, Info, sri};
use crate::sys::Sys;
use anyhow::{Context, Result, bail};
use nix_compat::narinfo::{NarInfo, VerifyingKey};
use nix_compat::nixbase32;
use nix_compat::store_path::StorePath;
use std::io::{BufReader, Read};

pub const CACHE: &str = "https://cache.nixos.org";
const KEY: &str = "cache.nixos.org-1:6NCHdD59X431o0gWypbMrAURkbJ16ZPMQFGspcDShjY=";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Remote {
    pub path: StorePath,
    pub url: String,
    pub compression: String,
    pub nar_hash: [u8; 32],
    pub nar_size: u64,
    pub download: u64,
    pub references: Vec<StorePath>,
    pub deriver: Option<String>,
    pub signatures: Vec<String>,
}

/// Parses and authenticates a narinfo for `want`.
pub fn verify(text: &str, want: &StorePath, key: &str) -> Result<Remote> {
    let n = NarInfo::parse(text).context("parsing narinfo")?;
    if n.store_path.to_owned() != *want {
        bail!("narinfo is for {}, not {want}", n.store_path);
    }
    let key = VerifyingKey::parse(key).context("parsing public key")?;
    let fp = n.fingerprint();
    if !n.signatures.iter().any(|s| key.verify(&fp, s)) {
        bail!("no trusted signature for {want}");
    }
    Ok(Remote {
        path: want.clone(),
        url: n.url.to_owned(),
        compression: n.compression.unwrap_or("none").to_owned(),
        nar_hash: n.nar_hash,
        nar_size: n.nar_size,
        download: n.file_size.unwrap_or(n.nar_size),
        references: n.references.iter().map(|r| r.to_owned()).collect(),
        deriver: n.deriver.as_ref().map(|d| d.to_string()),
        signatures: n.signatures.iter().map(|s| s.to_string()).collect(),
    })
}

pub fn query(sys: &Sys, p: &StorePath) -> Result<Option<Remote>> {
    let url = format!("{CACHE}/{}.narinfo", nixbase32::encode(p.digest()));
    sys.http.text(&url)?.map(|t| verify(&t, p, KEY)).transpose()
}

/// Downloads, verifies and places a path; the caller registers it.
pub fn install(sys: &Sys, r: &Remote, half: Half) -> Result<Info> {
    let mut tries = 0;
    loop {
        match sys.store.place(&r.path, half, |tmp| download(sys, r, tmp)) {
            Ok(_) => break,
            Err(_) if tries < 2 => tries += 1,
            Err(e) => return Err(e).with_context(|| format!("downloading {}", r.path)),
        }
    }
    Ok(Info {
        path: r.path.to_string(),
        nar_hash: sri(&r.nar_hash),
        nar_size: r.nar_size,
        references: r.references.iter().map(ToString::to_string).collect(),
        deriver: r.deriver.clone(),
        signatures: r.signatures.clone(),
    })
}

/// Tells the progress bar.
struct Counted<R>(R);

impl<R: Read> Read for Counted<R> {
    fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
        let n = self.0.read(b)?;
        crate::ui::bytes(n as u64);
        Ok(n)
    }
}

fn download(sys: &Sys, r: &Remote, dest: &std::path::Path) -> Result<()> {
    let body = Counted(sys.http.need(&format!("{CACHE}/{}", r.url))?);
    let plain = decompress(&r.compression, BufReader::with_capacity(256 << 10, body))?;
    let mut h = BufReader::with_capacity(256 << 10, Hashing::new(plain.take(r.nar_size)));
    nar::restore(&mut h, dest)?;
    let (hash, size) = h.into_inner().finish();
    if hash != r.nar_hash || size != r.nar_size {
        bail!(
            "hash mismatch: expected {}, got {}",
            sri(&r.nar_hash),
            sri(&hash)
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::parse;

    const INFO: &str = include_str!("testdata/hello.narinfo");

    fn path() -> StorePath {
        let l = INFO
            .lines()
            .next()
            .unwrap()
            .strip_prefix("StorePath: /nix/store/")
            .unwrap();
        parse(l).unwrap()
    }

    #[test]
    fn accepts_genuine_narinfo() {
        assert_eq!(verify(INFO, &path(), KEY).unwrap().path, path());
    }

    #[test]
    fn rejects_tampering() {
        let size = INFO.lines().find(|l| l.starts_with("NarSize")).unwrap();
        let bad = INFO.replace(size, "NarSize: 1");
        assert!(
            verify(&bad, &path(), KEY)
                .unwrap_err()
                .to_string()
                .contains("signature")
        );
        let other = parse("q7p8cvfxi5vplngni9a38n17ykhgcx1d-ripgrep-15.1.0").unwrap();
        assert!(verify(INFO, &other, KEY).is_err());
        let wrong = "cache.nixos.org-1:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";
        assert!(verify(INFO, &path(), wrong).is_err());
    }
}
