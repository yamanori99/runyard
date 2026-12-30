//! What a job may reach on the network (0.18): the internet, not the LAN.
//!
//! The runner units carry systemd's IP access lists (eBPF on the unit's cgroup), from a drop-in
//! of the template written here: every private range, link-local and multicast, and each subnet
//! this host is directly on (a university may use public addresses on its LAN), are denied;
//! localhost is allowed (tests' own servers, the DNS stub of systemd-resolved). A network beyond
//! the router that is still the site's own (a campus range) is denied with the setting
//! `deny-networks`; exceptions are the setting `allow-networks` (an exception wins over a denied
//! range, as in systemd). Each range has its reason. Name resolution, the clock, Wi-Fi and
//! runyard itself run outside the runners' cgroups and are not affected.
//!
//! systemd applies the lists silently only where the kernel supports them, so they are tried
//! out, not assumed: `host network-check` starts a unit with the same lists and requires that it
//! cannot reach the LAN (the default gateway) and can reach localhost. Until a check has passed,
//! and after one fails, no runner goes online (fail-closed; `host seat-check`).
//!
//!   /etc/systemd/system/runyard-runner@.service.d/network.conf   the lists
//!   /run/runyard-seats/network                                   the last check: ok | fail ...
//!   /run/runyard-seats/beyond                                    the first addresses past the
//!                                                                router that jobs reach

use crate::host::Paths;
use crate::sys;
use std::fs;
use std::net::IpAddr;
use std::path::{Path, PathBuf};

/// Always denied: private and shared address space, link-local, multicast, broadcast.
pub const DENY: &[&str] = &[
    "10.0.0.0/8",
    "172.16.0.0/12",
    "192.168.0.0/16",
    "100.64.0.0/10",
    "fc00::/7",
    // link-local and multicast, as ranges (systemd-run's -p does not take the names)
    "169.254.0.0/16",
    "fe80::/10",
    "224.0.0.0/4",
    "ff00::/8",
    "255.255.255.255/32",
];

/// An address range (ipnet's, reduced to its network).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Net(ipnet::IpNet);

impl Net {
    /// "192.0.2.0/24", "2001:db8::/32" or a bare address (one host); the address is reduced to
    /// its network.
    pub fn parse(s: &str) -> Option<Net> {
        let s = s.trim();
        if let Ok(n) = s.parse::<ipnet::IpNet>() {
            return Some(Net(n.trunc()));
        }
        s.parse::<IpAddr>().ok().map(|a| Net(ipnet::IpNet::from(a)))
    }

    /// The range of `prefix` bits around `addr` (a prefix past the address's length is cut to it).
    pub fn new(addr: IpAddr, prefix: u8) -> Net {
        let max = if addr.is_ipv4() { 32 } else { 128 };
        match ipnet::IpNet::new(addr, prefix.min(max)) {
            Ok(n) => Net(n.trunc()),
            Err(_) => Net(ipnet::IpNet::from(addr)),
        }
    }

    pub fn contains(&self, ip: IpAddr) -> bool {
        self.0.contains(&ip)
    }

    pub fn prefix(&self) -> u8 {
        self.0.prefix_len()
    }
}

impl std::fmt::Display for Net {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

/// A declared range (an exception, or one more range to deny), and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Allow {
    pub net: Net,
    pub reason: String,
}

/// The setting `allow-networks`: `none`, or `CIDR:reason,CIDR:reason` with a reason of at least
/// 3 characters of [A-Za-z0-9_.-] (it is shown wherever the exception is).
pub fn parse_allow(v: &str) -> Result<Vec<Allow>, String> {
    parse_ranges(v, "would open every network")
}

/// The setting `deny-networks`: ranges jobs may not reach besides the private ones and this
/// host's subnets, in the form of `allow-networks`.
pub fn parse_deny(v: &str) -> Result<Vec<Allow>, String> {
    parse_ranges(v, "would keep jobs off the internet")
}

