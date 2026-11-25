//! What realisation shows. On a terminal: a few lines at the bottom that are
//! redrawn in place, the last lines of output above a progress bar. Elsewhere:
//! plain lines.
//!
//! No scroll regions and no hidden cursor: a session that is killed must not
//! leave the terminal in a strange state.
use crate::sys::human;
use std::collections::{BTreeMap, VecDeque};
use std::io::{IsTerminal, Write};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

const LOG_LINES: usize = 8;
/// How often output of a build appears where there is no terminal.
const QUIET: Duration = Duration::from_secs(30);

#[derive(Default)]
struct Ui {
    tty: bool,
    unicode: bool,
    /// Nested realisations share the bar.
    depth: usize,
    start: Option<Instant>,
    log: VecDeque<String>,
    units: (u64, u64),
    /// Paths counted already.
    seen: std::collections::HashSet<String>,
    bytes: (u64, u64),
    fetched: u64,
    built: u64,
    /// Builds in progress and when they started.
    active: BTreeMap<String, Instant>,
    last: String,
    /// Lines of the frame on the screen.
    drawn: usize,
    /// Where there is no terminal: when a build last said something.
    shown: BTreeMap<String, Instant>,
}

fn ui() -> MutexGuard<'static, Ui> {
    static UI: OnceLock<Mutex<Ui>> = OnceLock::new();
    UI.get_or_init(|| {
        let utf8 = ["LC_ALL", "LC_CTYPE", "LANG"]
            .iter()
            .find_map(|k| std::env::var(k).ok().filter(|v| !v.is_empty()))
            .is_some_and(|v| v.to_uppercase().contains("UTF-8"));
        let dumb = std::env::var("TERM").is_ok_and(|t| t == "dumb");
        Mutex::new(Ui {
            tty: std::io::stderr().is_terminal() && !dumb,
            unicode: utf8,
            ..Ui::default()
        })
    })
    .lock()
    .unwrap_or_else(|e| e.into_inner())
}

/// Shows the frame while it lives.
pub struct Frame;

/// Starts or extends the progress bar.
pub fn begin(units: u64, bytes: u64) -> Frame {
    let mut u = ui();
    if u.depth == 0 {
        u.start = Some(Instant::now());
        u.units = (0, 0);
        u.seen.clear();
        u.bytes = (0, 0);
        (u.fetched, u.built) = (0, 0);
        u.log.clear();
        if u.tty {
            std::thread::spawn(tick);
        }
    }
    u.depth += 1;
    u.units.1 += units;
    u.bytes.1 += bytes;
    Frame
}

impl Drop for Frame {
    fn drop(&mut self) {
        let mut u = ui();
        u.depth -= 1;
        if u.depth > 0 {
            return;
        }
        let was_drawn = u.drawn > 0;
        u.erase();
        if was_drawn && (u.fetched > 0 || u.built > 0) {
            let s = u.summary();
            u.print(&s);
        }
        u.active.clear();
    }
}

/// Redraws, so that the clock moves.
fn tick() {
    loop {
        std::thread::sleep(Duration::from_millis(200));
        let mut u = ui();
        if u.depth == 0 {
            return;
        }
        u.draw();
    }
}

/// A line that stays.
pub fn say(s: &str) {
    ui().print(s);
}

/// A line for the scrolling part; where there is no terminal, a line that stays.
pub fn note(s: &str) {
    let mut u = ui();
    if u.tty && u.depth > 0 {
        u.push(s.to_owned());
    } else {
        u.print(s);
    }
}

/// A line a builder printed. `loud` shows them all.
pub fn output(build: &str, line: &str, loud: bool) {
    let line = clean(line);
    if line.trim().is_empty() || line.starts_with("@nix ") {
        return;
    }
    let mut u = ui();
    let s = format!("{build}> {}", line.trim());
    if loud {
        u.print(&s);
    } else if u.tty && u.depth > 0 {
        u.push(s);
    } else if u.shown.get(build).is_none_or(|t| t.elapsed() > QUIET) {
        u.shown.insert(build.to_owned(), Instant::now());
        let started = u.active.get(build).map_or(0, |t| t.elapsed().as_secs());
        u.print(&format!("  {} {s}", clock(started)));
    }
}

/// A path is there.
/// `path` is there; `fetched` or `built` just now, or neither. Once per path.
pub fn done(path: &str, fetched: bool, built: Option<&str>) {
    let mut u = ui();
    if let Some(name) = built {
        u.built += 1;
        u.active.remove(name);
    }
    if !u.seen.insert(path.to_owned()) {
        return;
    }
    u.units.0 += 1;
    u.fetched += u64::from(fetched);
    u.last = path.to_owned();
}

/// A build starts.
pub fn building(name: &str) {
    let mut u = ui();
    u.active.insert(name.to_owned(), Instant::now());
    u.shown.remove(name);
    let s = format!("building {name}");
    if u.tty && u.depth > 0 {
        u.push(s);
    } else {
        u.print(&s);
    }
}

pub fn failed(name: &str) {
    ui().active.remove(name);
}

/// Bytes downloaded.
pub fn bytes(n: u64) {
    ui().bytes.0 += n;
}

fn clock(secs: u64) -> String {
    format!("{}:{:02}", secs / 60, secs % 60)
}

/// Without colours and control characters, which would break the frame.
fn clean(line: &str) -> String {
    let mut out = String::new();
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            // Colours and the like end with a letter.
            chars.by_ref().find(char::is_ascii_alphabetic);
        } else if c == '\t' {
            out.push(' ');
        } else if c == '\r' {
            // What a progress bar of its own leaves visible.
            out.clear();
        } else if !c.is_control() {
            out.push(c);
        }
    }
    out
}

