//! ssh and gh are started only through src/run.rs, whose types decide whether a command has your
//! terminal (and may ask you something) or has its output read (and may never wait for input).
//! A prompt inside a command whose output is read cannot be seen, so the command would sit until
//! it timed out; this check keeps every such command behind those types.

use std::path::Path;

fn sources(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            sources(&p, out);
        } else if p.extension().is_some_and(|x| x == "rs") {
            out.push(p);
        }
    }
}

#[test]
fn ssh_and_gh_are_started_only_through_run_rs() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = vec![];
    sources(&src, &mut files);
    assert!(files.len() > 10, "no sources found under {}", src.display());
    let programs = ["ssh", "ssh-copy-id", "ssh-add", "gh"];
    let mut bad = vec![];
    for f in &files {
        if f.ends_with("run.rs") {
            continue;
        }
        let text = std::fs::read_to_string(f).unwrap_or_default();
        for (n, line) in text.lines().enumerate() {
            let compact: String = line.chars().filter(|c| !c.is_whitespace()).collect();
            for p in programs {
                if compact.contains(&format!("Command::new(\"{p}\")")) {
                    bad.push(format!("{}:{}: {}", f.display(), n + 1, line.trim()));
                }
            }
        }
    }
    assert!(
        bad.is_empty(),
        "start these with run::Captured or run::Interactive:\n{}",
        bad.join("\n")
    );
}