fn parse_ranges(v: &str, all: &str) -> Result<Vec<Allow>, String> {
    let v = v.trim();
    if v.is_empty() || v == "none" {
        return Ok(vec![]);
    }
    v.split(',')
        .map(|item| {
            let (c, r) = item.trim().rsplit_once(':').filter(|(c, _)| !c.ends_with(':')).ok_or_else(|| {
                format!("'{item}' must be CIDR:reason, for example 192.0.2.10/32:test-printer")
            })?;
            // an IPv6 range has colons too: the reason is after the last one, the range before
            let net = Net::parse(c).ok_or_else(|| format!("'{c}' is not an address range"))?;
            let reason = r.trim();
            if reason.len() < 3
                || !reason
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || "_.-".contains(ch))
            {
                return Err(format!(
                    "the reason for {net} must be at least 3 characters of [A-Za-z0-9_.-], not '{reason}'"
                ));
            }
            if net.prefix() == 0 {
                return Err(format!("{net} {all}"));
            }
            Ok(Allow {
                net,
                reason: reason.to_string(),
            })
        })
        .collect()
}

/// The subnets of this host's interfaces from `ip -j addr show` (loopback and link-local left
/// out: localhost is allowed and link-local denied anyway).
pub fn subnets(ip_json: &str) -> Vec<Net> {
    let v: serde_json::Value = serde_json::from_str(ip_json).unwrap_or_default();
    let mut out: Vec<Net> = vec![];
    for i in v.as_array().into_iter().flatten() {
        if i.get("ifname").and_then(|n| n.as_str()) == Some("lo") {
            continue;
        }
        for a in i
            .get("addr_info")
            .and_then(|a| a.as_array())
            .into_iter()
            .flatten()
        {
            if a.get("scope").and_then(|s| s.as_str()) != Some("global") {
                continue;
            }
            let ip = a
                .get("local")
                .and_then(|l| l.as_str())
                .and_then(|l| l.parse::<IpAddr>().ok());
            let prefix = a
                .get("prefixlen")
                .and_then(|p| p.as_u64())
                .and_then(|p| u8::try_from(p).ok());
            if let (Some(ip), Some(prefix)) = (ip, prefix) {
                let n = Net::new(ip, prefix);
                if !out.contains(&n) {
                    out.push(n);
                }
            }
        }
    }
    out
}

/// The default gateways from `ip -j route show default` (and `ip -6 ...`).
pub fn gateways(route_json: &str) -> Vec<IpAddr> {
    let v: serde_json::Value = serde_json::from_str(route_json).unwrap_or_default();
    v.as_array()
        .into_iter()
        .flatten()
        .filter_map(|r| r.get("gateway")?.as_str()?.parse().ok())
        .collect()
}

/// The drop-in of the runners' template: the lists.
pub fn dropin(subnets: &[Net], more: &[Allow], allow: &[Allow]) -> String {
    let mut deny: Vec<String> = DENY.iter().map(|s| s.to_string()).collect();
    for n in subnets {
        let s = n.to_string();
        if !deny.contains(&s) {
            deny.push(s);
        }
    }
    let mut text = String::from(
        "# runyard: what jobs may reach (src/host/network.rs). Written by runyard; changes are\n# replaced. More to deny: runyard config set deny-networks CIDR:reason,...\n# Exceptions: runyard config set allow-networks CIDR:reason,...\n[Service]\nIPAddressDeny=\n",
    );
    text.push_str(&format!("IPAddressDeny={}\n", deny.join(" ")));
    for d in more {
        text.push_str(&format!(
            "# {}: {}\nIPAddressDeny={}\n",
            d.net, d.reason, d.net
        ));
    }
    text.push_str("IPAddressAllow=\nIPAddressAllow=127.0.0.0/8 ::1/128\n");
    for a in allow {
        text.push_str(&format!(
            "# {}: {}\nIPAddressAllow={}\n",
            a.net, a.reason, a.net
        ));
    }
    text
}

