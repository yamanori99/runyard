//! The checks of `doctor`, laid out: grouped by section, a runner whose checks all passed
//! folded into one line (unless --verbose), what to do on indented lines under a problem.

use super::Check;
use super::Level;
use crate::ui::Style;

impl Level {
    /// The word in `doctor --plain`: scripts read it.
    pub fn tag(self) -> &'static str {
        match self {
            Level::Ok => "OK",
            Level::Skip => "SKIP",
            Level::Unknown => "UNKNOWN",
            Level::Warn => "WARN",
            Level::Fail => "FAIL",
        }
    }
}

const SECTIONS: [&str; 5] = ["System", "Resources", "Network", "Time", "Runners"];

fn section_of(name: &str) -> (&'static str, String) {
    if let Some(i) = name.strip_prefix("runner ") {
        return ("Runners", i.to_string());
    }
    if let Some(h) = name.strip_prefix("network ") {
        return ("Network", h.to_string());
    }
    match name {
        "time" | "hardware clock" | "clock vs GitHub" | "clock timer" => ("Time", name.to_string()),
        "disk" | "memory" | "temperature" | "scratch" => ("Resources", name.to_string()),
        n if n.starts_with("admin home") => ("Resources", n.to_string()),
        "network" => ("Network", "network".to_string()),
        "package" | "seats held" | "seats" | "instances" | "maintenance" => {
            ("Runners", name.to_string())
        }
        n => ("System", n.to_string()),
    }
}

fn mark(st: Style, l: Level) -> String {
    let (u, a) = match l {
        Level::Ok => ("✓", "ok"),
        Level::Warn => ("!", "!!"),
        Level::Fail => ("✗", "XX"),
        Level::Unknown => ("?", "??"),
        Level::Skip => ("-", "--"),
    };
    let m = if st.unicode { u } else { a };
    match l {
        Level::Ok => st.green(m),
        Level::Warn | Level::Unknown => st.yellow(m),
        Level::Fail => st.red(m),
        Level::Skip => st.dim(m),
    }
}

/// The lines of `status --all`: the names form a column, and a long line goes on under its
/// detail (`width` 0: it is not broken).
pub(super) fn hosts(hosts: &[Check], st: Style, width: usize) -> Vec<String> {
    let name = hosts
        .iter()
        .map(|h| h.name.chars().count())
        .max()
        .unwrap_or(0);
    let mut out = vec![];
    for h in hosts {
        let m = mark(st, h.level);
        // the ASCII marks are two characters wide, the others one
        let start = if st.unicode { 1 } else { 2 } + 1 + name + 2;
        let details = if width > 0 {
            crate::ui::wrap(&h.detail, width.saturating_sub(start))
        } else {
            vec![h.detail.clone()]
        };
        for (i, d) in details.iter().enumerate() {
            out.push(if i == 0 {
                format!("{m} {:<name$}  {d}", h.name)
            } else {
                format!("{}{d}", " ".repeat(start))
            });
        }
    }
    out
}

/// Split at the first "; " that is not inside parentheses: a detail's parts go on lines of their
/// own, a parenthesized remark stays whole.
pub(super) fn top_level_split(s: &str) -> Option<(&str, &str)> {
    let mut depth = 0i32;
    for (i, ch) in s.char_indices() {
        match ch {
            '(' => depth += 1,
            ')' => depth -= 1,
            ';' if depth <= 0 && s[i..].starts_with("; ") => {
                return Some((&s[..i], &s[i + 2..]));
            }
            _ => {}
        }
    }
    None
}

/// One line for a runner whose checks all passed: its name on GitHub, whether its repository is
/// private, and what its service is doing.
fn runner_summary(label: &str, group: &[&Check]) -> String {
    let mut parts = vec![];
    let registered = group
        .iter()
        .find_map(|c| c.detail.strip_prefix("registered to "))
        .and_then(|d| d.split_once(" as "));
    // the repository the runner is registered to, when the label does not say it
    if let Some((to, _)) = registered
        && !label.starts_with(to)
    {
        parts.push(to.to_string());
    }
    if let Some((_, as_name)) = registered {
        parts.push(format!("on GitHub as {as_name}"));
    }
    if group.iter().any(|c| c.detail.ends_with(" is not public")) {
        parts.push("private".to_string());
    }
    let svc = group.iter().find_map(|c| {
        if c.detail.contains("waiting for one of this host's seats") {
            Some("waiting for a seat (offline on purpose)".to_string())
        } else {
            c.detail
                .split_once(" active (")
                .map(|(_, after)| format!("service active ({after}"))
        }
    });
    parts.push(svc.unwrap_or_else(|| "ok".to_string()));
    parts.join(", ")
}

