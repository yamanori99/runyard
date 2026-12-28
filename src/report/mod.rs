//! What a command tells the person, as events, and the one place that decides how they look.
//!
//! A command does not print: it sends events (a heading, a setting, something already as
//! declared, a planned step, a check that passed, a note, the verdict) to a [`Report`]. The
//! report keeps the events of the current section and lays them out when the section ends:
//! things that are alike are said once ("✓ 3 repositories, 4 runners each"), a line to paste is
//! shown once for all the repositories that need it, numbers agree with their nouns, and long
//! lines are wrapped on a terminal. `--verbose` shows every event as it is.
//!
//! The same events can be written as JSON lines (one object a line): that is how a host tells
//! this machine what a sync does there, and [`Relay`] lays them out here like this machine's own.
//! A line that is not an event (a host of before, a password prompt) is shown as it is.

mod checks;

use crate::ui::Style;
use serde::{Deserialize, Serialize};
use std::io::Write;

pub use checks::counts;

/// How a check of `doctor` came out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Level {
    Ok,
    Skip,
    Unknown,
    Warn,
    Fail,
}

/// One check of `doctor`: what it looked at (its name says its section: "runner o/r #1",
/// "network github.com", "disk") and what it found.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Check {
    pub level: Level,
    pub name: String,
    pub detail: String,
}

/// "1 change", "3 changes".
pub fn count(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// Something already as declared. Alike ones are said once.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum Same {
    /// A repository has its runners: "#1..4".
    Runners { repo: String, count: u32 },
    /// A repository's variable is set as it should be.
    Variable { repo: String, name: String },
}

/// One setting that differs from runyard's default.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Setting {
    pub key: String,
    pub value: String,
    pub default: String,
    /// Where the declaration sets it: [defaults.config], [hosts.<name>] channel, ...
    pub origin: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "kebab-case")]
pub enum Event {
    /// A section: a host and its version, "GitHub", or the command itself.
    Heading {
        title: String,
        detail: Option<String>,
    },
    /// The settings that differ from runyard's defaults (said every time, in one line).
    Settings {
        settings: Vec<Setting>,
    },
    Same(Same),
    /// A planned change: its verb (add, remove, update, set, ...) and what it is.
    Plan {
        verb: String,
        text: String,
    },
    Ok {
        text: String,
    },
    Warn {
        text: String,
    },
    Fail {
        text: String,
    },
    /// Something to do about `about` (a repository): alike notes are said once, for all of
    /// them, and the line to paste, if any, once.
    Note {
        about: String,
        text: String,
        paste: Option<String>,
    },
    /// A line shown only with --verbose (each check of a build, a path, ...).
    Detail {
        text: String,
    },
    /// A quiet line (dimmed): what was left alone, and why.
    Aside {
        text: String,
    },
    /// A step begins (shown with --verbose; its end is an Ok or a Fail).
    Step {
        text: String,
    },
    /// A line a step's program wrote itself: shown with --verbose, or when its section failed.
    Output {
        text: String,
    },
    /// A line of what `status` shows (a measure, a setting, a list's item).
    Fact {
        text: String,
    },
    /// The runners of `status`: a table, aligned and coloured by what its cells say.
    Table {
        head: Vec<String>,
        rows: Vec<Vec<String>>,
    },
    /// The hosts of `status --all`, one line each: how it is, its name, what there is to say.
    Hosts {
        hosts: Vec<Check>,
    },
    /// A check of `doctor`. The checks of a section are laid out together, by their section.
    Check(Check),
    /// The last line: whether things are as declared, and what to do if not.
    Verdict {
        ok: bool,
        text: String,
        next: Option<String>,
    },
}

/// How the events are written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Form {
    /// For a person: grouped, coloured and wrapped as the style says.
    Human { verbose: bool },
    /// One JSON object a line, as it is: how a host tells the machine that runs sync.
    Json,
}

