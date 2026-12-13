//! Terminal styling: colors and Unicode marks when they will render, plain text otherwise.
//! Colors only on a terminal, never with NO_COLOR set or TERM=dumb. Unicode marks only in a
//! UTF-8 locale and not on the bare Linux console.

/// What a piece of output means, and so its color: one rule for every command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    /// Normal and needs nothing, also when it is waiting on purpose (a runner waiting for a
    /// seat): no color.
    Plain,
    /// Background detail (a past job that succeeded, a removed instance): dim.
    Quiet,
    /// Working: a service that runs, a job in progress: green.
    Working,
    /// Not a fault, but worth a look or an action (a runner not running, a failed job, an
    /// update in progress): yellow.
    Attention,
    /// Broken: a service that should run and does not, a frozen runner: red.
    Fault,
}

/// The width of the terminal on stdout (as clap finds it for `--help`), else `COLUMNS`, else 100;
/// never below 60.
pub fn columns() -> usize {
    let n = terminal_size::terminal_size_of(std::io::stdout())
        .map(|(w, _)| usize::from(w.0))
        .or_else(|| std::env::var("COLUMNS").ok()?.trim().parse().ok())
        .unwrap_or(100);
    n.max(60)
}

/// A path as a person types it: ~/... under the home directory.
pub fn tilde(p: &std::path::Path) -> String {
    match std::env::var_os("HOME").map(std::path::PathBuf::from) {
        Some(h) if !h.as_os_str().is_empty() => match p.strip_prefix(&h) {
            Ok(rest) => format!("~/{}", rest.display()),
            Err(_) => p.display().to_string(),
        },
        _ => p.display().to_string(),
    }
}

/// `text` broken at spaces into lines of at most `width` columns.
pub fn wrap(text: &str, width: usize) -> Vec<String> {
    textwrap::wrap(text, width.max(20))
        .into_iter()
        .map(|l| l.into_owned())
        .collect()
}

#[derive(Debug, Clone, Copy)]
pub struct Style {
    pub color: bool,
    pub unicode: bool,
}

impl Style {
    pub fn detect() -> Style {
        let tty = std::io::IsTerminal::is_terminal(&std::io::stdout());
        let term = std::env::var("TERM").unwrap_or_default();
        let color =
            tty && std::env::var_os("NO_COLOR").is_none() && term != "dumb" && !term.is_empty();
        let locale = ["LC_ALL", "LC_CTYPE", "LANG"]
            .iter()
            .find_map(|k| std::env::var(k).ok().filter(|v| !v.is_empty()))
            .unwrap_or_default()
            .to_ascii_lowercase();
        let unicode = (locale.contains("utf-8") || locale.contains("utf8")) && term != "linux";
        Style { color, unicode }
    }

    pub fn paint(&self, code: &str, s: &str) -> String {
        if self.color {
            format!("\x1b[{code}m{s}\x1b[0m")
        } else {
            s.to_string()
        }
    }
    pub fn tone(&self, t: Tone, s: &str) -> String {
        match t {
            Tone::Plain => s.to_string(),
            Tone::Quiet => self.dim(s),
            Tone::Working => self.green(s),
            Tone::Attention => self.yellow(s),
            Tone::Fault => self.red(s),
        }
    }
    pub fn bold(&self, s: &str) -> String {
        self.paint("1", s)
    }
    pub fn dim(&self, s: &str) -> String {
        self.paint("2", s)
    }
    pub fn green(&self, s: &str) -> String {
        self.paint("32", s)
    }
    pub fn yellow(&self, s: &str) -> String {
        self.paint("33", s)
    }
    pub fn red(&self, s: &str) -> String {
        self.paint("31", s)
    }
    pub fn sep(&self) -> &'static str {
        if self.unicode { " · " } else { " | " }
    }
    /// "  ✓ text" (or "  ok text").
    pub fn ok(&self, s: &str) {
        println!(
            "  {} {s}",
            self.green(if self.unicode { "✓" } else { "ok" })
        );
    }
    /// "  ! text": not a failure, but worth acting on.
    pub fn warn(&self, s: &str) {
        println!("  {} {s}", self.yellow("!"));
    }
    /// "  ✗ text" (or "  XX text").
    pub fn fail(&self, s: &str) {
        println!("  {} {s}", self.red(if self.unicode { "✗" } else { "XX" }));
    }
    pub fn header(&self, host: &str, what: &str) {
        println!();
        println!(
            "{}",
            self.bold(&format!("{host}{}runyard {what}", self.sep()))
        );
    }
}