/// The hops `tracepath -n` names, in order ("2:  192.0.2.1  4.1ms"); "no reply" and the
/// local lines are left out.
pub fn parse_tracepath(text: &str) -> Vec<IpAddr> {
    let mut out = vec![];
    for l in text.lines() {
        let Some((n, rest)) = l.trim().split_once(':') else {
            continue;
        };
        if n.is_empty() || !n.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        if let Some(ip) = rest
            .split_whitespace()
            .next()
            .and_then(|a| a.parse::<IpAddr>().ok())
            && !out.contains(&ip)
        {
            out.push(ip);
        }
    }
    out
}

/// The hops jobs reach although they are not the internet at large, perhaps: the first ones
/// past the router that are in no denied range (private, this host's subnets), at most 3.
pub fn beyond(hops: &[IpAddr], subnets: &[Net]) -> Vec<IpAddr> {
    let denied: Vec<Net> = DENY.iter().filter_map(|d| Net::parse(d)).collect();
    hops.iter()
        .copied()
        .filter(|ip| {
            !ip.is_loopback()
                && !denied.iter().any(|n| n.contains(*ip))
                && !subnets.iter().any(|n| n.contains(*ip))
        })
        .take(3)
        .collect()
}

pub fn beyond_file() -> PathBuf {
    super::seats::dir().join("beyond")
}

/// What the last look past the router found (beyond_file): empty if none was made.
pub fn read_beyond() -> Vec<IpAddr> {
    fs::read_to_string(beyond_file())
        .unwrap_or_default()
        .split_whitespace()
        .filter_map(|a| a.parse().ok())
        .collect()
}

/// Look past the router at most every 6 hours: `tracepath` towards GitHub names the hops, and
/// those past the router that no list denies are kept for doctor and `sync` (which looks up who
/// holds them and suggests `deny-networks`). Nothing is asked of anyone but the hops.
fn look_beyond(subnets: &[Net]) {
    let f = beyond_file();
    let age = fs::metadata(&f)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|m| m.elapsed().ok())
        .map(|d| d.as_secs_f64());
    if age.is_some_and(|a| a < crate::host::secs_or("RUNYARD_BEYOND_POLL", 6.0 * 3600.0))
        || !sys::have("tracepath")
    {
        return;
    }
    let o = sys::capture_for(
        "tracepath",
        &["-n", "-m", "6", "api.github.com"],
        std::time::Duration::from_secs(20),
    );
    let found = beyond(&parse_tracepath(&o.stdout), subnets);
    let text = found
        .iter()
        .map(IpAddr::to_string)
        .collect::<Vec<_>>()
        .join(" ");
    let _ = crate::host::mkdir_mode(&super::seats::dir(), 0o755);
    let _ = crate::host::write_atomic(&f, format!("{text}\n").as_bytes(), 0o644);
}

/// What a check found, for seat-check, status and doctor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum State {
    Ok,
    Fail(String),
    /// No check has run since boot.
    Unknown,
}

pub fn parse_state(text: &str) -> State {
    let t = text.trim();
    if t == "ok" {
        State::Ok
    } else if let Some(r) = t.strip_prefix("fail ") {
        State::Fail(r.to_string())
    } else if t.is_empty() {
        State::Unknown
    } else {
        State::Fail(t.to_string())
    }
}

// ---- on the host -----------------------------------------------------------------------------

fn state_file() -> PathBuf {
    super::seats::dir().join("network")
}

/// A check older than this counts as none (runyard-probe checks every 10 minutes, and within
/// a minute after one that failed).
pub const STALE_SECS: u64 = 900;

/// What the last check found, if it is recent: an older one (runyard-probe not running) is
/// Unknown, and runners stay offline (fail-closed).
pub fn state() -> State {
    let f = state_file();
    let age = fs::metadata(&f)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|m| m.elapsed().ok())
        .map(|d| d.as_secs());
    match runyard_scheduler::fresh::classify(
        fs::read_to_string(&f).ok().zip(age),
        crate::host::secs_or("RUNYARD_NETWORK_STALE", STALE_SECS as f64) as u64,
    ) {
        runyard_scheduler::fresh::Input::Fresh(t) => parse_state(&t),
        _ => State::Unknown,
    }
}