fn fit(s: &str, width: usize) -> String {
    s.chars().take(width.saturating_sub(1)).collect()
}

fn size() -> (usize, usize) {
    // SAFETY: the kernel fills in `w`.
    unsafe {
        let mut w: libc::winsize = std::mem::zeroed();
        match libc::ioctl(2, libc::TIOCGWINSZ, &mut w) {
            0 if w.ws_col > 0 && w.ws_row > 0 => (w.ws_col.into(), w.ws_row.into()),
            _ => (80, 24),
        }
    }
}

/// The bar: `width` cells, `done` of `total` filled.
fn bar(done: u64, total: u64, width: usize, unicode: bool) -> String {
    let filled = match total {
        0 => 0,
        t => (done.min(t) as usize * width) / t as usize,
    };
    let (full, empty) = if unicode { ('█', '░') } else { ('#', '-') };
    std::iter::repeat_n(full, filled)
        .chain(std::iter::repeat_n(empty, width - filled))
        .collect()
}

impl Ui {
    fn push(&mut self, s: String) {
        if self.log.len() == LOG_LINES {
            self.log.pop_front();
        }
        self.log.push_back(s);
    }

    fn status(&self) -> String {
        let mut parts = vec![format!("{}/{}", self.units.0, self.units.1)];
        if self.bytes.1 > 0 {
            parts.push(format!(
                "{} of {}",
                human(self.bytes.0.min(self.bytes.1)),
                human(self.bytes.1)
            ));
        }
        let now = match self.active.iter().next() {
            Some((n, t)) => {
                let more = self.active.len() - 1;
                let more = if more > 0 {
                    format!(" +{more}")
                } else {
                    String::new()
                };
                format!("building {n} {}{more}", clock(t.elapsed().as_secs()))
            }
            None => self
                .last
                .split_once('-')
                .map_or(String::new(), |(_, n)| n.to_owned()),
        };
        if !now.is_empty() {
            parts.push(now);
        }
        let elapsed = self.start.map_or(0, |s| s.elapsed().as_secs());
        parts.push(clock(elapsed));
        parts.join(" · ")
    }

    fn summary(&self) -> String {
        let mut parts = Vec::new();
        if self.fetched > 0 {
            parts.push(format!("{} downloaded", self.fetched));
        }
        if self.bytes.0 > 0 {
            parts.push(human(self.bytes.0));
        }
        if self.built > 0 {
            parts.push(format!("{} built", self.built));
        }
        let elapsed = self.start.map_or(0, |s| s.elapsed().as_secs());
        format!("{} in {}", parts.join(", "), clock(elapsed))
    }

    fn lines(&self, width: usize, height: usize) -> Vec<String> {
        // The frame must never scroll the screen, or redrawing goes wrong.
        let room = height.saturating_sub(2).min(LOG_LINES);
        let mut v: Vec<String> = self
            .log
            .iter()
            .skip(self.log.len().saturating_sub(room))
            .map(|l| fit(&format!("  {l}"), width))
            .collect();
        let cells = (width / 4).clamp(10, 30);
        let b = bar(self.units.0, self.units.1, cells, self.unicode);
        v.push(fit(&format!("{b} {}", self.status()), width));
        v
    }

    fn erase(&mut self) {
        if !self.tty || self.drawn == 0 {
            return;
        }
        let mut s = String::from("\r");
        if self.drawn > 1 {
            s += &format!("\x1b[{}A", self.drawn - 1);
        }
        s += "\x1b[J";
        let mut e = std::io::stderr().lock();
        let _ = e.write_all(s.as_bytes());
        self.drawn = 0;
    }

    fn draw(&mut self) {
        if !self.tty || self.depth == 0 {
            return;
        }
        let (w, h) = size();
        let lines = self.lines(w, h);
        // Built first and written at once, so that it does not flicker.
        let mut s = String::from("\r");
        if self.drawn > 1 {
            s += &format!("\x1b[{}A", self.drawn - 1);
        }
        for (i, l) in lines.iter().enumerate() {
            s += "\x1b[2K";
            s += l;
            if i + 1 < lines.len() {
                s += "\n";
            }
        }
        s += "\x1b[J";
        let mut e = std::io::stderr().lock();
        let _ = e.write_all(s.as_bytes()).and_then(|()| e.flush());
        self.drawn = lines.len();
    }

    fn print(&mut self, s: &str) {
        let redraw = self.drawn > 0;
        self.erase();
        let _ = writeln!(std::io::stderr().lock(), "{s}");
        if redraw {
            self.draw();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bars() {
        assert_eq!(bar(0, 0, 4, false), "----");
        assert_eq!(bar(1, 4, 4, false), "#---");
        assert_eq!(bar(9, 4, 4, true), "████");
    }

    #[test]
    fn lines_are_cleaned() {
        assert_eq!(clean("\x1b[1;32mCompiling\x1b[0m\tx"), "Compiling x");
        assert_eq!(clean("10%\r50%\r100%"), "100%");
        assert_eq!(fit("abcdef", 4), "abc");
    }

    #[test]
    fn the_frame_fits_the_terminal() {
        let mut u = Ui::default();
        for i in 0..20 {
            u.push(format!("line {i} {}", "x".repeat(100)));
        }
        u.units = (3, 10);
        u.last = "hello-2.12".into();
        u.depth = 1;
        let v = u.lines(40, 6);
        assert_eq!(v.len(), 5);
        assert!(v.iter().all(|l| l.chars().count() < 40));
        assert!(v[0].starts_with("  line 16"));
        assert!(v[4].starts_with("###------- 3/10"));
        assert!(v[4].contains("3/10"));
        // A tiny terminal still gets the bar.
        assert_eq!(u.lines(40, 2).len(), 1);
    }
}
