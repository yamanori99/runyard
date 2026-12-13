//! The data files of host/, built into the program: what bootstrap installs comes from the same
//! commit as the code that installs it.

pub const PACKAGES: &str = include_str!("../../host/packages.txt");
pub const RUNNER_LOCK: &str = include_str!("../../host/runner.lock");
pub const DEFAULT_CONF: &str = include_str!("../../host/runyard.conf");
pub const RUNNER_DROPIN: &str = include_str!("../../host/systemd/runner-hardening.conf");
pub const RUNNER_UNIT_TEMPLATE: &str = include_str!("../../host/systemd/runner.service.in");
/// The runner units of 0.10 on (runyard-runner@<key>.service), part of each release.
pub const TEMPLATE_UNIT_NAME: &str = "runyard-runner@.service";
pub const TEMPLATE_UNIT: &str = include_str!("../../host/systemd/runyard-runner@.service");
pub const UNATTENDED_CONF: &str = include_str!("../../host/conf/52runyard-unattended-upgrades");
pub const NEEDRESTART_CONF: &str = include_str!("../../host/conf/needrestart-runyard.conf");

/// The maintenance units, installed into /etc/systemd/system: (file name, contents).
pub const UNITS: &[(&str, &str)] = &[
    (
        "runyard.slice",
        include_str!("../../host/systemd/runyard.slice"),
    ),
    (
        "runyard-system.slice",
        include_str!("../../host/systemd/runyard-system.slice"),
    ),
    (
        "runyard-master.service",
        include_str!("../../host/systemd/runyard-master.service"),
    ),
    (
        "runyard-cleanup.service",
        include_str!("../../host/systemd/runyard-cleanup.service"),
    ),
    (
        "runyard-cleanup.timer",
        include_str!("../../host/systemd/runyard-cleanup.timer"),
    ),
    (
        "runyard-clock.service",
        include_str!("../../host/systemd/runyard-clock.service"),
    ),
    (
        "runyard-clock.timer",
        include_str!("../../host/systemd/runyard-clock.timer"),
    ),
    (
        "runyard-clock-boot.service",
        include_str!("../../host/systemd/runyard-clock-boot.service"),
    ),
    (
        "runyard-wreck.service",
        include_str!("../../host/systemd/runyard-wreck.service"),
    ),
    (
        "runyard-wreck.timer",
        include_str!("../../host/systemd/runyard-wreck.timer"),
    ),
    (
        "runyard-runner-update.service",
        include_str!("../../host/systemd/runyard-runner-update.service"),
    ),
    (
        "runyard-runner-update.timer",
        include_str!("../../host/systemd/runyard-runner-update.timer"),
    ),
    (
        "runyard-os-update.service",
        include_str!("../../host/systemd/runyard-os-update.service"),
    ),
    (
        "runyard-os-update.timer",
        include_str!("../../host/systemd/runyard-os-update.timer"),
    ),
];

/// The timers and the maintenance entry point each one runs.
pub const TIMERS: &[(&str, &str)] = &[
    ("runyard-cleanup.timer", "runyard-cleanup.sh"),
    ("runyard-clock.timer", "runyard-clock.sh"),
    ("runyard-wreck.timer", "runyard-wreck.sh"),
    ("runyard-os-update.timer", "runyard-os-update.sh"),
    ("runyard-runner-update.timer", "runyard-runner-update.sh"),
    ("runyard-master.service", "runyard-master.sh"),
];

/// The units of 0.18 and before that 0.19 renamed (runyard-balance became runyard-master,
/// runyard-recover became runyard-wreck): (file name, contents, the entry point it runs). An
/// update removes them; `host rollback` to a release that has their entry point and not the new
/// one writes them back.
pub const LEGACY_UNITS: &[(&str, &str, &str)] = &[
    (
        "runyard-balance.service",
        include_str!("../../host/systemd/legacy/runyard-balance.service"),
        "runyard-balance.sh",
    ),
    (
        "runyard-recover.service",
        include_str!("../../host/systemd/legacy/runyard-recover.service"),
        "runyard-recover.sh",
    ),
    (
        "runyard-recover.timer",
        include_str!("../../host/systemd/legacy/runyard-recover.timer"),
        "runyard-recover.sh",
    ),
];

/// The units 0.21 renamed (runyard-runner-follow became runyard-runner-update), as
/// [`LEGACY_UNITS`]: an update removes them; `host rollback` to a release from before writes them
/// back.
pub const RENAMED_021_UNITS: &[(&str, &str, &str)] = &[
    (
        "runyard-runner-follow.service",
        include_str!("../../host/systemd/legacy/runyard-runner-follow.service"),
        "runyard-runner-follow.sh",
    ),
    (
        "runyard-runner-follow.timer",
        include_str!("../../host/systemd/legacy/runyard-runner-follow.timer"),
        "runyard-runner-follow.sh",
    ),
];

/// The packages of packages.txt (comments and blank lines removed).
pub fn packages() -> Vec<&'static str> {
    PACKAGES
        .lines()
        .map(|l| l.split('#').next().unwrap_or("").trim())
        .filter(|l| !l.is_empty())
        .collect()
}

/// RUNNER_VERSION and RUNNER_SHA256_LINUX_X64 from runner.lock, checked.
pub fn runner_lock() -> Result<(String, String), String> {
    let kv = crate::sys::Conf::parse(RUNNER_LOCK).values;
    let v = kv.get("RUNNER_VERSION").cloned().unwrap_or_default();
    let s = kv
        .get("RUNNER_SHA256_LINUX_X64")
        .cloned()
        .unwrap_or_default();
    let ver_ok = v.split('.').count() == 3
        && v.split('.')
            .all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()));
    if !ver_ok {
        return Err("runner.lock: RUNNER_VERSION missing or invalid".into());
    }
    if s.len() != 64
        || !s
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
    {
        return Err("runner.lock: RUNNER_SHA256_LINUX_X64 missing or invalid".into());
    }
    Ok((v, s))
}

#[cfg(test)]
mod tests {
    #[test]
    fn data_is_valid() {
        assert!(super::packages().contains(&"git"));
        assert!(super::runner_lock().is_ok());
        assert!(super::RUNNER_UNIT_TEMPLATE.contains("{{RunnerRoot}}"));
    }

    #[test]
    fn runyard_master_is_watched_for_hangs() {
        // the loop pings after every stage (master.rs); a hang is caught by systemd, not only an
        // end (runyard-wreck sees only whether it is active)
        let unit = super::UNITS
            .iter()
            .find(|(n, _)| *n == "runyard-master.service")
            .map(|(_, u)| *u)
            .unwrap_or_default();
        for line in [
            "Type=notify",
            "NotifyAccess=main",
            "WatchdogSec=",
            "Restart=always",
        ] {
            assert!(
                unit.lines().any(|l| l.starts_with(line)),
                "runyard-master.service lacks {line}"
            );
        }
    }
}