/// (section, label, level, detail) per line.
pub(super) fn rows_of(
    checks: &[&Check],
    verbose: bool,
) -> Vec<(&'static str, String, Level, String)> {
    let mut rows = vec![];
    let mut rest = checks;
    while let Some(first) = rest.first() {
        let (sec, label) = section_of(&first.name);
        // A runner's checks share one name: all well, they collapse to one line.
        // (the checks about all runners, "runner version" and the like, keep their own detail)
        if first.name.starts_with("runner ")
            && !["runner version", "runner update timer"].contains(&first.name.as_str())
            && !verbose
        {
            let n = rest.iter().take_while(|c| c.name == first.name).count();
            let (group, tail) = rest.split_at(n);
            rest = tail;
            if group.iter().all(|c| c.level == Level::Ok) {
                rows.push((sec, label.clone(), Level::Ok, runner_summary(&label, group)));
            } else {
                for c in group.iter().filter(|c| c.level != Level::Ok) {
                    rows.push((sec, label.clone(), c.level, c.detail.clone()));
                }
            }
            continue;
        }
        rows.push((sec, label, first.level, first.detail.clone()));
        rest = rest.get(1..).unwrap_or_default();
    }
    rows
}

/// The lines of the checks (each to be written as it is: wrapped here, at `width`; 0 is not).
pub(super) fn lay_out(checks: &[&Check], st: Style, width: usize, verbose: bool) -> Vec<String> {
    let mut out = vec![];
    let rows = rows_of(checks, verbose);
    let col = rows
        .iter()
        .map(|r| r.1.chars().count())
        .max()
        .unwrap_or(0)
        .min(26);
    let indent = 2 + if st.unicode { 1 } else { 2 } + 1 + col + 2;
    let room = if width == 0 {
        usize::MAX
    } else {
        width.saturating_sub(indent)
    };
    let wrap = |t: &str| -> Vec<String> {
        if room == usize::MAX {
            vec![t.to_string()]
        } else {
            crate::ui::wrap(t, room)
        }
    };
    for sec in SECTIONS {
        let in_sec: Vec<_> = rows.iter().filter(|r| r.0 == sec).collect();
        if in_sec.is_empty() {
            continue;
        }
        out.push(String::new());
        out.push(st.bold(sec));
        for (_, label, level, detail) in in_sec {
            let (first, rest) = if *level == Level::Ok {
                (detail.as_str(), None)
            } else {
                match top_level_split(detail) {
                    Some((a, b)) => (a, Some(b)),
                    None => (detail.as_str(), None),
                }
            };
            let paint = |t: &str| {
                if *level == Level::Ok {
                    st.dim(t)
                } else {
                    t.to_string()
                }
            };
            let mut lines = wrap(first).into_iter();
            if label.chars().count() > col {
                // a name longer than the column: the text starts on the next line
                out.push(format!("  {} {}", mark(st, *level), label));
            } else {
                let head = lines.next().unwrap_or_default();
                out.push(format!(
                    "  {} {:<col$}  {}",
                    mark(st, *level),
                    label,
                    paint(&head),
                ));
            }
            for l in lines {
                out.push(format!("{:indent$}{}", "", paint(&l)));
            }
            let mut rest = rest;
            while let Some(r) = rest {
                let (part, more) = match top_level_split(r) {
                    Some((a, b)) => (a, Some(b)),
                    None => (r, None),
                };
                for l in wrap(part) {
                    out.push(format!("{:indent$}{}", "", st.dim(&l)));
                }
                rest = more;
            }
        }
    }
    out
}

/// "40 ok, 1 warning, 0 failures" (and the undetermined ones, if any).
pub fn counts(checks: &[Check]) -> String {
    let n = |l: Level| checks.iter().filter(|x| x.level == l).count();
    let mut parts = vec![
        format!("{} ok", n(Level::Ok)),
        super::count(n(Level::Warn), "warning", "warnings"),
        super::count(n(Level::Fail), "failure", "failures"),
    ];
    if n(Level::Unknown) > 0 {
        parts.push(format!("{} undetermined", n(Level::Unknown)));
    }
    parts.join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn c(level: Level, name: &str, detail: &str) -> Check {
        Check {
            level,
            name: name.into(),
            detail: detail.into(),
        }
    }

    #[test]
    fn a_healthy_runner_is_one_line_with_its_github_name_visibility_and_service() {
        let n = "runner o/r #1";
        let checks = [
            c(Level::Ok, "package", "x.tar.gz in /opt/runyard/dist"),
            c(Level::Ok, n, "registered to o/r as h-1"),
            c(
                Level::Ok,
                n,
                "service runyard-runner@o.r.1.service active (running)",
            ),
            c(Level::Ok, n, "o/r is not public"),
            c(Level::Ok, n, "cleanup hooks configured in .env"),
            c(Level::Ok, "runner o/r #2", "registered to o/r as h-2"),
            c(
                Level::Ok,
                "runner o/r #2",
                "service u is inactive (dead): on standby, offline on purpose, waiting for one of this host's seats (...)",
            ),
        ];
        let refs: Vec<&Check> = checks.iter().collect();
        let rows = rows_of(&refs, false);
        let lines: Vec<String> = rows.iter().map(|r| format!("{}: {}", r.1, r.3)).collect();
        assert_eq!(
            lines,
            [
                "package: x.tar.gz in /opt/runyard/dist",
                "o/r #1: on GitHub as h-1, private, service active (running)",
                "o/r #2: on GitHub as h-2, waiting for a seat (offline on purpose)",
            ]
        );
    }

    #[test]
    fn a_remark_in_parentheses_is_not_split_into_lines() {
        assert_eq!(
            top_level_split("a (b; c); d; e"),
            Some(("a (b; c)", "d; e"))
        );
        assert_eq!(top_level_split("a (b; c)"), None);
    }
}
