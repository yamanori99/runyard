//! Checks before an update changes anything. Each check says what it found; a failed check
//! returns the reason and what to do.

use crate::host::{Out, cmd, retry, run, secs_or, test_env};
use std::path::Path;

/// Free MiB on the file system of `path` (tests may set the answer).
fn free_mib(path: &Path) -> Option<u64> {
    if let Some(v) = test_env("RUNYARD_TEST_FREE_MIB") {
        return v.parse().ok();
    }
    crate::sys::disk_space(path).map(|(free, _)| free >> 20)
}

/// Enough free space where the update writes (packages, the build, releases, logs).
pub fn disk(paths: &[&str], out: &mut dyn Out) -> Result<(), String> {
    let min: u64 = test_env("RUNYARD_UPDATE_MIN_FREE_MIB")
        .and_then(|v| v.parse().ok())
        .unwrap_or(2048);
    let mut bad = vec![];
    for p in paths {
        let path = Path::new(p);
        if !path.exists() {
            continue;
        }
        match free_mib(path) {
            None => bad.push(format!("could not read the free space of {p}")),
            Some(m) if m < min => bad.push(format!(
                "only {m} MiB free on the filesystem of {p}; the update needs {min} MiB. Free space first (sudo systemctl start runyard-cleanup.service; sudo journalctl --vacuum-size=200M)"
            )),
            Some(_) => {}
        }
    }
    if bad.is_empty() {
        out.line(&format!(
            "free disk space: at least {min} MiB on each of: {}",
            paths.join(" ")
        ));
        Ok(())
    } else {
        Err(bad.join("; "))
    }
}

/// Name resolution and HTTPS to the hosts the update downloads from.
pub fn network(hosts: &[&str], out: &mut dyn Out) -> Result<(), String> {
    let delay = secs_or("RUNYARD_RETRY_DELAY", 5.0);
    for h in hosts {
        let mut quiet = crate::host::Lines::default();
        if retry(3, delay, &mut quiet, || cmd("getent", &["hosts", h])).is_err() {
            return Err(format!(
                "cannot resolve {h} (DNS). Check the network (ip -br addr; resolvectl status) and try again; nothing was changed"
            ));
        }
        let url = format!("https://{h}/");
        if retry(3, delay, &mut quiet, || {
            cmd("curl", &["-sS", "-o", "/dev/null", "-m", "15", &url])
        })
        .is_err()
        {
            return Err(format!(
                "cannot reach {url} (the name resolves). Check the network or whether the service is down, and try again; nothing was changed"
            ));
        }
    }
    out.line(&format!("network: reached {}", hosts.join(" ")));
    Ok(())
}

/// dpkg left half-done by a power cut or a killed apt: finish it before installing anything.
pub fn dpkg(out: &mut dyn Out) -> Result<(), String> {
    let audit = crate::sys::capture("dpkg", &["--audit"]);
    let pending = std::fs::read_dir("/var/lib/dpkg/updates")
        .map(|mut d| d.next().is_some())
        .unwrap_or(false);
    if !audit.stdout.trim().is_empty() || pending {
        out.line("dpkg was interrupted earlier; finishing it (dpkg --configure -a)");
        let st = run(&mut cmd("dpkg", &["--configure", "-a"]), out)?;
        if !st.success() {
            return Err("dpkg --configure -a failed; repair by hand (sudo apt-get -f install), then try again; nothing else was changed".into());
        }
    }
    out.line("dpkg: consistent");
    Ok(())
}
