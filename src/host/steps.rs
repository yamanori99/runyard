//! Compact step output for bootstrap and OS maintenance: one line per step with a mark and an
//! optional note. Each step's own output goes to a log file; on failure its last lines are shown.
//! Live steps (the drain) and --verbose also show the output as it comes.

use super::{Out, say};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Instant;

pub struct Ui {
    pub log_path: PathBuf,
    log: Option<File>,
    color: bool,
    unicode: bool,
    tty: bool,
    pub verbose: bool,
    n: usize,
    /// The step that is running (named when a signal interrupts it).
    pub current: Option<String>,
}

impl Ui {
    pub fn new(log_path: &Path, verbose: bool) -> Ui {
        if let Some(d) = log_path.parent() {
            let _ = super::mkdir_mode(d, 0o755);
        }
        let log = File::create(log_path).ok();
        // SAFETY: isatty has no preconditions.
        let tty = unsafe { libc::isatty(1) == 1 };
        let no_color = std::env::var_os("NO_COLOR").is_some();
        let term = std::env::var("TERM").unwrap_or_default();
        // Set by `runyard update`, whose view of the output is a terminal.
        let forced = std::env::var("LAB_RUNNER_FORCE_COLOR").as_deref() == Ok("1");
        let color = !no_color && ((tty && !term.is_empty() && term != "dumb") || forced);
        let locale = ["LC_ALL", "LC_CTYPE", "LANG"]
            .iter()
            .find_map(|k| std::env::var(k).ok().filter(|v| !v.is_empty()))
            .unwrap_or_default()
            .to_ascii_lowercase();
        let unicode = (locale.contains("utf-8") || locale.contains("utf8")) && term != "linux";
        Ui {
            log_path: log_path.to_path_buf(),
            log,
            color,
            unicode,
            tty,
            verbose,
            n: 0,
            current: None,
        }
    }

    pub fn c(&self, code: &str, s: &str) -> String {
        if self.color {
            format!("\x1b[{code}m{s}\x1b[0m")
        } else {
            s.to_string()
        }
    }

    pub fn log(&mut self, s: &str) {
        if let Some(f) = &mut self.log {
            let _ = writeln!(f, "{s}");
        }
    }

    /// To the terminal (if it is still there) and always to the log.
    pub fn both(&mut self, s: &str) {
        say(s);
        self.log(s);
    }

    pub fn header(&mut self, s: &str) {
        say("");
        say(&self.c("1", s));
        self.log(&format!("=== {s}"));
    }

    /// Run one step. Err carries the exit code for the program (1, or 128+signal).
    pub fn step(
        &mut self,
        label: &str,
        live: bool,
        f: impl FnOnce(&mut Step) -> Result<(), String>,
    ) -> Result<(), i32> {
        self.n += 1;
        self.current = Some(label.to_string());
        let n = self.n;
        self.log(&format!("=== {n}. {label}"));
        let shown = live || self.verbose;
        if self.verbose {
            say(&self.c("1", &format!("==> {label}")));
        } else if live {
            say(&format!("  {} {label}", self.c("36", "...")));
        } else if self.tty {
            print!("  {} {label} ", self.c("36", "..."));
            let _ = std::io::stdout().flush();
        }
        let start = Instant::now();
        let (res, notes, tail) = {
            let mut s = Step {
                ui: self,
                shown,
                notes: vec![],
                tail: vec![],
                label: label.to_string(),
                start,
                said_slow: false,
            };
            let r = f(&mut s);
            (r, s.notes, s.tail)
        };
        let secs = start.elapsed().as_secs();
        let took = if secs >= 2 {
            format!(" {}", self.c("2", &format!("({secs}s)")))
        } else {
            String::new()
        };
        if self.tty && !shown {
            print!("\r\x1b[K");
        }
        self.current = None;
        let signal = super::interrupted();
        match res {
            Ok(()) if signal.is_none() => {
                let m = self.c("32", if self.unicode { "✓" } else { "ok" });
                say(&format!("  {m} {label}{took}"));
                for l in &notes {
                    say(&format!("      {}", self.c("2", l)));
                }
                Ok(())
            }
            r => {
                if let Some(sig) = signal {
                    // The caller says what happened; keep the step's name for it.
                    self.current = Some(label.to_string());
                    if let Err(e) = r {
                        self.log(&e);
                    }
                    return Err(128 + sig);
                }
                let e = r.err().unwrap_or_default();
                self.log(&e);
                let m = self.c("31", if self.unicode { "✗" } else { "XX" });
                say(&format!("  {m} {label}{took}"));
                if !shown {
                    say("      last lines of this step:");
                    let from = tail.len().saturating_sub(25);
                    for l in tail.iter().skip(from) {
                        say(&format!("      | {l}"));
                    }
                }
                say(&format!("      {e}"));
                say("");
                say(&format!(
                    "{} {label}; full log: {}",
                    self.c("31", "failed:"),
                    self.log_path.display()
                ));
                Err(1)
            }
        }
    }
}

pub struct Step<'a> {
    pub ui: &'a mut Ui,
    shown: bool,
    notes: Vec<String>,
    tail: Vec<String>,
    label: String,
    start: Instant,
    said_slow: bool,
}

impl Step<'_> {
    /// Without a terminal (run as a unit, output followed elsewhere): say what is running if it
    /// takes long.
    fn tick(&mut self) {
        if !self.shown && !self.ui.tty && !self.said_slow && self.start.elapsed().as_secs() >= 5 {
            self.said_slow = true;
            let l = format!("  {} {}", self.ui.c("36", "..."), self.label);
            say(&l);
        }
    }
}

impl Out for Step<'_> {
    fn line(&mut self, s: &str) {
        self.ui.log(s);
        if self.shown {
            say(&format!("      {s}"));
        }
        self.tail.push(s.to_string());
        if self.tail.len() > 200 {
            self.tail.drain(..100);
        }
        self.tick();
    }
    fn note(&mut self, s: &str) {
        self.notes.push(s.to_string());
        self.ui.log(&format!("note: {s}"));
        if self.shown && !self.ui.verbose {
            // shown as it comes already in a live step: the note is repeated under the result
        }
    }
}

/// Append to a log file without failing (used after the terminal may be gone).
pub fn append(path: &Path, s: &str) {
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(f, "{s}");
    }
}
