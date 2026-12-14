//! The only writes to stdout and stderr that do not go through [`crate::report`]: what another
//! program reads (JSON, an id, `doctor --plain`, a workflow command for GitHub, a line in a
//! unit's journal) and the error a command ends with. What a person reads is a report event.
#![allow(
    clippy::print_stdout,
    clippy::print_stderr,
    reason = "the one place that prints; everything else goes through here or the report"
)]

/// A line another program reads, on stdout, as it is.
pub fn data(line: &str) {
    println!("{line}");
}

/// A part of a line (a progress mark that a later part finishes or erases), at once.
pub fn part(text: &str) {
    print!("{text}");
    let _ = std::io::Write::flush(&mut std::io::stdout());
}

/// A line on stderr: what failed, for the person or the journal.
pub fn error(line: &str) {
    eprintln!("{line}");
}