pub struct Report<'a> {
    form: Form,
    st: Style,
    width: usize,
    out: Box<dyn Write + 'a>,
    held: Vec<Event>,
    /// A section was written: the next heading has a blank line before it.
    started: bool,
    /// Lines end in CR LF: `ssh -t` holds the terminal raw, where a bare LF only moves down.
    crlf: bool,
}

impl<'a> Report<'a> {
    /// To stdout as JSON lines.
    pub fn json_stdout() -> Report<'static> {
        Report::new(
            Form::Json,
            Style {
                color: false,
                unicode: false,
            },
            0,
            Box::new(std::io::stdout()),
        )
    }

    /// To stdout, for a person, as this terminal allows.
    pub fn stdout(verbose: bool) -> Report<'static> {
        let st = Style::detect();
        let tty = std::io::IsTerminal::is_terminal(&std::io::stdout());
        Report::new(
            Form::Human { verbose },
            st,
            if tty { crate::ui::columns() } else { 0 },
            Box::new(std::io::stdout()),
        )
    }

    /// `width` 0: no wrapping.
    pub fn new(form: Form, st: Style, width: usize, out: Box<dyn Write + 'a>) -> Report<'a> {
        Report {
            form,
            st,
            width,
            out,
            held: vec![],
            started: false,
            crlf: false,
        }
    }

    pub fn verbose(&self) -> bool {
        matches!(self.form, Form::Human { verbose: true })
    }

    pub fn emit(&mut self, e: Event) {
        match self.form {
            Form::Json => {
                if let Ok(line) = serde_json::to_string(&e) {
                    let _ = writeln!(self.out, "{line}");
                    let _ = self.out.flush();
                }
            }
            Form::Human { .. } => {
                let starts = matches!(e, Event::Heading { .. } | Event::Verdict { .. });
                if starts {
                    self.flush();
                }
                self.held.push(e);
                if starts {
                    self.flush();
                }
            }
        }
    }

    pub fn heading(&mut self, title: &str, detail: Option<&str>) {
        self.emit(Event::Heading {
            title: title.into(),
            detail: detail.map(str::to_string),
        });
    }
    pub fn ok(&mut self, text: &str) {
        self.emit(Event::Ok { text: text.into() });
    }
    pub fn warn(&mut self, text: &str) {
        self.emit(Event::Warn { text: text.into() });
    }
    pub fn fail(&mut self, text: &str) {
        self.emit(Event::Fail { text: text.into() });
    }
    pub fn plan(&mut self, verb: &str, text: &str) {
        self.emit(Event::Plan {
            verb: verb.into(),
            text: text.into(),
        });
    }
    pub fn detail(&mut self, text: &str) {
        self.emit(Event::Detail { text: text.into() });
    }
    pub fn aside(&mut self, text: &str) {
        self.emit(Event::Aside { text: text.into() });
    }
    pub fn same(&mut self, s: Same) {
        self.emit(Event::Same(s));
    }
    pub fn note(&mut self, about: &str, text: &str, paste: Option<&str>) {
        self.emit(Event::Note {
            about: about.into(),
            text: text.into(),
            paste: paste.map(str::to_string),
        });
    }
    /// The last line; the exit code that goes with it (0 for ok).
    pub fn verdict(&mut self, ok: bool, text: &str, next: Option<&str>) -> i32 {
        self.emit(Event::Verdict {
            ok,
            text: text.into(),
            next: next.map(str::to_string),
        });
        i32::from(!ok)
    }

    /// Write what is held, laid out. Before anything else writes to the terminal (a question,
    /// a remote command's own output), so that the order stays.
    pub fn flush(&mut self) {
        let held = std::mem::take(&mut self.held);
        if held.is_empty() {
            return;
        }
        let text = self.lay_out(&held);
        let _ = self.out.write_all(&self.ends(text.as_bytes()));
        let _ = self.out.flush();
    }

    fn lay_out(&mut self, events: &[Event]) -> String {
        let verbose = self.verbose();
        let st = self.st;
        let mut lines: Vec<String> = vec![];
        // the alike things of this section, said once where the first of them was
        let runners: Vec<(&str, u32)> = events
            .iter()
            .filter_map(|e| match e {
                Event::Same(Same::Runners { repo, count }) => Some((repo.as_str(), *count)),
                _ => None,
            })
            .collect();
        let first = runners.first().map(|(_, c)| *c);
        let one_count = runners.len() > 1 && runners.iter().all(|(_, c)| Some(*c) == first);
        let mut said_runners = false;
        let mut said_vars: Vec<&str> = vec![];
        let mut said_notes: Vec<(&str, &Option<String>)> = vec![];
        let mut said_checks = false;
        // a program's own lines are kept out of the way unless something failed
        let failed = events.iter().any(|e| matches!(e, Event::Fail { .. }));
        // a step's lines go under the line that says how it ended
        let mut output: Vec<String> = vec![];
        for e in events {
            if !matches!(e, Event::Output { .. }) && !matches!(e, Event::Step { .. }) {
                let ends = matches!(e, Event::Ok { .. } | Event::Fail { .. });
                if !ends {
                    lines.append(&mut output);
                }
            }
            match e {
                Event::Heading { title, detail } => {
                    if self.started {
                        lines.push(String::new());
                    }
                    self.started = true;
                    // the title in bold, what it is about two spaces after it in plain type
                    lines.push(match detail {
                        Some(d) => format!("{}  {d}", st.bold(title)),
                        None => st.bold(title),
                    });
                }
                Event::Settings { settings } if verbose => {
                    if settings.is_empty() {
                        lines.push(format!("  {}", st.dim("settings: all runyard's defaults")));
                    } else {
                        lines.push("  settings that differ from runyard's defaults:".into());
                        for s in settings {
                            lines.push(format!(
                                "    {} = {} (default {}; {})",
                                s.key, s.value, s.default, s.origin
                            ));
                        }
                    }
                }
                Event::Settings { settings } => {
                    if !settings.is_empty() {
                        lines.push(format!(
                            "  settings: {}",
                            settings
                                .iter()
                                .map(|s| format!("{}={}", s.key, s.value))
                                .collect::<Vec<_>>()
                                .join(", ")
                        ));
                    }
                }
                Event::Same(Same::Runners { repo, count }) => {
                    if !verbose && one_count {
                        if !said_runners {
                            said_runners = true;
                            lines.push(mark_ok(
                                st,
                                &format!(
                                    "{} repositories, {} each",
                                    runners.len(),
                                    count_runners(*count)
                                ),
                            ));
                        }
                    } else {
                        lines.push(mark_ok(
                            st,
                            &format!("{repo}: {} {}", count_runners(*count), range(*count)),
                        ));
                    }
                }
                Event::Same(Same::Variable { repo, name }) => {
                    if verbose {
                        lines.push(mark_ok(st, &format!("{repo}: {name} is set")));
                    } else if !said_vars.contains(&name.as_str()) {
                        said_vars.push(name);
                        let n = events
                            .iter()
                            .filter(|x| {
                                matches!(x, Event::Same(Same::Variable { name: m, .. }) if m == name)
                            })
                            .count();
                        lines.push(mark_ok(
                            st,
                            &format!("{name} set in {}", count(n, "repository", "repositories")),
                        ));
                    }
                }
                Event::Plan { verb, text } => {
                    lines.push(format!("  {verb:<7} {text}"));
                }
                Event::Ok { text } => {
                    lines.push(mark_ok(st, text));
                    lines.append(&mut output);
                }
                Event::Warn { text } => lines.push(format!("  {} {text}", st.yellow("!"))),
                Event::Fail { text } => {
                    lines.push(format!(
                        "  {} {text}",
                        st.red(if st.unicode { "✗" } else { "XX" })
                    ));
                    lines.append(&mut output);
                }
                Event::Note { text, paste, .. } => {
                    if said_notes.contains(&(text.as_str(), paste)) {
                        continue;
                    }
                    said_notes.push((text, paste));
                    let about: Vec<&str> = events
                        .iter()
                        .filter_map(|x| match x {
                            Event::Note {
                                about,
                                text: t,
                                paste: p,
                            } if t == text && p == paste => Some(about.as_str()),
                            _ => None,
                        })
                        .collect();
                    lines.push(format!("  {:<7} {}: {text}", "note", about.join(", ")));
                    if let Some(p) = paste {
                        // never wrapped: it is pasted as it is
                        lines.push(format!("\u{0}{:<10}{p}", ""));
                    }
                }
                Event::Detail { text } => {
                    if verbose {
                        lines.push(format!("  {}", st.dim(text)));
                    }
                }
                Event::Aside { text } => lines.push(format!("  {}", st.dim(text))),
                Event::Step { text } => {
                    if verbose {
                        lines.push(format!("  {}", st.dim(&format!("... {text}"))));
                    }
                }
                Event::Output { text } => {
                    if verbose || failed {
                        // as the program wrote it: not wrapped again
                        output.push(format!("\u{0}      {}", st.dim(text)));
                    }
                }
                Event::Fact { text } => {
                    lines.push(if text.is_empty() {
                        String::new()
                    } else {
                        format!("  {text}")
                    });
                }
                Event::Table { head, rows } => {
                    lines.push(String::new());
                    lines.extend(
                        crate::cli::status::table_lines(
                            head,
                            rows,
                            st,
                            self.width.saturating_sub(2),
                        )
                        .into_iter()
                        .map(|l| format!("\u{0}  {l}")),
                    );
                }
                Event::Hosts { hosts } => {
                    // wrapped already, by the column the details start at
                    lines.extend(
                        checks::hosts(hosts, st, self.width)
                            .into_iter()
                            .map(|l| format!("\u{0}{l}")),
                    );
                }
                Event::Check(_) => {
                    if !said_checks {
                        said_checks = true;
                        let all: Vec<&Check> = events
                            .iter()
                            .filter_map(|x| match x {
                                Event::Check(c) => Some(c),
                                _ => None,
                            })
                            .collect();
                        // wrapped already, by the column the details start at
                        lines.extend(
                            checks::lay_out(&all, st, self.width, verbose)
                                .into_iter()
                                .map(|l| format!("\u{0}{l}")),
                        );
                    }
                }
                Event::Verdict { ok, text, next } => {
                    // ✓ and ✗ always: the last line is read alone, also in a log
                    lines.push(String::new());
                    lines.push(match (ok, next) {
                        (true, _) => st.green(&format!("✓ {text}")),
                        (false, Some(n)) => st.red(&format!("✗ {text}. Next: {n}")),
                        (false, None) => st.red(&format!("✗ {text}")),
                    });
                }
            }
        }
        lines.append(&mut output);
        let mut text = String::new();
        for l in lines {
            if let Some(raw) = l.strip_prefix('\u{0}') {
                text.push_str(raw);
                text.push('\n');
            } else {
                for w in wrap(&l, self.width) {
                    text.push_str(&w);
                    text.push('\n');
                }
            }
        }
        text
    }
}

