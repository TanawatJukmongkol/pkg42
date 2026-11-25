//! HTTP with retries.
use anyhow::{Context, Result, bail};
use std::io::Read;
use std::time::Duration;

pub struct Http {
    agent: ureq::Agent,
}

impl Http {
    pub fn new() -> Self {
        let agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .timeout_connect(Some(Duration::from_secs(15)))
            .timeout_recv_response(Some(Duration::from_secs(60)))
            .max_idle_connections_per_host(24)
            .user_agent("pkg42")
            .build()
            .into();
        Self { agent }
    }

    /// `None` means the resource does not exist.
    pub fn get(&self, url: &str) -> Result<Option<Box<dyn Read + Send>>> {
        let mut last = None;
        for attempt in 0..4u64 {
            if attempt > 0 {
                std::thread::sleep(Duration::from_millis(400 << attempt));
            }
            match self.agent.get(url).call() {
                Ok(r) => match r.status().as_u16() {
                    200 => return Ok(Some(Box::new(r.into_body().into_reader()))),
                    403 | 404 | 410 => return Ok(None),
                    s if s == 429 || s >= 500 => last = Some(anyhow::anyhow!("HTTP status {s}")),
                    s => bail!("fetching {url}: HTTP status {s}"),
                },
                Err(e) => last = Some(e.into()),
            }
        }
        Err(last.expect("at least one attempt")).with_context(|| format!("fetching {url}"))
    }

    pub fn need(&self, url: &str) -> Result<Box<dyn Read + Send>> {
        self.get(url)?
            .with_context(|| format!("fetching {url}: not found"))
    }

    pub fn text(&self, url: &str) -> Result<Option<String>> {
        let Some(r) = self.get(url)? else {
            return Ok(None);
        };
        let mut s = String::new();
        r.take(64 << 20)
            .read_to_string(&mut s)
            .with_context(|| format!("reading {url}"))?;
        Ok(Some(s))
    }
}

pub fn decompress(kind: &str, r: impl Read + Send + 'static) -> Result<Box<dyn Read + Send>> {
    Ok(match kind {
        "none" | "" => Box::new(r),
        "xz" => Box::new(liblzma::read::XzDecoder::new_multi_decoder(r)),
        "zstd" | "zst" => Box::new(zstd::Decoder::new(r)?),
        "gzip" | "gz" => Box::new(flate2::read::MultiGzDecoder::new(r)),
        "bzip2" | "bz2" => Box::new(bzip2::read::MultiBzDecoder::new(r)),
        "br" => Box::new(brotli_decompressor::Decompressor::new(r, 64 << 10)),
        k => bail!("unsupported compression '{k}'"),
    })
}