/// Where the lists go: the drop-in directory of the template.
fn dropin_paths(p: &Paths) -> Vec<PathBuf> {
    vec![
        p.systemd_dir
            .join(format!("{}.d", crate::host::embedded::TEMPLATE_UNIT_NAME))
            .join("network.conf"),
    ]
}

fn setting<'a>(conf: &'a sys::Conf, var: &str) -> &'a str {
    conf.values.get(var).map(String::as_str).unwrap_or("none")
}

/// The ranges `deny-networks` declares (none if it does not parse).
pub fn declared_deny(conf: &sys::Conf) -> Vec<Allow> {
    parse_deny(setting(conf, "RUNYARD_DENY_NETWORKS")).unwrap_or_default()
}

/// What the lists are made of now: this host's subnets, the ranges declared to deny, the
/// exceptions, the default gateways.
type Seen = (Vec<Net>, Vec<Allow>, Vec<Allow>, Vec<IpAddr>);

fn observe(conf: &sys::Conf) -> Result<Seen, String> {
    let a = sys::capture("ip", &["-j", "addr", "show"]);
    if !a.ok {
        return Err(format!("ip -j addr show failed: {}", a.stderr.trim()));
    }
    let mut gw = gateways(&sys::capture("ip", &["-j", "route", "show", "default"]).stdout);
    gw.extend(gateways(
        &sys::capture("ip", &["-j", "-6", "route", "show", "default"]).stdout,
    ));
    Ok((
        subnets(&a.stdout),
        parse_deny(setting(conf, "RUNYARD_DENY_NETWORKS"))?,
        parse_allow(setting(conf, "RUNYARD_ALLOW_NETWORKS"))?,
        gw,
    ))
}

/// What one datagram to an address met: refused by the access lists (EPERM, at once), or not.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reach {
    Refused,
    Sent,
    /// Refused for another reason (no route, ...): not the lists, so not "refused" here.
    Other(String),
}

/// Send one UDP datagram to port 9 (discard) of `ip`. A TCP connect cannot be used: when an
/// egress filter drops the SYN, tcp_connect ignores the EPERM and retransmits, so the connect
/// only times out, the same as a host that drops port 9. A UDP send gets the EPERM back at once
/// (udp_send_skb returns the error of ip_send_skb), and nothing has to answer.
pub fn reach(ip: IpAddr) -> Reach {
    use std::net::{SocketAddr, UdpSocket};
    let local: SocketAddr = match ip {
        IpAddr::V4(_) => SocketAddr::new(IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED), 0),
        IpAddr::V6(_) => SocketAddr::new(IpAddr::V6(std::net::Ipv6Addr::UNSPECIFIED), 0),
    };
    let sock = match UdpSocket::bind(local) {
        Ok(s) => s,
        Err(e) => return Reach::Other(format!("bind: {e}")),
    };
    match sock.send_to(b"runyard network check\n", SocketAddr::new(ip, 9)) {
        Ok(_) => Reach::Sent,
        Err(e) if e.raw_os_error() == Some(libc::EPERM) => Reach::Refused,
        Err(e) => Reach::Other(e.to_string()),
    }
}

