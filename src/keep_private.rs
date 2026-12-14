//! A repository that has had lab runners stays private, also after it stops using them: its run
//! logs name the hosts and their paths, and its workflows expect them. A host remembers every
//! repository it has served, so that doctor and sync can warn when one becomes public. And the
//! repository says so itself, with the keep-private badge in its README: sync suggests it in the
//! README's own badge style and tells the hosts which repositories lack it; their jobs then show
//! a warning.
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// The badge's image, without its style: "runyard CI" in white on black with a white padlock, "Do
/// not publish" in dark text on yellow, the colors of a caution sign (the text has a contrast of
/// 8.9:1 on the yellow, 18.9:1 on the black). Simple Icons has no padlock, so it is drawn here.
/// The label is a noun phrase, the CI that runyard runs, and the message an order to the reader:
/// "runyard | keep private" read as if runyard kept the repository so, and for-the-badge writes
/// all in capitals, so the case of a word cannot tell them apart.
const IMAGE: &str = "https://img.shields.io/badge/runyard%20CI-Do%20not%20publish-FFD500";
/// What follows the style in the image's query: the black label and the padlock (a white SVG).
const LOOK: &str = "labelColor=111111&logo=data%3Aimage%2Fsvg%2Bxml%3Bbase64%2CPHN2ZyB4bWxucz0iaHR0cDovL3d3dy53My5vcmcvMjAwMC9zdmciIHZpZXdCb3g9IjAgMCAyNCAyNCI%2BPHBhdGggZmlsbD0id2hpdGUiIGQ9Ik0xMiAxYTUgNSAwIDAgMC01IDV2NEg1djEzaDE0VjEwaC0yVjZhNSA1IDAgMCAwLTUtNXptLTMgOVY2YTMgMyAwIDAgMSA2IDB2NHoiLz48L3N2Zz4%3D";
/// The same for the style social, which draws on light gray in its own colors: a black padlock.
const LOOK_SOCIAL: &str = "logo=data%3Aimage%2Fsvg%2Bxml%3Bbase64%2CPHN2ZyB4bWxucz0iaHR0cDovL3d3dy53My5vcmcvMjAwMC9zdmciIHZpZXdCb3g9IjAgMCAyNCAyNCI%2BPHBhdGggZmlsbD0iYmxhY2siIGQ9Ik0xMiAxYTUgNSAwIDAgMC01IDV2NEg1djEzaDE0VjEwaC0yVjZhNSA1IDAgMCAwLTUtNXptLTMgOVY2YTMgMyAwIDAgMSA2IDB2NHoiLz48L3N2Zz4%3D";

fn look(style: &str) -> &'static str {
    if style == "social" { LOOK_SOCIAL } else { LOOK }
}
/// The badges of 0.22.0-DEV ("keep private", red with a padlock emoji, then black and yellow):
/// still counted as the badge.
#[cfg(test)]
const OLD_IMAGES: [&str; 2] = [
    "https://img.shields.io/badge/runyard-%F0%9F%94%92%20keep%20private-red",
    "https://img.shields.io/badge/runyard-keep%20private-FFD500",
];

/// The styles of shields.io.
pub const STYLES: [&str; 5] = ["flat", "flat-square", "plastic", "for-the-badge", "social"];

/// Where the badge links to: the README section that says why.
pub fn link() -> String {
    format!(
        "https://github.com/{}#keep-your-repositories-private",
        crate::builds::repo()
    )
}

/// The badge in Markdown, in a style of [`STYLES`].
pub fn markdown(style: &str) -> String {
    format!(
        "[![runyard CI: Do not publish]({IMAGE}?style={style}&{})]({})",
        look(style),
        link()
    )
}

/// Does the README carry the badge, in any style (or color)?
pub fn has(readme: &str) -> bool {
    readme
        .match_indices("img.shields.io/badge/runyard")
        .any(|(i, _)| {
            let rest = &readme[i..];
            let end = rest
                .find(|c: char| c.is_whitespace() || "\"')<>".contains(c))
                .unwrap_or(rest.len());
            let url = rest[..end].to_ascii_lowercase();
            (url.contains("keep") && url.contains("private"))
                || (url.contains("not") && url.contains("publish"))
        })
}

/// The style of the README's shields.io badges (the first one that names one), else flat.
pub fn style_of(readme: &str) -> &'static str {
    readme
        .match_indices("img.shields.io/")
        .find_map(|(i, _)| {
            let rest = &readme[i..];
            let end = rest
                .find(|c: char| c.is_whitespace() || "\"')<>".contains(c))
                .unwrap_or(rest.len());
            let query = rest[..end].split_once('?')?.1;
            let style = query
                .split(['&', ';'])
                .find_map(|kv| kv.strip_prefix("style="))?;
            STYLES.iter().copied().find(|s| *s == style)
        })
        .unwrap_or("flat")
}