/// A host's output as it comes (bytes, in pieces): its event lines go to the report, which lays
/// them out as it does this machine's own; anything else is written as it is, at once (a prompt
/// has no newline yet). A section ends, and is shown, when a step ends or something is said.
#[derive(Default)]
pub struct Relay {
    rest: Vec<u8>,
    /// What is relayed comes from `ssh -t`, which holds the terminal raw (no CR at a LF).
    raw_terminal: bool,
}

impl Relay {
    /// For the output of `ssh -t`: it holds your terminal raw when its input is one.
    pub fn over_ssh() -> Relay {
        Relay {
            raw_terminal: std::io::IsTerminal::is_terminal(&std::io::stdin()),
            ..Relay::default()
        }
    }

    pub fn feed(&mut self, rp: &mut Report, bytes: &[u8]) {
        // ssh -t holds your terminal raw while it runs
        rp.crlf = self.raw_terminal;
        self.rest.extend_from_slice(bytes);
        while let Some(i) = self.rest.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = self.rest.drain(..=i).collect();
            self.line(rp, &line);
        }
        // a part of a line that is not an event: a prompt that waits for an answer
        if !self.rest.is_empty() && !self.rest.starts_with(b"{") {
            let part = std::mem::take(&mut self.rest);
            rp.flush();
            rp.raw(&part);
        }
    }

    /// The end of the output: what is left, and the last section.
    pub fn end(&mut self, rp: &mut Report) {
        let rest = std::mem::take(&mut self.rest);
        if !rest.is_empty() {
            self.line(rp, &rest);
        }
        rp.flush();
        rp.crlf = false;
    }

    fn line(&mut self, rp: &mut Report, line: &[u8]) {
        let text = String::from_utf8_lossy(line);
        let text = text.trim_end_matches(['\n', '\r']);
        match serde_json::from_str::<Event>(text) {
            Ok(e) => {
                // the checks of doctor are laid out together, at the verdict
                let ends = !matches!(
                    e,
                    Event::Output { .. } | Event::Step { .. } | Event::Check(_)
                );
                rp.emit(e);
                if ends {
                    rp.flush();
                }
            }
            Err(_) => {
                rp.flush();
                rp.raw(format!("{text}\n").as_bytes());
            }
        }
    }
}