/// `host net-probe --denied A --allowed B`: in the unit under test, A must be refused by the
/// access list (EPERM) and B must not be.
pub fn probe(denied: &[IpAddr], allowed: &[IpAddr], connect: &[String]) -> i32 {
    let mut ok = true;
    for ip in denied {
        let r = reach(*ip);
        match &r {
            Reach::Refused => crate::out::data(&format!("{ip}: denied")),
            Reach::Sent => crate::out::data(&format!("{ip}: NOT DENIED (a datagram went out)")),
            Reach::Other(e) => {
                crate::out::data(&format!("{ip}: NOT DENIED ({e}, not the access list)"))
            }
        }
        ok &= r == Reach::Refused;
    }
    for ip in allowed {
        let r = reach(*ip);
        match &r {
            Reach::Refused => crate::out::data(&format!("{ip}: DENIED")),
            Reach::Sent => crate::out::data(&format!("{ip}: allowed")),
            Reach::Other(e) => crate::out::data(&format!("{ip}: allowed ({e})")),
        }
        ok &= r != Reach::Refused;
    }
    for target in connect {
        match connect_to(target) {
            Ok(()) => crate::out::data(&format!("{target}: reached")),
            Err(e) => {
                crate::out::data(&format!("{target}: NOT REACHED ({e})"));
                ok = false;
            }
        }
    }
    if ok { 0 } else { 1 }
}

/// A TCP connection to HOST:PORT (the name resolved as a job resolves it), within 10 seconds.
fn connect_to(target: &str) -> Result<(), String> {
    use std::net::{TcpStream, ToSocketAddrs};
    let addrs: Vec<_> = target
        .to_socket_addrs()
        .map_err(|e| format!("cannot resolve: {e}"))?
        .filter(std::net::SocketAddr::is_ipv4)
        .collect();
    let mut last = String::from("no IPv4 address");
    for a in addrs {
        match TcpStream::connect_timeout(&a, std::time::Duration::from_secs(10)) {
            Ok(_) => return Ok(()),
            Err(e) => last = format!("{a}: {e}"),
        }
    }
    Err(last)
}

/// Run `runyard host net-probe ARGS` in a short unit of its own in runyard-system.slice (named,
/// so that doctor knows it as runyard's), with `props`.
fn probe_unit(bin: &Path, role: &str, props: &[String], args: &[String]) -> sys::Out {
    let unit = format!("--unit=runyard-probe-{role}-{}", std::process::id());
    let mut a: Vec<String> = vec![
        "--wait".into(),
        "--pipe".into(),
        "--quiet".into(),
        "--collect".into(),
        unit,
        "--slice=runyard-system.slice".into(),
        "-p".into(),
        "DynamicUser=yes".into(),
        // a probe sends a few datagrams and ends at once; one that does not is stopped by
        // systemd, and the wait here is bounded too (runyard-master's watchdog)
        "-p".into(),
        format!("RuntimeMaxSec={}", PROBE_SECS - 5),
    ];
    for p in props {
        a.push("-p".into());
        a.push(p.clone());
    }
    a.push(bin.display().to_string());
    a.push("host".into());
    a.push("net-probe".into());
    a.extend(args.iter().cloned());
    let refs: Vec<&str> = a.iter().map(String::as_str).collect();
    sys::capture_for(
        "systemd-run",
        &refs,
        std::time::Duration::from_secs(PROBE_SECS),
    )
}

/// The longest a probe unit may take (two per check, so a check stays under a minute).
const PROBE_SECS: u64 = 25;

fn said(o: &sys::Out) -> String {
    format!("{} {}", o.stdout.trim(), o.stderr.trim())
        .trim()
        .replace('\n', "; ")
}

/// `host network-check --when-due` (runyard-probe.timer, every minute): check after boot, 10
/// minutes after a check that passed (subnets change with DHCP and Wi-Fi), and at once after one
/// that failed (a network that comes up late should not keep CI off long), or one an older
/// release left. Not while an update or OS maintenance runs. A change is said in the journal.
pub fn when_due(p: &Paths, out: &mut dyn crate::host::Out) -> i32 {
    let before = state();
    let age = fs::metadata(state_file())
        .and_then(|m| m.modified())
        .ok()
        .and_then(|m| m.elapsed().ok())
        .map(|d| d.as_secs_f64());
    let poll = crate::host::secs_or("RUNYARD_NETWORK_POLL", 600.0);
    if (before == State::Ok && age.is_some_and(|a| a < poll)) || super::maintenance(p) {
        return 0;
    }
    let after = check(p, out);
    if before != after {
        match &after {
            State::Ok => out.line("network: jobs reach the internet, not the LAN (checked)"),
            State::Fail(e) => out.line(&format!("network: {e}")),
            State::Unknown => {}
        }
    }
    0
}

