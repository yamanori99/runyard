//! The process tree: every runner and every maintenance service of runyard runs in runyard.slice,
//! so that `systemd-cgls`, `systemctl status runyard.slice` and tree views (btop) show the host's
//! structure as it is:
//!
//!   runyard.slice
//!   ├─ runyard-system.slice           runyard-master and the services of the timers
//!   ├─ runyard-weather_model.slice      the runners of one repository (one base name)
//!   │  ├─ actions.runner.lab-weather-model-1.service
//!   │  └─ ...
//!   └─ ...
//!
//! systemd reads the dashes of a slice name as levels ("foo-bar.slice is a slice that is located
//! within foo.slice", systemd.slice(5)), so the dashes of a base name become underscores in its
//! slice name; the unit names keep theirs. A runner gets its slice from a drop-in of its own
//! (runyard-slice.conf), written with its unit and again by every update; the slice unit of its
//! base is written next to it. A slice that no runner names any more is removed.

use crate::host::{Paths, write_atomic};
use std::fs;
use std::path::Path;

pub const DROPIN: &str = "runyard-slice.conf";
pub const SYSTEM: &str = "runyard-system.slice";
const PREFIX: &str = "runyard-";

/// The base name of a runner unit: weather-model for actions.runner.lab-weather-model-2.service, the
/// runner's own name for a unit of a version before 0.7 (actions.runner.<owner>-<repo>.<name>).
pub fn base(unit: &str) -> String {
    if let Some(r) = template_name(unit) {
        return match r.target {
            crate::target::Target::Repo { owner, repo } => format!("{owner}/{repo}"),
            crate::target::Target::Org { org } => org,
        };
    }
    let g = crate::host::master::seats::group(unit);
    let g = g.strip_prefix("actions.runner.").unwrap_or(&g);
    match g.strip_prefix("lab-") {
        Some(b) => b.to_string(),
        None => g.rsplit('.').next().unwrap_or(g).to_string(),
    }
}

/// The slice of a runner unit's base: runyard-weather_model.slice. Only letters, digits and
/// underscores, so that it is one level below runyard.slice; never runyard-system.slice.
pub fn slice_of(unit: &str) -> String {
    if let Some(r) = template_name(unit) {
        return r.slice();
    }
    let mut b: String = base(unit)
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    if b.is_empty() {
        b = "runners".into();
    }
    if b == "system" {
        b = "system_runners".into();
    }
    format!("{PREFIX}{b}.slice")
}

/// The runner name of a unit of the template runyard-runner@.service (0.10).
fn template_name(unit: &str) -> Option<crate::runner_names::RunnerName> {
    let key = unit
        .strip_prefix(crate::runner_names::UNIT_PREFIX)?
        .strip_suffix(".service")?;
    crate::target::valid_key(key)
        .then(|| crate::runner_names::RunnerName::from_key(key))
        .flatten()
}

fn slice_unit(base: &str) -> String {
    format!(
        "# Written by runyard: the runners {base}-N (src/host/slices.rs).\n[Unit]\nDescription=runyard runners {base}\nBefore=slices.target\n"
    )
}

/// Put runner `unit` into the slice of its base: its drop-in and the slice unit. The caller runs
/// daemon-reload; a running runner moves at its next start.
pub fn place(p: &Paths, unit: &str) -> Result<(), String> {
    let slice = slice_of(unit);
    let d = p.systemd_dir.join(format!("{unit}.d"));
    crate::host::mkdir_mode(&d, 0o755).map_err(|e| e.to_string())?;
    write_atomic(
        &p.systemd_dir.join(&slice),
        slice_unit(&base(unit)).as_bytes(),
        0o644,
    )
    .map_err(|e| e.to_string())?;
    write_atomic(
        &d.join(DROPIN),
        format!(
            "# Written by runyard: the slice of this runner's repository (src/host/slices.rs).\n[Service]\nSlice={slice}\n"
        )
        .as_bytes(),
        0o644,
    )
    .map_err(|e| e.to_string())
}

/// Remove the slice units of bases that no runner unit names any more. The caller runs
/// daemon-reload.
pub fn prune(p: &Paths) {
    let Ok(rd) = fs::read_dir(&p.systemd_dir) else {
        return;
    };
    let names: Vec<String> = rd
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    let used: Vec<String> = names
        .iter()
        .filter_map(|n| n.strip_suffix(".d"))
        .filter(|u| {
            (u.starts_with("actions.runner.") && u.ends_with(".service"))
                || crate::instance::is_template_unit(u)
        })
        .filter(|u| p.systemd_dir.join(format!("{u}.d")).join(DROPIN).exists())
        .map(slice_of)
        .collect();
    for n in &names {
        if n.starts_with(PREFIX)
            && n.ends_with(".slice")
            && n != SYSTEM
            && !used.contains(n)
            && is_ours(&p.systemd_dir.join(n))
        {
            let _ = fs::remove_file(p.systemd_dir.join(n));
        }
    }
}

fn is_ours(f: &Path) -> bool {
    fs::read_to_string(f).is_ok_and(|t| t.starts_with("# Written by runyard: the runners"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_slice_is_one_level_below_runyard_slice() {
        assert_eq!(
            slice_of("actions.runner.lab-weather-model-2.service"),
            "runyard-weather_model.slice"
        );
        assert_eq!(
            slice_of("actions.runner.lab-paper-2026-1.service"),
            "runyard-paper_2026.slice"
        );
        // a unit of a version before 0.7: <owner>-<repo>.<host>-<name>
        assert_eq!(
            slice_of("actions.runner.o-r.node-alpha-paper.service"),
            "runyard-node_alpha_paper.slice"
        );
    }

    #[test]
    fn a_base_named_system_does_not_take_the_system_slice() {
        // a runner of 0.10: its repository; the dash is lost, so a hash keeps it unique
        let t = slice_of("runyard-runner@example.weather-model.2.service");
        assert!(
            t.starts_with("runyard-example_weather_model_")
                && t.ends_with(".slice")
                && t.matches('-').count() == 1,
            "{t}"
        );
        assert_eq!(
            slice_of("runyard-runner@example.paper.1.service"),
            "runyard-example_paper.slice"
        );
        assert_eq!(
            slice_of("actions.runner.lab-system-1.service"),
            "runyard-system_runners.slice"
        );
    }
}
