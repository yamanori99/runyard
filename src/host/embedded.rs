//! The data files of host/, built into the program: what bootstrap installs comes from the same
//! commit as the code that installs it.

pub const PACKAGES: &str = include_str!("../../host/packages.txt");
pub const RUNNER_LOCK: &str = include_str!("../../host/runner.lock");
pub const DEFAULT_CONF: &str = include_str!("../../host/lab-runner.conf");
pub const RUNNER_DROPIN: &str = include_str!("../../host/systemd/runner-hardening.conf");
pub const RUNNER_UNIT_TEMPLATE: &str = include_str!("../../host/systemd/runner.service.in");
/// The runner units of 0.10 on (runyard-runner@<key>.service), part of each release.
pub const TEMPLATE_UNIT_NAME: &str = "runyard-runner@.service";
pub const TEMPLATE_UNIT: &str = include_str!("../../host/systemd/runyard-runner@.service");
pub const UNATTENDED_CONF: &str = include_str!("../../host/conf/52lab-runner-unattended-upgrades");
pub const NEEDRESTART_CONF: &str = include_str!("../../host/conf/needrestart-lab-runner.conf");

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
        "lab-runner-balance.service",
        include_str!("../../host/systemd/lab-runner-balance.service"),
    ),
    (
        "lab-runner-cleanup.service",
        include_str!("../../host/systemd/lab-runner-cleanup.service"),
    ),
    (
        "lab-runner-cleanup.timer",
        include_str!("../../host/systemd/lab-runner-cleanup.timer"),
    ),
    (
        "lab-runner-clock.service",
        include_str!("../../host/systemd/lab-runner-clock.service"),
    ),
    (
        "lab-runner-clock.timer",
        include_str!("../../host/systemd/lab-runner-clock.timer"),
    ),
    (
        "lab-runner-clock-boot.service",
        include_str!("../../host/systemd/lab-runner-clock-boot.service"),
    ),
    (
        "lab-runner-recover.service",
        include_str!("../../host/systemd/lab-runner-recover.service"),
    ),
    (
        "lab-runner-recover.timer",
        include_str!("../../host/systemd/lab-runner-recover.timer"),
    ),
    (
        "lab-runner-os-update.service",
        include_str!("../../host/systemd/lab-runner-os-update.service"),
    ),
    (
        "lab-runner-os-update.timer",
        include_str!("../../host/systemd/lab-runner-os-update.timer"),
    ),
];

/// The timers and the maintenance entry point each one runs.
pub const TIMERS: &[(&str, &str)] = &[
    ("lab-runner-cleanup.timer", "lab-runner-cleanup.sh"),
    ("lab-runner-clock.timer", "lab-runner-clock.sh"),
    ("lab-runner-recover.timer", "lab-runner-recover.sh"),
    ("lab-runner-os-update.timer", "lab-runner-os-update.sh"),
    ("lab-runner-balance.service", "lab-runner-balance.sh"),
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
}
