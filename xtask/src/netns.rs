//! `cargo xtask netns-test`: a runner's own network (job-network = isolated) on a real machine
//! with a way out, such as a GitHub-hosted runner, which the systemd test's container lacks: the
//! namespace that `runyard host netns up` makes resolves names through the gateway, gets out
//! through NAT (a large download too, for the MTU), fails at once for IPv6 and for a denied
//! address, and has a localhost of its own. It changes the machine's network (a bridge, an
//! nftables table, forwarding, systemd-resolved): run it only on a machine made for the run.

use std::path::Path;
use std::process::Command;
use std::time::Instant;

type R<T> = Result<T, String>;

const NS: &str = "ry-probe";

fn sh(cmd: &str) -> R<(bool, String)> {
    let o = Command::new("sudo")
        .args(["-E", "bash", "-c", cmd])
        .output()
        .map_err(|e| format!("sudo bash: {e}"))?;
    let mut out = String::from_utf8_lossy(&o.stdout).into_owned();
    out.push_str(&String::from_utf8_lossy(&o.stderr));
    Ok((o.status.success(), out))
}

fn must(cmd: &str) -> R<String> {
    let (ok, out) = sh(cmd)?;
    if ok {
        Ok(out)
    } else {
        Err(format!("{cmd}\n{out}"))
    }
}

fn inside(cmd: &str) -> R<(bool, String)> {
    sh(&format!("ip netns exec {NS} bash -c '{cmd}'"))
}

fn ok(what: &str) {
    let _ = std::io::Write::write_all(&mut std::io::stdout(), format!("  ok  {what}\n").as_bytes());
}

pub fn run(root: &Path) -> R<i32> {
    let lock = std::fs::read_to_string(root.join("host/runner.lock")).map_err(|e| e.to_string())?;
    let version = lock
        .lines()
        .find_map(|l| l.strip_prefix("RUNNER_VERSION="))
        .map(|v| v.trim().trim_matches('"').to_string())
        .ok_or("host/runner.lock names no RUNNER_VERSION")?;
    let st = Command::new("cargo")
        .args(["build", "--quiet", "--bin", "runyard"])
        .current_dir(root)
        .status()
        .map_err(|e| e.to_string())?;
    if !st.success() {
        return Err("cargo build failed".into());
    }
    let bin = root.join("target/debug/runyard");
    let tmp = std::env::temp_dir().join("runyard-netns-test");
    let sd = tmp.join("systemd");
    let lists = sd.join("runyard-runner@.service.d");
    std::fs::create_dir_all(&lists).map_err(|e| e.to_string())?;
    std::fs::create_dir_all(tmp.join("var")).map_err(|e| e.to_string())?;
    // the lists as network-check writes them (the private ranges; localhost and the gateway allowed)
    std::fs::write(
        lists.join("network.conf"),
        "[Service]\nIPAddressDeny=\nIPAddressDeny=10.0.0.0/8 172.16.0.0/12 192.168.0.0/16 100.64.0.0/10 fc00::/7 169.254.0.0/16 fe80::/10 224.0.0.0/4 ff00::/8\nIPAddressAllow=\nIPAddressAllow=127.0.0.0/8 ::1/128\nIPAddressAllow=10.237.0.1/32\n",
    )
    .map_err(|e| e.to_string())?;
    let env = format!(
        "RUNYARD_TESTING=1 RUNYARD_SYSTEMD_DIR={} RUNYARD_VAR={}",
        sd.display(),
        tmp.join("var").display()
    );
    must(&format!("{env} {} host netns up probe", bin.display()))?;
    // `ip netns exec` takes /etc/netns/<name>/resolv.conf as the namespace's resolv.conf, as the
    // runner unit's BindReadOnlyPaths does
    must(&format!(
        "mkdir -p /etc/netns/{NS} && cp /run/runyard-netns/resolv.conf /etc/netns/{NS}/resolv.conf"
    ))?;
    ok("host netns up makes a runner's namespace");
    let result = checks(&version);
    let _ = sh(&format!("{env} {} host netns down probe", bin.display()));
    let _ = sh(&format!("rm -rf /etc/netns/{NS}"));
    result?;
    Ok(0)
}

fn checks(version: &str) -> R<()> {
    let (good, out) = inside("getent ahostsv4 github.com")?;
    if !good {
        return Err(format!(
            "a runner's namespace cannot resolve names:\n{out}\n{}",
            must("cat /run/runyard-netns/resolv.conf; resolvectl status 2>&1 | head -20")?
        ));
    }
    ok("names resolve through the DNS stub on the gateway");
    let (good, out) =
        inside("curl -sS -o /dev/null -w %{http_code} --max-time 30 https://api.github.com/zen")?;
    if !good {
        return Err(format!(
            "a runner's namespace does not get out:\n{out}\n{}",
            must("nft list ruleset 2>&1 | head -80; iptables -S FORWARD 2>&1 | head")?
        ));
    }
    ok("HTTPS out through the bridge and NAT");
    // a large download: a wrong MTU shows as a transfer that stalls, not as an error
    let (good, out) = inside(&format!(
        "curl -sSL --max-time 120 -o /dev/null -w %{{size_download}} https://github.com/actions/runner/releases/download/v{version}/actions-runner-linux-x64-{version}.tar.gz"
    ))?;
    let size: u64 = out.trim().parse().unwrap_or(0);
    if !good || size < 50_000_000 {
        return Err(format!(
            "a large download did not complete ({size} bytes):\n{out}"
        ));
    }
    ok(&format!(
        "a large download completes ({} MB)",
        size / 1_000_000
    ));
    let t = Instant::now();
    let (good, out) = inside("curl -6 -sS -o /dev/null --max-time 20 https://github.com")?;
    if good || t.elapsed().as_secs() >= 5 {
        return Err(format!(
            "IPv6 from a runner's namespace did not fail at once ({} s):\n{out}",
            t.elapsed().as_secs()
        ));
    }
    ok(
        "IPv6 fails at once (the namespace has none), so programs fall back to IPv4 without waiting",
    );
    let t = Instant::now();
    let (good, out) = inside("curl -sS -o /dev/null --max-time 20 http://10.255.255.1/")?;
    if good || t.elapsed().as_secs() >= 5 {
        return Err(format!(
            "a denied address was not refused at once ({} s):\n{out}",
            t.elapsed().as_secs()
        ));
    }
    let refused = must(&format!(
        "ip netns exec {NS} nft list set inet runyard refused"
    ))?;
    if !refused.contains("10.255.255.1 . 80") {
        return Err(format!("the refusal was not recorded:\n{refused}"));
    }
    ok("a denied address is refused at once and recorded");
    must(
        "systemd-run --quiet --unit=netns-test-host python3 -m http.server --bind 127.0.0.1 2222",
    )?;
    std::thread::sleep(std::time::Duration::from_secs(1));
    let (host_local, _) = inside("curl -s -o /dev/null --max-time 5 http://127.0.0.1:2222/")?;
    let (own_local, out) = inside(
        "python3 -m http.server --bind 127.0.0.1 2223 >/dev/null 2>&1 & sleep 1; curl -sS -o /dev/null --max-time 5 http://127.0.0.1:2223/; r=$?; kill %1; exit $r",
    )?;
    let _ = sh("systemctl stop netns-test-host");
    if host_local || !own_local {
        return Err(format!(
            "localhost in a runner's namespace is not its own (host's reached: {host_local}, own reached: {own_local}):\n{out}"
        ));
    }
    ok("localhost is the namespace's own: its own server answers, the host's does not");
    Ok(())
}
