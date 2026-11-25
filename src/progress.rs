//! Shows that a build is alive: one line that is rewritten on a terminal, or a
//! line now and then elsewhere.
use std::io::{IsTerminal, Write};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

pub struct Progress {
    lines: Option<Sender<String>>,
    thread: Option<JoinHandle<()>>,
}

impl Progress {
    pub fn start(name: &str) -> Self {
        let (tx, rx) = channel();
        let name = name.to_owned();
        Self {
            lines: Some(tx),
            thread: Some(std::thread::spawn(move || watch(&name, &rx))),
        }
    }

    /// The last thing the builder said.
    pub fn line(&self, s: &str) {
        // Structured messages are not for people.
        if let Some(tx) = &self.lines
            && !s.trim().is_empty()
            && !s.starts_with("@nix ")
        {
            let _ = tx.send(s.to_owned());
        }
    }
}

impl Drop for Progress {
    fn drop(&mut self) {
        self.lines = None;
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn watch(name: &str, lines: &Receiver<String>) {
    let tty = std::io::stderr().is_terminal();
    let every = Duration::from_millis(if tty { 500 } else { 30_000 });
    let start = Instant::now();
    let mut next = start + every;
    let mut last = "starting".to_owned();
    let mut shown = false;
    loop {
        match lines.recv_timeout(next.saturating_duration_since(Instant::now())) {
            Ok(l) => {
                last = l;
                if Instant::now() < next {
                    continue;
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        next = Instant::now() + every;
        let s = status(name, start.elapsed().as_secs(), &last, width());
        let mut err = std::io::stderr().lock();
        let _ = if tty {
            write!(err, "\r\x1b[K{s}").and_then(|()| err.flush())
        } else {
            writeln!(err, "{s}")
        };
        shown = true;
    }
    if tty && shown {
        eprint!("\r\x1b[K");
    }
}

/// Fits in `width` columns, whatever the builder printed.
fn status(name: &str, secs: u64, line: &str, width: usize) -> String {
    let mut clean = String::new();
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            // Colours and the like end with a letter.
            chars.by_ref().find(char::is_ascii_alphabetic);
        } else if !c.is_control() {
            clean.push(c);
        } else if c == '\t' {
            clean.push(' ');
        }
    }
    format!("  {}:{:02} {name}: {}", secs / 60, secs % 60, clean.trim())
        .chars()
        .take(width.saturating_sub(1))
        .collect()
}

fn width() -> usize {
    // SAFETY: the kernel fills in `w`.
    unsafe {
        let mut w: libc::winsize = std::mem::zeroed();
        match libc::ioctl(2, libc::TIOCGWINSZ, &mut w) {
            0 if w.ws_col > 0 => w.ws_col.into(),
            _ => 80,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_is_one_clean_line() {
        assert_eq!(
            status("x-1", 75, "\x1b[1;32m   Compiling\x1b[0m\tring\r", 80),
            "  1:15 x-1: Compiling ring"
        );
        assert_eq!(status("x-1", 0, &"y".repeat(500), 40).len(), 39);
    }

    #[test]
    fn stops() {
        let p = Progress::start("x");
        p.line("hello");
        drop(p);
    }
}