/// `host network-check`: write the lists (reloading systemd if they changed), try them out in a
/// unit of their own, and record the result.
pub fn check(p: &Paths, out: &mut dyn crate::host::Out) -> State {
    let st = match check_in(p, out) {
        Ok(()) => State::Ok,
        Err(e) => State::Fail(e),
    };
    let text = match &st {
        State::Ok => "ok\n".to_string(),
        State::Fail(e) => format!("fail {e}\n"),
        State::Unknown => String::new(),
    };
    let _ = crate::host::mkdir_mode(&super::seats::dir(), 0o755);
    let _ = crate::host::write_atomic(&state_file(), text.as_bytes(), 0o644);
    st
}

fn check_in(p: &Paths, out: &mut dyn crate::host::Out) -> Result<(), String> {
    let conf = sys::Conf::parse(&fs::read_to_string(&p.conf).unwrap_or_default());
    let (subnets, more, allow, gw) = observe(&conf)?;
    look_beyond(&subnets);
    let isolated = crate::host::netns::isolated(&conf);
    if isolated {
        // before anything of the runners' network is made: it must not take a range this host
        // already uses or reaches
        let addrs = sys::capture("ip", &["-j", "addr", "show"]);
        let routes = sys::capture("ip", &["-j", "route", "show"]);
        if let Some(why) = crate::host::netns::clash(&addrs.stdout, &routes.stdout) {
            return Err(why);
        }
    }
    let mut text = dropin(&subnets, &more, &allow);
    if isolated {
        // the runners' gateway, for DNS (the host's table lets nothing else in from the bridge)
        text.push_str(&format!(
            "# the runners' gateway (job-network isolated): DNS only\nIPAddressAllow={}/32\n",
            crate::host::netns::GATEWAY
        ));
    }
    let mut reload = crate::host::netns::place_dropin(p, isolated)?;
    let stale: Vec<PathBuf> = dropin_paths(p)
        .into_iter()
        .filter(|path| fs::read_to_string(path).ok().as_deref() != Some(text.as_str()))
        .collect();
    if !stale.is_empty() {
        for path in &stale {
            if let Some(d) = path.parent() {
                crate::host::mkdir_mode(d, 0o755).map_err(|e| e.to_string())?;
            }
            crate::host::write_atomic(path, text.as_bytes(), 0o644).map_err(|e| e.to_string())?;
        }
        reload = true;
        out.line(&format!(
            "jobs may not reach: private ranges, link-local, multicast{}{}{}",
            if subnets.is_empty() {
                String::new()
            } else {
                format!(
                    ", this host's subnets {}",
                    subnets
                        .iter()
                        .map(Net::to_string)
                        .collect::<Vec<_>>()
                        .join(" ")
                )
            },
            more.iter()
                .map(|d| format!(", {} ({})", d.net, d.reason))
                .collect::<String>(),
            if allow.is_empty() {
                String::new()
            } else {
                format!(
                    "; except {}",
                    allow
                        .iter()
                        .map(|a| format!("{} ({})", a.net, a.reason))
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            }
        ));
    }
    if reload {
        let o = sys::capture("systemctl", &["daemon-reload"]);
        if !o.ok {
            return Err(format!("systemctl daemon-reload: {}", o.stderr.trim()));
        }
    }
    if !isolated {
        crate::host::netns::host_down_if_unused()?;
    }
    // the LAN to try: the default gateway, else a private address; it must not be an exception
    let target = gw
        .into_iter()
        .chain(["10.255.255.1"
            .parse::<IpAddr>()
            .map_err(|e| e.to_string())?])
        .find(|ip| !allow.iter().any(|a| a.net.contains(*ip)))
        .ok_or("no address to try the lists with")?;
    let deny = text
        .lines()
        .filter_map(|l| l.strip_prefix("IPAddressDeny="))
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let allowed = text
        .lines()
        .filter_map(|l| l.strip_prefix("IPAddressAllow="))
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let bin = p.current_bin();
    let bin = if bin.is_file() {
        bin
    } else {
        std::env::current_exe().map_err(|e| e.to_string())?
    };
    let t = target.to_string();
    // first without the lists: the address must be reachable then, or the check cannot tell
    // the lists apart from something else on this host that refuses it (a firewall)
    let control = probe_unit(&bin, "control", &[], &["--allowed".into(), t.clone()]);
    if !control.ok {
        return Err(format!(
            "could not judge the access lists: {t} is refused even without them ({}), so a refusal would not show that they hold; no runner goes online",
            said(&control)
        ));
    }
    let mut props = vec![
        format!("IPAddressDeny={deny}"),
        format!("IPAddressAllow={allowed}"),
    ];
    if isolated {
        // as a runner runs: in a namespace of its own, with its table
        crate::host::netns::up(p, crate::host::netns::PROBE)?;
        props.push(format!(
            "NetworkNamespacePath=/run/netns/{}",
            crate::host::netns::name(crate::host::netns::PROBE)
        ));
        props.push(format!(
            "BindReadOnlyPaths={}:/etc/resolv.conf",
            crate::host::netns::dir().join("resolv.conf").display()
        ));
    }
    let mut args: Vec<String> = vec!["--denied".into(), t, "--allowed".into(), "127.0.0.1".into()];
    if isolated {
        // the way out through the bridge and NAT, and DNS through the gateway: a firewall that
        // drops forwarded traffic (ufw's, for one; Docker's is opened in its chain DOCKER-USER) would leave every job without the internet
        let target = crate::host::test_env("RUNYARD_NETCHECK_CONNECT")
            .unwrap_or_else(|| "api.github.com:443".into());
        if target != "none" {
            args.push("--connect".into());
            args.push(target);
        }
    }
    let o = probe_unit(&bin, "lists", &props, &args);
    if isolated {
        let _ = crate::host::netns::down(crate::host::netns::PROBE);
    }
    if o.ok {
        Ok(())
    } else if o.stdout.contains("NOT REACHED") {
        Err(format!(
            "jobs in their own networks (job-network isolated) do not get out ({}): something on this host drops forwarded traffic (a firewall's forward policy, such as ufw's?), so no runner goes online; let the traffic of the bridge ry0 through, or set job-network to shared for this host",
            said(&o)
        ))
    } else {
        Err(format!(
            "the access lists do not hold here ({}): jobs could reach the LAN, so no runner goes online",
            said(&o)
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges() {
        let n = Net::parse("198.51.100.50/24").unwrap();
        assert_eq!(n.to_string(), "198.51.100.0/24");
        assert!(n.contains("198.51.100.1".parse().unwrap()));
        assert!(!n.contains("198.51.101.1".parse().unwrap()));
        assert_eq!(
            Net::parse("192.0.2.10").unwrap().to_string(),
            "192.0.2.10/32"
        );
        assert_eq!(
            Net::parse("2001:db8::1/32").unwrap().to_string(),
            "2001:db8::/32"
        );
        assert!(Net::parse("192.0.2.0/33").is_none());
        assert!(Net::parse("example").is_none());
    }

    #[test]
    fn exceptions_need_a_reason() {
        let a = parse_allow("192.0.2.10/32:test-printer,2001:db8::/48:campus-mirror").unwrap();
        assert_eq!(a.len(), 2);
        assert_eq!(a[0].reason, "test-printer");
        assert_eq!(a[1].net.to_string(), "2001:db8::/48");
        assert_eq!(parse_allow("none"), Ok(vec![]));
        assert!(parse_allow("192.0.2.10/32").is_err());
        assert!(parse_allow("192.0.2.10/32:x").is_err());
        assert!(parse_allow("192.0.2.10/32:has space").is_err());
        assert!(parse_allow("0.0.0.0/0:everything").is_err());
        assert_eq!(
            parse_deny("198.51.100.0/24:campus").unwrap()[0]
                .net
                .to_string(),
            "198.51.100.0/24"
        );
        assert!(parse_deny("198.51.100.0/24").is_err());
        assert!(parse_deny("0.0.0.0/0:everything").is_err());
    }

    const ADDR: &str = r#"[{"ifindex":1,"ifname":"lo","addr_info":[{"family":"inet","local":"127.0.0.1","prefixlen":8,"scope":"host"},{"family":"inet","local":"198.51.100.1","prefixlen":32,"scope":"global"}]},
        {"ifindex":2,"ifname":"wlan0","addr_info":[{"family":"inet","local":"192.0.2.50","prefixlen":24,"scope":"global"},{"family":"inet6","local":"fe80::1","prefixlen":64,"scope":"link"},{"family":"inet6","local":"2001:db8:1::5","prefixlen":64,"scope":"global"}]}]"#;

    #[test]
    fn this_hosts_subnets() {
        let s: Vec<String> = subnets(ADDR).iter().map(Net::to_string).collect();
        assert_eq!(s, ["192.0.2.0/24", "2001:db8:1::/64"]);
        assert_eq!(
            gateways(r#"[{"dst":"default","gateway":"192.0.2.1","dev":"wlan0"}]"#),
            vec!["192.0.2.1".parse::<IpAddr>().unwrap()]
        );
        assert!(gateways("").is_empty());
    }

    #[test]
    fn the_lists() {
        let d = dropin(
            &subnets(ADDR),
            &parse_deny("198.51.100.0/24:campus").unwrap(),
            &parse_allow("192.0.2.10/32:test-printer").unwrap(),
        );
        assert!(d.contains("IPAddressDeny=10.0.0.0/8 172.16.0.0/12 192.168.0.0/16 100.64.0.0/10 fc00::/7 169.254.0.0/16 fe80::/10 224.0.0.0/4 ff00::/8 255.255.255.255/32 192.0.2.0/24 2001:db8:1::/64\n"));
        assert!(d.contains("IPAddressAllow=127.0.0.0/8 ::1/128\n"));
        assert!(d.contains("# 192.0.2.10/32: test-printer\nIPAddressAllow=192.0.2.10/32\n"));
        assert!(d.contains("# 198.51.100.0/24: campus\nIPAddressDeny=198.51.100.0/24\n"));
        // the lists are reset first, so that nothing from elsewhere adds to them
        assert!(d.contains("IPAddressDeny=\n") && d.contains("IPAddressAllow=\n"));
    }

    #[test]
    fn past_the_router() {
        let t = " 1?: [LOCALHOST]                      pmtu 1500\n 1:  192.0.2.1                                             3.384ms \n 1:  192.0.2.1                                             3.164ms \n 2:  100.64.0.1                                           3.9ms \n 3:  198.51.100.254                                        4.1ms \n 4:  no reply\n 5:  203.0.113.9                                           9.2ms \n     Too many hops: pmtu 1500\n     Resume: pmtu 1500 \n";
        let hops = parse_tracepath(t);
        assert_eq!(hops.len(), 4);
        let b: Vec<String> = beyond(&hops, &[Net::parse("192.0.2.0/24").unwrap()])
            .iter()
            .map(IpAddr::to_string)
            .collect();
        assert_eq!(b, ["198.51.100.254", "203.0.113.9"]);
    }

    #[test]
    fn a_datagram_to_localhost_goes_out() {
        assert_eq!(reach("127.0.0.1".parse().unwrap()), Reach::Sent);
    }

    #[test]
    fn states() {
        assert_eq!(parse_state("ok\n"), State::Ok);
        assert_eq!(parse_state("fail no bpf"), State::Fail("no bpf".into()));
        assert_eq!(parse_state(""), State::Unknown);
    }
}