impl Report<'_> {
    /// `bytes` with each bare LF made CR LF while [`Report::crlf`] holds.
    fn ends(&self, bytes: &[u8]) -> Vec<u8> {
        if !self.crlf {
            return bytes.to_vec();
        }
        let mut v = Vec::with_capacity(bytes.len() + 8);
        let mut prev = 0u8;
        for &b in bytes {
            if b == b'\n' && prev != b'\r' {
                v.push(b'\r');
            }
            v.push(b);
            prev = b;
        }
        v
    }

    /// Bytes written as they are (after what is held).
    pub fn raw(&mut self, bytes: &[u8]) {
        let bytes = self.ends(bytes);
        let _ = self.out.write_all(&bytes);
        let _ = self.out.flush();
    }
}

impl Drop for Report<'_> {
    fn drop(&mut self) {
        self.flush();
    }
}

fn mark_ok(st: Style, text: &str) -> String {
    format!("  {} {text}", st.green(if st.unicode { "✓" } else { "ok" }))
}

fn count_runners(n: u32) -> String {
    count(n as usize, "runner", "runners")
}

fn range(n: u32) -> String {
    match n {
        0 => "(none)".into(),
        1 => "#1".into(),
        _ => format!("#1..{n}"),
    }
}

/// A line wrapped at `width` (0: as it is), the rest indented two more than its start.
fn wrap(line: &str, width: usize) -> Vec<String> {
    if width == 0 || textwrap::core::display_width(line) <= width {
        return vec![line.to_string()];
    }
    let indent = " ".repeat(line.len() - line.trim_start().len());
    let more = format!("{indent}  ");
    let o = textwrap::Options::new(width)
        .initial_indent(&indent)
        .subsequent_indent(&more);
    textwrap::wrap(line.trim_start(), o)
        .into_iter()
        .map(|l| l.into_owned())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The events laid out as a person sees them, without colours, on a terminal `width` wide.
    pub fn shown(events: &[Event], verbose: bool, width: usize) -> String {
        let mut buf: Vec<u8> = vec![];
        {
            let mut r = Report::new(
                Form::Human { verbose },
                Style {
                    color: false,
                    unicode: true,
                },
                width,
                Box::new(&mut buf),
            );
            for e in events {
                r.emit(e.clone());
            }
        }
        String::from_utf8(buf).unwrap()
    }

    fn plan_of_one_host() -> Vec<Event> {
        let repos = ["acme/alpha", "acme/beta", "acme/gamma"];
        let mut v = vec![Event::Heading {
            title: "sync".into(),
            detail: Some("~/.config/runyard/fleet.toml".into()),
        }];
        v.push(Event::Warn {
            text: "rename it: git mv fleet.toml runyard.toml, commit, push (fleet.toml is read until 0.23)".into(),
        });
        v.push(Event::Heading {
            title: "host-a".into(),
            detail: Some("0.22.0-DEV.7 (483e2cd)".into()),
        });
        v.push(Event::Settings {
            settings: vec![
                Setting {
                    key: "labels".into(),
                    value: "lab".into(),
                    default: "runyard".into(),
                    origin: "[defaults.config]".into(),
                },
                Setting {
                    key: "channel".into(),
                    value: "dev".into(),
                    default: "release".into(),
                    origin: "[hosts.host-a] channel".into(),
                },
            ],
        });
        for r in repos {
            v.push(Event::Same(Same::Runners {
                repo: r.into(),
                count: 4,
            }));
        }
        v.push(Event::Plan {
            verb: "update".into(),
            text: "0.22.0-DEV.7 (483e2cd) -> 0.22.0-DEV.10 (e574e50) (after the running jobs)"
                .into(),
        });
        v.push(Event::Heading {
            title: "GitHub".into(),
            detail: None,
        });
        for r in repos {
            v.push(Event::Same(Same::Variable {
                repo: r.into(),
                name: "CI_RUNS_ON".into(),
            }));
        }
        for r in repos {
            v.push(Event::Note {
                about: r.into(),
                text: "no keep-private badge in the README (its jobs warn until it has one); paste:"
                    .into(),
                paste: Some("[![runyard: keep private](https://img.shields.io/badge/runyard-%F0%9F%94%92%20keep%20private-red?style=flat)](https://example.com/#keep)".into()),
            });
        }
        v
    }

    #[test]
    fn alike_things_are_said_once() {
        insta::assert_snapshot!(shown(&plan_of_one_host(), false, 100));
    }

    #[test]
    fn verbose_says_each_thing() {
        insta::assert_snapshot!(shown(&plan_of_one_host(), true, 0));
    }

    #[test]
    fn repositories_with_different_counts_are_listed() {
        let e = vec![
            Event::Same(Same::Runners {
                repo: "acme/a".into(),
                count: 1,
            }),
            Event::Same(Same::Runners {
                repo: "acme/b".into(),
                count: 2,
            }),
        ];
        assert_eq!(
            shown(&e, false, 0),
            "  ✓ acme/a: 1 runner #1\n  ✓ acme/b: 2 runners #1..2\n"
        );
    }

    #[test]
    fn the_verdict_is_the_last_line_and_gives_the_exit_code() {
        let mut buf: Vec<u8> = vec![];
        let code = {
            let mut r = Report::new(
                Form::Human { verbose: false },
                Style {
                    color: false,
                    unicode: false,
                },
                0,
                Box::new(&mut buf),
            );
            r.ok("done");
            r.verdict(false, "not as declared: host-a", Some("runyard sync"))
        };
        assert_eq!(code, 1);
        assert_eq!(
            String::from_utf8(buf).unwrap(),
            "  ok done\n\n✗ not as declared: host-a. Next: runyard sync\n"
        );
    }

    #[test]
    fn events_go_as_json_lines_and_come_back() {
        let mut buf: Vec<u8> = vec![];
        {
            let mut r = Report::new(
                Form::Json,
                Style {
                    color: false,
                    unicode: true,
                },
                0,
                Box::new(&mut buf),
            );
            for e in plan_of_one_host() {
                r.emit(e);
            }
        }
        let back: Vec<Event> = String::from_utf8(buf)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(back, plan_of_one_host());
    }

    #[test]
    fn a_hosts_events_are_laid_out_here_and_its_text_shown_as_it_is() {
        let mut buf: Vec<u8> = vec![];
        {
            let mut r = Report::new(
                Form::Human { verbose: false },
                Style {
                    color: false,
                    unicode: true,
                },
                0,
                Box::new(&mut buf),
            );
            let mut relay = Relay::default();
            // a prompt (no newline yet), then events in pieces, as over ssh -t (CR LF)
            for piece in [
                "[sudo] password for hostadmin: ".as_bytes(),
                b"\r\nsync started on host-a (2 steps)\r\n{\"event\":\"step\",\"te",
                b"xt\":\"[1/2] config set a 1\"}\r\n{\"event\":\"output\",\"text\":\"set\"}\r\n",
                b"{\"event\":\"ok\",\"text\":\"config set a 1\"}\r\n",
                b"{\"event\":\"output\",\"text\":\"cannot register\"}\r\n",
                b"{\"event\":\"fail\",\"text\":\"add o/r\"}\r\n",
                b"{\"event\":\"detail\",\"text\":\"sync 1 step(s) failed\"}",
            ] {
                relay.feed(&mut r, piece);
            }
            relay.end(&mut r);
        }
        assert_eq!(
            String::from_utf8(buf).unwrap(),
            "[sudo] password for hostadmin: \nsync started on host-a (2 steps)\n  ✓ config set a 1\n  ✗ add o/r\n      cannot register\n"
        );
    }

    #[test]
    fn over_ssh_t_each_line_ends_in_cr_lf_for_the_raw_terminal() {
        let mut buf: Vec<u8> = vec![];
        {
            let mut r = Report::new(
                Form::Human { verbose: false },
                Style {
                    color: false,
                    unicode: true,
                },
                0,
                Box::new(&mut buf),
            );
            let mut relay = Relay {
                raw_terminal: true,
                ..Relay::default()
            };
            // the prompt, the CR LF after the password, then an event
            for piece in [
                "[sudo: authenticate] Password: ".as_bytes(),
                b"\r\n",
                b"{\"event\":\"ok\",\"text\":\"installed\"}\r\n",
            ] {
                relay.feed(&mut r, piece);
            }
            relay.end(&mut r);
            // after ssh: plain LF again
            r.raw(b"done\n");
        }
        assert_eq!(
            String::from_utf8(buf).unwrap(),
            "[sudo: authenticate] Password: \r\n  \u{2713} installed\r\ndone\n"
        );
    }

    #[test]
    fn a_hosts_checks_are_laid_out_here_as_the_hosts_own_doctor_would() {
        let c = |level, name: &str, detail: &str| Check {
            level,
            name: name.into(),
            detail: detail.into(),
        };
        let mut events = vec![Event::Heading {
            title: "host-a".into(),
            detail: Some("runyard doctor".into()),
        }];
        for x in [
            c(Level::Ok, "os", "Ubuntu 26.04.1 LTS"),
            c(
                Level::Warn,
                "link",
                "Wi-Fi (wlan0); a wired link is recommended",
            ),
            c(Level::Ok, "disk", "9.6 GiB free"),
            c(Level::Ok, "runner o/r #1", "registered to o/r as host-a-1"),
            c(Level::Ok, "runner o/r #1", "service u active (running)"),
            c(
                Level::Fail,
                "time",
                "clock not synchronized; the network may block NTP",
            ),
        ] {
            events.push(Event::Check(x));
        }
        events.push(Event::Verdict {
            ok: false,
            text: "4 ok, 1 warning, 1 failure".into(),
            next: None,
        });
        let here = tests::shown(&events, false, 0);
        let mut buf: Vec<u8> = vec![];
        {
            let mut r = Report::new(
                Form::Human { verbose: false },
                Style {
                    color: false,
                    unicode: true,
                },
                0,
                Box::new(&mut buf),
            );
            let mut relay = Relay::default();
            for e in &events {
                let line = format!("{}\r\n", serde_json::to_string(e).unwrap());
                relay.feed(&mut r, line.as_bytes());
            }
            relay.end(&mut r);
        }
        assert_eq!(String::from_utf8(buf).unwrap(), here);
        insta::assert_snapshot!(here);
    }

    #[test]
    fn numbers_agree_with_their_nouns() {
        assert_eq!(count(1, "change", "changes"), "1 change");
        assert_eq!(count(0, "change", "changes"), "0 changes");
        assert_eq!(count(3, "host", "hosts"), "3 hosts");
    }
}