/// The file on a host that lists the repositories (owner/repo, one a line) whose README lacks
/// the badge, as sync last found; readable by the job hooks.
pub fn file(conf: &Path) -> PathBuf {
    conf.with_file_name("unbadged")
}

pub fn read(conf: &Path) -> BTreeSet<String> {
    lines(&file(conf))
}

/// The file on a host that lists every repository (owner/repo, one a line) it has served.
pub fn served_file(var_lib: &Path) -> PathBuf {
    var_lib.join("served")
}

pub fn served(var_lib: &Path) -> BTreeSet<String> {
    lines(&served_file(var_lib))
}

/// Remember that this host serves `repo` (owner/repo).
pub fn remember(var_lib: &Path, repo: &str) -> Result<(), String> {
    let mut all = served(var_lib);
    if !all.insert(repo.to_ascii_lowercase()) {
        return Ok(());
    }
    write(&served_file(var_lib), &all)
}

fn lines(path: &Path) -> BTreeSet<String> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(|l| l.trim().to_ascii_lowercase())
        .filter(|l| !l.is_empty())
        .collect()
}

/// Write a list (readable by everyone: it names repositories, nothing secret).
pub fn write(path: &Path, all: &BTreeSet<String>) -> Result<(), String> {
    let text: String = all.iter().map(|r| format!("{r}\n")).collect();
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d).map_err(|e| format!("{}: {e}", d.display()))?;
    }
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, text)
        .and_then(|_| std::fs::rename(&tmp, path))
        .map_err(|e| format!("{}: {e}", path.display()))
}

/// What to do before a repository that has had lab runners is made public anyway.
pub const BEFORE_PUBLIC: &str = "keep it private; to make it public anyway, delete its workflow runs first (their logs name your hosts)";

/// What a job of such a repository shows (a warning; the job goes on).
pub fn warning() -> String {
    format!(
        "::warning title=runyard: keep this repository private::Its jobs run on self-hosted runners, so it is to stay private, also after it stops using them (its run logs name the hosts). Its README has no keep-private badge to say so; runyard sync shows the line to paste ({})",
        link()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_badge_is_found_in_any_style_and_form() {
        for s in STYLES {
            assert!(has(&markdown(s)), "{s}");
            assert_eq!(style_of(&format!("# x\n{}\n", markdown(s))), s);
        }
        let html = format!(
            r#"<a href="{}"><img src="{IMAGE}?style=flat-square"></a>"#,
            link()
        );
        assert!(has(&html));
        // the badges before it count as well
        for old in OLD_IMAGES {
            assert!(has(&format!(
                "[![runyard: keep private]({old}?style=flat)](x)"
            )));
        }
        assert!(!has(
            "[![CI](https://img.shields.io/badge/runyard-ok-blue)](x)"
        ));
        assert!(!has("keep it private, please"));
    }

    #[test]
    fn the_docs_show_the_badge_sync_suggests() {
        // README shows the default style; docs/sync.md shows every style
        let readme = include_str!("../README.md");
        assert!(readme.contains(&markdown("flat")));
        let sync = include_str!("../docs/sync.md");
        for st in STYLES {
            let image = format!("{IMAGE}?style={st}&{}", look(st));
            assert!(sync.contains(&image), "docs/sync.md lacks the {st} badge");
        }
        assert!(sync.contains(&markdown("flat")));
    }

    #[test]
    fn a_served_repository_is_remembered_once() {
        let d = std::env::temp_dir().join(format!("runyard-served-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        remember(&d, "Acme/X").unwrap();
        remember(&d, "acme/x").unwrap();
        remember(&d, "acme/y").unwrap();
        assert_eq!(
            served(&d).into_iter().collect::<Vec<_>>(),
            ["acme/x", "acme/y"]
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn the_style_follows_the_readmes_other_badges() {
        let r = "[![Release](https://img.shields.io/github/v/release/o/r?style=flat-square&color=blue)](x)";
        assert_eq!(style_of(r), "flat-square");
        assert_eq!(
            style_of("![a](https://img.shields.io/badge/a-b-c?logo=rust)"),
            "flat"
        );
        assert_eq!(style_of("no badges"), "flat");
        assert_eq!(
            style_of("![a](https://img.shields.io/badge/a-b-c?style=unknown)"),
            "flat"
        );
    }
}
