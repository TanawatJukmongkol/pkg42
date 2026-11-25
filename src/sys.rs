//! The bundle of effects handed to the imperative shell.
use crate::http::Http;
use crate::layout::Layout;
use crate::store::Store;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

pub struct Sys {
    pub layout: Layout,
    pub store: Store,
    pub http: Http,
    pub verbose: bool,
}

impl Sys {
    pub fn new(layout: Layout, verbose: bool) -> Self {
        Self {
            store: Store::open(&layout),
            http: Http::new(),
            layout,
            verbose,
        }
    }
}

/// Maps `f` over `items` on up to `n` threads, keeping order.
pub fn par_map<T: Sync, R: Send>(items: &[T], n: usize, f: impl Fn(&T) -> R + Sync) -> Vec<R> {
    let next = AtomicUsize::new(0);
    let out: Mutex<Vec<(usize, R)>> = Mutex::new(Vec::with_capacity(items.len()));
    std::thread::scope(|s| {
        for _ in 0..n.min(items.len()) {
            s.spawn(|| {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(item) = items.get(i) else { return };
                    let r = f(item);
                    out.lock().expect("not poisoned").push((i, r));
                }
            });
        }
    });
    let mut v = out.into_inner().expect("not poisoned");
    v.sort_by_key(|(i, _)| *i);
    v.into_iter().map(|(_, r)| r).collect()
}

pub fn human(n: u64) -> String {
    match n {
        n if n >= 1 << 30 => format!("{:.1} GiB", n as f64 / (1u64 << 30) as f64),
        n if n >= 1 << 20 => format!("{:.1} MiB", n as f64 / (1u64 << 20) as f64),
        n => format!("{:.0} KiB", (n as f64 / 1024.0).ceil()),
    }
}
