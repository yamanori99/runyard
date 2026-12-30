//! A network of its own for each runner (setting `job-network = isolated`, the default).
//!
//! With the setting, each runner unit runs in a network namespace of its own: its 127.0.0.1 is
//! its own (a test's own server is reached as before, the host's services are not), and it goes
//! out through a bridge on the host and NAT only. The access lists of network.rs still apply
//! (eBPF on the unit's cgroup); in the namespace, an nftables table refuses the same ranges first,
//! at once and on record, so that a job's connection to a denied address fails fast instead of
//! waiting for a TCP timeout, and the job's log can say what was refused.
//!
//!   ry0 (bridge, 10.237.0.1/24)        the runners' gateway; from it only DNS (53) reaches the host
//!   /run/netns/ry-<key>                 a runner's namespace (`ip netns`), with eth0 10.237.0.<n>
//!   ryv<n>                              its other end on the bridge (isolated from the other ports)
//!   /run/runyard-netns/resolv.conf      the namespaces' resolv.conf: the stub of systemd-resolved
//!                                       on the gateway (DNSStubListenerExtra)
//!   /run/runyard-netns/index/<key>      <n>, the runner's number on the bridge
//!   /etc/sysctl.d/60-runyard.conf       IPv4 forwarding (for the NAT)
//!   /etc/systemd/resolved.conf.d/runyard.conf
//!   iptables DOCKER-USER                where Docker runs: two rules that let the runners out
//!
//! runyard-netns@<key>.service makes a runner's namespace (`host netns up`), before the runner
//! starts; the runners require it through the template's drop-in isolated.conf, which
//! `host network-check` writes when the setting is isolated and removes otherwise.

use crate::host::{Paths, mkdir_mode, write_atomic};
use crate::sys;
use std::fs;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};

pub const BRIDGE: &str = "ry0";
pub const GATEWAY: Ipv4Addr = Ipv4Addr::new(10, 237, 0, 1);
pub const PREFIX: u8 = 24;
/// The namespace `host network-check` tries the lists in.
pub const PROBE: &str = "probe";
const SYSCTL: &str = "/etc/sysctl.d/60-runyard.conf";
const RESOLVED: &str = "/etc/systemd/resolved.conf.d/runyard.conf";
/// The file of the template's drop-in that puts the runners in their namespaces.
pub const DROPIN: &str = "isolated.conf";

/// Why the runners' network cannot be used on this host: an interface other than runyard's own
/// has an address in it, or a route other than the bridge's leads into it (`ip -j addr show`,
/// `ip -j route show`). With the bridge up, the host itself would lose its way to those
/// addresses, and jobs would reach the bridge instead of them. None: nothing in the way.
pub fn clash(addr_json: &str, route_json: &str) -> Option<String> {
    let ours = ipnet::Ipv4Net::new(GATEWAY, PREFIX).ok()?.trunc();
    let own = |dev: &str| dev == BRIDGE || dev.starts_with("ryv");
    let overlaps = |n: &ipnet::Ipv4Net| n.contains(&ours.network()) || ours.contains(&n.network());
    let why = |what: String| {
        format!(
            "job-network isolated gives the runners addresses in {ours}, and {what}. That range is fixed in this version, so isolated cannot be used on this network: set job-network to shared for this host"
        )
    };
    let v: serde_json::Value = serde_json::from_str(addr_json).unwrap_or_default();
    for i in v.as_array().into_iter().flatten() {
        let dev = i.get("ifname").and_then(|n| n.as_str()).unwrap_or("");
        if own(dev) {
            continue;
        }
        for a in i
            .get("addr_info")
            .and_then(|a| a.as_array())
            .into_iter()
            .flatten()
        {
            let net = a
                .get("local")
                .and_then(|l| l.as_str())
                .and_then(|l| l.parse::<Ipv4Addr>().ok())
                .zip(
                    a.get("prefixlen")
                        .and_then(|p| p.as_u64())
                        .and_then(|p| u8::try_from(p).ok()),
                )
                .and_then(|(ip, p)| ipnet::Ipv4Net::new(ip, p).ok());
            if let Some(n) = net.filter(|n| overlaps(&n.trunc())) {
                return Some(why(format!(
                    "this host's interface {dev} has {n} in the same range"
                )));
            }
        }
    }
    let v: serde_json::Value = serde_json::from_str(route_json).unwrap_or_default();
    for r in v.as_array().into_iter().flatten() {
        let dev = r.get("dev").and_then(|n| n.as_str()).unwrap_or("");
        let dst = r.get("dst").and_then(|d| d.as_str()).unwrap_or("");
        if own(dev) || dst == "default" {
            continue;
        }
        let net = dst.parse::<ipnet::Ipv4Net>().ok().or_else(|| {
            dst.parse::<Ipv4Addr>()
                .ok()
                .and_then(|ip| ipnet::Ipv4Net::new(ip, 32).ok())
        });
        if let Some(n) = net.filter(|n| overlaps(&n.trunc())) {
            return Some(why(format!(
                "this host has a route to {n} in the same range{}",
                if dev.is_empty() {
                    String::new()
                } else {
                    format!(" (through {dev})")
                }
            )));
        }
    }
    None
}

pub fn dir() -> PathBuf {
    crate::host::test_env("RUNYARD_NETNS_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/run/runyard-netns"))
}

/// Is the setting job-network isolated?
pub fn isolated(conf: &sys::Conf) -> bool {
    crate::config::key("job-network")
        .is_ok_and(|k| crate::config::effective(conf, k).0 == "isolated")
}

pub fn name(key: &str) -> String {
    format!("ry-{key}")
}

fn valid(key: &str) -> bool {
    key == PROBE || crate::target::valid_key(key)
}

/// The template's drop-in for isolated runners.
pub fn dropin() -> String {
    format!(
        "# runyard: job-network = isolated (src/host/netns.rs). Written by runyard; changes are replaced.\n[Unit]\nRequires=runyard-netns@%i.service\nAfter=runyard-netns@%i.service\n[Service]\nNetworkNamespacePath=/run/netns/ry-%i\nBindReadOnlyPaths={}:/etc/resolv.conf\n",
        dir().join("resolv.conf").display()
    )
}

/// The namespaces' resolv.conf: the gateway's stub, with the host's search domains and options.
pub fn resolv(stub: &str) -> String {
    let mut s = format!(
        "# runyard: the DNS stub of systemd-resolved on the runners' gateway\nnameserver {GATEWAY}\n"
    );
    for l in stub.lines() {
        if l.starts_with("search ") || l.starts_with("options ") {
            s.push_str(l);
            s.push('\n');
        }
    }
    s
}

/// The host's table: the gateway answers DNS only; the runners' traffic is forwarded out and
/// back, never between them; out through NAT. `router`: whether this host forwarded before
/// runyard turned forwarding on, or runs Docker (else nothing else is forwarded).
pub fn host_rules(router: bool) -> String {
    let net = format!("{GATEWAY}/{PREFIX}");
    format!(
        "table inet runyard
destroy table inet runyard
table inet runyard {{
\tchain input {{
\t\ttype filter hook input priority filter; policy accept;
\t\tiifname \"{BRIDGE}\" ip daddr {GATEWAY} meta l4proto {{ tcp, udp }} th dport 53 accept
\t\tiifname \"{BRIDGE}\" counter drop
\t}}
\tchain forward {{
\t\ttype filter hook forward priority filter; policy accept;
\t\tiifname \"{BRIDGE}\" oifname \"{BRIDGE}\" counter drop
\t\tiifname \"{BRIDGE}\" ip saddr {net} accept
\t\toifname \"{BRIDGE}\" ct state established,related accept
\t\toifname \"{BRIDGE}\" counter drop
\t\tiifname \"{BRIDGE}\" counter drop
{}\t}}
\tchain postrouting {{
\t\ttype nat hook postrouting priority srcnat; policy accept;
\t\tip saddr {net} oifname != \"{BRIDGE}\" masquerade
\t}}
}}
",
        if router { "" } else { "\t\tcounter drop\n" }
    )
}

/// A namespace's table: what the access lists deny is refused at once (not left to time out)
/// and recorded in the set "refused" (address and port, for the job's log); what they allow
/// (and the gateway, for DNS) goes out. `deny` and `allow` are the ranges of network.conf.
pub fn ns_rules(deny: &[String], allow: &[String]) -> String {
    let (d4, d6) = split(deny);
    let (mut a4, a6) = split(allow);
    a4.push(format!("{GATEWAY}/32"));
    let set = |name: &str, ty: &str, els: &[String]| {
        format!(
            "\tset {name} {{\n\t\ttype {ty}; flags interval; auto-merge;\n{}\t}}\n",
            if els.is_empty() {
                String::new()
            } else {
                format!("\t\telements = {{ {} }}\n", els.join(", "))
            }
        )
    };
    format!(
        "table inet runyard
destroy table inet runyard
table inet runyard {{
{}{}{}{}\tset refused {{
\t\ttype ipv4_addr . inet_service; flags dynamic, timeout; timeout 1d; size 256;
\t}}
\tset refused6 {{
\t\ttype ipv6_addr . inet_service; flags dynamic, timeout; timeout 1d; size 256;
\t}}
\tchain output {{
\t\ttype filter hook output priority filter; policy accept;
\t\toifname \"lo\" accept
\t\tip daddr @allow accept
\t\tip6 daddr @allow6 accept
\t\tip daddr @deny meta l4proto {{ tcp, udp }} update @refused {{ ip daddr . th dport }}
\t\tip6 daddr @deny6 meta l4proto {{ tcp, udp }} update @refused6 {{ ip6 daddr . th dport }}
\t\tip daddr @deny counter reject with icmpx admin-prohibited
\t\tip6 daddr @deny6 counter reject with icmpx admin-prohibited
\t}}
}}
",
        set("deny", "ipv4_addr", &d4),
        set("deny6", "ipv6_addr", &d6),
        set("allow", "ipv4_addr", &a4),
        set("allow6", "ipv6_addr", &a6),
    )
}

fn split(ranges: &[String]) -> (Vec<String>, Vec<String>) {
    let mut v4 = Vec::new();
    let mut v6 = Vec::new();
    for r in ranges {
        if r.contains(':') {
            v6.push(r.clone());
        } else {
            v4.push(r.clone());
        }
    }
    (v4, v6)
}

/// The ranges of the access lists' drop-in: (denied, allowed).
pub fn lists(network_conf: &str) -> (Vec<String>, Vec<String>) {
    let words = |key: &str| -> Vec<String> {
        network_conf
            .lines()
            .filter_map(|l| l.strip_prefix(key))
            .flat_map(|l| l.split_whitespace().map(String::from))
            .collect()
    };
    (words("IPAddressDeny="), words("IPAddressAllow="))
}

/// The number on the bridge of `key`: its record, or the lowest free one (2..=254).
fn index(key: &str) -> Result<u8, String> {
    let d = dir().join("index");
    mkdir_mode(&d, 0o755).map_err(|e| e.to_string())?;
    let f = d.join(key);
    if let Some(n) = fs::read_to_string(&f)
        .ok()
        .and_then(|t| t.trim().parse::<u8>().ok())
    {
        return Ok(n);
    }
    let used: Vec<u8> = fs::read_dir(&d)
        .map_err(|e| e.to_string())?
        .flatten()
        .filter_map(|e| fs::read_to_string(e.path()).ok()?.trim().parse().ok())
        .collect();
    let n = (2..=254u8)
        .find(|n| !used.contains(n))
        .ok_or("no free address on the runners' bridge (253 runners)")?;
    write_atomic(&f, format!("{n}\n").as_bytes(), 0o644).map_err(|e| e.to_string())?;
    Ok(n)
}

fn run(prog: &str, args: &[&str]) -> Result<String, String> {
    let o = sys::capture(prog, args);
    if o.ok {
        Ok(o.stdout)
    } else {
        Err(format!("{prog} {}: {}", args.join(" "), o.stderr.trim()))
    }
}

fn nft_file(ns: Option<&str>, path: &Path, text: &str) -> Result<(), String> {
    write_atomic(path, text.as_bytes(), 0o644).map_err(|e| e.to_string())?;
    let p = path.display().to_string();
    match ns {
        None => run("nft", &["-f", &p]),
        Some(n) => run("ip", &["netns", "exec", n, "nft", "-f", &p]),
    }
    .map(|_| ())
}

/// Write `text` to `path` if it differs; whether it did.
fn put(path: &Path, text: &str) -> Result<bool, String> {
    if fs::read_to_string(path).ok().as_deref() == Some(text) {
        return Ok(false);
    }
    if let Some(d) = path.parent() {
        mkdir_mode(d, 0o755).map_err(|e| e.to_string())?;
    }
    write_atomic(path, text.as_bytes(), 0o644)
        .map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    Ok(true)
}

/// The MTU of the interface of the default route (1500 if it cannot be told).
fn uplink_mtu() -> u32 {
    let route = sys::capture("ip", &["-j", "route", "get", "192.0.2.1"]).stdout;
    let dev = serde_json::from_str::<serde_json::Value>(&route)
        .ok()
        .and_then(|v| v.get(0)?.get("dev")?.as_str().map(String::from));
    dev.and_then(|d| {
        let l = sys::capture("ip", &["-j", "link", "show", "dev", &d]).stdout;
        serde_json::from_str::<serde_json::Value>(&l)
            .ok()?
            .get(0)?
            .get("mtu")?
            .as_u64()
    })
    .and_then(|m| u32::try_from(m).ok())
    .unwrap_or(1500)
}

/// The bridge, forwarding, the host's table and the DNS stub on the gateway.
fn host_side(p: &Paths) -> Result<(), String> {
    // the runners' subnet must not be one this host is on already
    let addrs = run("ip", &["-j", "addr", "show"])?;
    let ours = crate::host::master::network::Net::parse(&format!("{GATEWAY}/{PREFIX}"))
        .ok_or("bad subnet")?;
    let clash = serde_json::from_str::<serde_json::Value>(&addrs)
        .ok()
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default()
        .into_iter()
        .filter(|i| i.get("ifname").and_then(|n| n.as_str()) != Some(BRIDGE))
        .flat_map(|i| {
            i.get("addr_info")
                .and_then(|a| a.as_array().cloned())
                .unwrap_or_default()
        })
        .filter_map(|a| a.get("local")?.as_str()?.parse::<std::net::IpAddr>().ok())
        .find(|ip| ours.contains(*ip));
    if let Some(ip) = clash {
        return Err(format!(
            "this host is on the runners' subnet {ours} already ({ip}); job-network isolated cannot be used here"
        ));
    }
    if sys::capture("ip", &["link", "show", "dev", BRIDGE]).ok {
        // made before
    } else {
        run("ip", &["link", "add", BRIDGE, "type", "bridge"])?;
    }
    run(
        "ip",
        &[
            "addr",
            "replace",
            &format!("{GATEWAY}/{PREFIX}"),
            "dev",
            BRIDGE,
        ],
    )?;
    run("ip", &["link", "set", BRIDGE, "up"])?;
    // forwarding: was this host a router before runyard? (asked once, kept) Or does it run a
    // container engine that forwards for its own networks, as Docker installed after it: asked at
    // every start, so that the host's table does not drop what the engine forwards.
    let mark = p.var_lib.join("netns-router");
    let router = match fs::read_to_string(&mark) {
        Ok(t) => t.trim() == "yes",
        Err(_) => {
            let was = fs::read_to_string("/proc/sys/net/ipv4/ip_forward")
                .map(|t| t.trim() == "1")
                .unwrap_or(false);
            put(&mark, if was { "yes\n" } else { "no\n" })?;
            was
        }
    } || docker_forwards();
    put(
        Path::new(SYSCTL),
        "# runyard: job-network isolated goes out through NAT (src/host/netns.rs)\nnet.ipv4.ip_forward = 1\n",
    )?;
    run("sysctl", &["-q", "-w", "net.ipv4.ip_forward=1"])?;
    nft_file(None, &dir().join("host.nft"), &host_rules(router))?;
    docker_user(true)?;
    if put(
        Path::new(RESOLVED),
        &format!(
            "# runyard: the runners' DNS (src/host/netns.rs)\n[Resolve]\nDNSStubListenerExtra={GATEWAY}\n"
        ),
    )? {
        run("systemctl", &["restart", "systemd-resolved.service"])?;
    }
    let stub = fs::read_to_string("/run/systemd/resolve/stub-resolv.conf").unwrap_or_default();
    put(&dir().join("resolv.conf"), &resolv(&stub))?;
    Ok(())
}

/// Docker forwards for its own networks (it turns forwarding on itself): its chain DOCKER-USER
/// is there, or its service is set to start (before boot it has not made its chains yet).
fn docker_forwards() -> bool {
    sys::capture("iptables", &["-S", "DOCKER-USER"]).ok
        || ["docker.service", "docker.socket"]
            .iter()
            .any(|u| sys::capture("systemctl", &["is-enabled", "-q", u]).ok)
}

/// Docker sets the forward policy of iptables to drop, and a drop in any table is final: where
/// its chain DOCKER-USER (the one Docker leaves to the host's own rules) exists, the runners'
/// traffic is accepted there too, out from the bridge and the answers back (`on`), or those
/// rules are taken away (`!on`). The namespaces' own tables still refuse what jobs may not reach.
fn docker_user(on: bool) -> Result<(), String> {
    if !sys::capture("iptables", &["-S", "DOCKER-USER"]).ok {
        return Ok(());
    }
    let rules: [&[&str]; 2] = [
        &["-i", BRIDGE, "-j", "ACCEPT"],
        &[
            "-o",
            BRIDGE,
            "-m",
            "conntrack",
            "--ctstate",
            "ESTABLISHED,RELATED",
            "-j",
            "ACCEPT",
        ],
    ];
    for r in rules {
        let with = |op: &'static str| -> Vec<&'static str> {
            let mut a = vec![op, "DOCKER-USER"];
            a.extend_from_slice(r);
            a
        };
        let present = sys::capture("iptables", &with("-C")).ok;
        if on && !present {
            run("iptables", &with("-I"))?;
        } else if !on && present {
            run("iptables", &with("-D"))?;
        }
    }
    Ok(())
}

/// `host netns up KEY`: the runner's namespace, made if missing and brought to this release's
/// state (addresses, route, table from the access lists).
pub fn up(p: &Paths, key: &str) -> Result<(), String> {
    if !valid(key) {
        return Err(format!("not a runner key: {key}"));
    }
    mkdir_mode(&dir(), 0o755).map_err(|e| e.to_string())?;
    let _lock = crate::host::master::seats::lock(&dir()).ok_or("cannot lock /run/runyard-netns")?;
    let conf_path = p
        .systemd_dir
        .join(format!("{}.d", crate::host::embedded::TEMPLATE_UNIT_NAME))
        .join("network.conf");
    let conf = fs::read_to_string(&conf_path).map_err(|e| {
        format!(
            "cannot read {}: {e} (runyard host network-check writes it)",
            conf_path.display()
        )
    })?;
    let (deny, allow) = lists(&conf);
    if deny.is_empty() {
        return Err(format!("{} denies nothing", conf_path.display()));
    }
    host_side(p)?;
    let n = index(key)?;
    let ns = name(key);
    let veth = format!("ryv{n}");
    let fresh = !Path::new("/run/netns").join(&ns).exists();
    if fresh {
        let _ = sys::capture("ip", &["link", "del", &veth]);
        run("ip", &["netns", "add", &ns])?;
        run(
            "ip",
            &[
                "link", "add", &veth, "type", "veth", "peer", "name", "eth0", "netns", &ns,
            ],
        )?;
    }
    let mtu = uplink_mtu().to_string();
    run(
        "ip",
        &["link", "set", &veth, "master", BRIDGE, "mtu", &mtu, "up"],
    )?;
    // no runner reaches another on the bridge
    run("bridge", &["link", "set", "dev", &veth, "isolated", "on"])?;
    let inside = |args: &[&str]| -> Result<String, String> {
        let mut a = vec!["netns", "exec", ns.as_str()];
        a.extend_from_slice(args);
        run("ip", &a)
    };
    inside(&["ip", "link", "set", "lo", "up"])?;
    inside(&["ip", "link", "set", "eth0", "mtu", &mtu, "up"])?;
    inside(&[
        "ip",
        "addr",
        "replace",
        &format!("10.237.0.{n}/{PREFIX}"),
        "dev",
        "eth0",
    ])?;
    inside(&[
        "ip",
        "route",
        "replace",
        "default",
        "via",
        &GATEWAY.to_string(),
    ])?;
    nft_file(
        Some(&ns),
        &dir().join(format!("{ns}.nft")),
        &ns_rules(&deny, &allow),
    )?;
    Ok(())
}

/// `host netns down KEY`: remove the runner's namespace (its link goes with it) and its number.
pub fn down(key: &str) -> Result<(), String> {
    if !valid(key) {
        return Err(format!("not a runner key: {key}"));
    }
    let _lock = crate::host::master::seats::lock(&dir()).ok_or("cannot lock /run/runyard-netns")?;
    let ns = name(key);
    if Path::new("/run/netns").join(&ns).exists() {
        run("ip", &["netns", "del", &ns])?;
    }
    let _ = fs::remove_file(dir().join("index").join(key));
    let _ = fs::remove_file(dir().join(format!("{ns}.nft")));
    Ok(())
}

/// Write the template's drop-in isolated.conf when `isolated`, remove it otherwise; whether it
/// changed (systemd is to be reloaded).
pub fn place_dropin(p: &Paths, isolated: bool) -> Result<bool, String> {
    let f = p
        .systemd_dir
        .join(format!("{}.d", crate::host::embedded::TEMPLATE_UNIT_NAME))
        .join(DROPIN);
    if isolated {
        put(&f, &dropin())
    } else if f.exists() {
        fs::remove_file(&f).map_err(|e| format!("cannot remove {}: {e}", f.display()))?;
        Ok(true)
    } else {
        Ok(false)
    }
}

/// With job-network shared again: once no runner's namespace is left, take away the bridge,
/// the host's table, the DNS stub on the gateway and forwarding (unless this host forwarded
/// before runyard). A runner still in its namespace keeps it until it stops (the runner's
/// next start is on the host's network).
pub fn host_down_if_unused() -> Result<(), String> {
    let left = fs::read_dir("/run/netns")
        .map(|rd| {
            rd.flatten()
                .any(|e| e.file_name().to_string_lossy().starts_with("ry-"))
        })
        .unwrap_or(false);
    if left || !sys::capture("ip", &["link", "show", "dev", BRIDGE]).ok {
        return Ok(());
    }
    let _ = sys::capture("nft", &["destroy", "table", "inet", "runyard"]);
    docker_user(false)?;
    let _ = sys::capture("ip", &["link", "del", BRIDGE]);
    if Path::new(RESOLVED).exists() {
        fs::remove_file(RESOLVED).map_err(|e| e.to_string())?;
        run("systemctl", &["try-restart", "systemd-resolved.service"])?;
    }
    if Path::new(SYSCTL).exists() {
        fs::remove_file(SYSCTL).map_err(|e| e.to_string())?;
        let router = fs::read_to_string(crate::host::Paths::get().var_lib.join("netns-router"))
            .map(|t| t.trim() == "yes")
            .unwrap_or(true)
            || docker_forwards();
        if !router {
            run("sysctl", &["-q", "-w", "net.ipv4.ip_forward=0"])?;
        }
    }
    let _ = fs::remove_dir_all(dir());
    Ok(())
}

/// The file in which runyard-master leaves what the namespace of `key` refused, for the
/// job-completed hook (which runs as the runner's user and cannot ask nftables).
pub fn refused_file(key: &str) -> PathBuf {
    dir().join(format!("refused.{key}"))
}

/// For runyard-master, every few seconds: what each runner's namespace refused so far, into
/// its file (a namespace is new at each start of its runner, so this is the current job's).
pub fn record_refused() {
    let Ok(rd) = fs::read_dir(dir().join("index")) else {
        return;
    };
    for e in rd.flatten() {
        let key = e.file_name().to_string_lossy().into_owned();
        if key == PROBE || !valid(&key) {
            continue;
        }
        let r = refused(&key);
        let f = refused_file(&key);
        if r.is_empty() {
            let _ = fs::remove_file(&f);
        } else {
            let _ = put(&f, &format!("{}\n", r.join("\n")));
        }
    }
}

/// The job's log line for what its namespace refused (None if nothing).
pub fn refused_line(text: &str) -> Option<String> {
    let all: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if all.is_empty() {
        return None;
    }
    let shown: Vec<&str> = all.iter().take(8).copied().collect();
    let more = all.len() - shown.len();
    Some(format!(
        "::warning title=runyard refused connections::{}{}: this host lets jobs reach the internet only, not the LAN or the ranges its settings deny (doctor names them); a job's localhost is its own",
        shown.join(", "),
        if more > 0 {
            format!(" and {more} more")
        } else {
            String::new()
        }
    ))
}

/// What the namespace of `key` refused: "address:port" each (empty if none or no namespace).
pub fn refused(key: &str) -> Vec<String> {
    let ns = name(key);
    let mut all = Vec::new();
    for set in ["refused", "refused6"] {
        let o = sys::capture(
            "ip",
            &[
                "netns", "exec", &ns, "nft", "-j", "list", "set", "inet", "runyard", set,
            ],
        );
        if o.ok {
            all.extend(parse_refused(&o.stdout));
        }
    }
    all
}

/// The elements of `nft -j list set`: "address:port" (IPv6 in brackets).
pub fn parse_refused(json: &str) -> Vec<String> {
    let v: serde_json::Value = match serde_json::from_str(json) {
        Ok(v) => v,
        Err(_) => return Vec::new(),
    };
    let mut out = Vec::new();
    for item in v
        .get("nftables")
        .and_then(|n| n.as_array())
        .into_iter()
        .flatten()
    {
        let Some(elems) = item
            .get("set")
            .and_then(|s| s.get("elem"))
            .and_then(|e| e.as_array())
        else {
            continue;
        };
        for e in elems {
            // {"concat": [addr, port]}, or {"elem": {"val": {"concat": ...}, "expires": ...}}
            let c = e
                .get("concat")
                .or_else(|| e.get("elem")?.get("val")?.get("concat"));
            if let Some([a, port]) = c.and_then(|c| c.as_array()).map(Vec::as_slice)
                && let (Some(a), Some(port)) = (a.as_str(), port.as_u64())
            {
                out.push(if a.contains(':') {
                    format!("[{a}]:{port}")
                } else {
                    format!("{a}:{port}")
                });
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_runner_has_a_network_of_its_own_unless_the_host_says_shared() {
        let of = |text: &str| isolated(&sys::Conf::parse(text));
        assert!(of(""));
        assert!(of("RUNYARD_JOB_NETWORK=isolated\n"));
        assert!(!of("RUNYARD_JOB_NETWORK=shared\n"));
    }

    #[test]
    fn the_runners_range_must_not_be_one_the_host_uses_or_reaches() {
        // the addresses are made from the gateway's, so that no site's own appears here
        let [a, b, c, _] = GATEWAY.octets();
        let ours = format!("{a}.{b}.{c}.0/{PREFIX}");
        // a host on another network, with the bridge and a runner's link up: nothing in the way
        let addrs = format!(
            r#"[
            {{"ifname":"lo","addr_info":[{{"local":"127.0.0.1","prefixlen":8,"scope":"host"}}]}},
            {{"ifname":"eth0","addr_info":[{{"local":"192.0.2.10","prefixlen":24,"scope":"global"}},
                                          {{"local":"2001:db8::10","prefixlen":64,"scope":"global"}}]}},
            {{"ifname":"ry0","addr_info":[{{"local":"{GATEWAY}","prefixlen":{PREFIX},"scope":"global"}}]}},
            {{"ifname":"ryv3","addr_info":[]}}
        ]"#
        );
        let routes = format!(
            r#"[
            {{"dst":"default","gateway":"192.0.2.1","dev":"eth0"}},
            {{"dst":"192.0.2.0/24","dev":"eth0"}},
            {{"dst":"{ours}","dev":"ry0"}}
        ]"#
        );
        assert_eq!(clash(&addrs, &routes), None);
        assert_eq!(clash("", ""), None);
        // the host's own interface is in the range, or in a wider one that holds it
        for (local, prefix) in [
            (format!("{a}.{b}.{c}.50"), 24),
            (format!("{a}.{b}.{c}.200"), 25),
            (format!("{a}.200.0.5"), 8),
        ] {
            let json = format!(
                r#"[{{"ifname":"eth0","addr_info":[{{"local":"{local}","prefixlen":{prefix},"scope":"global"}}]}}]"#
            );
            let e = clash(&json, "[]").unwrap_or_default();
            assert!(
                e.contains(&format!(
                    "interface eth0 has {local}/{prefix} in the same range"
                )) && e.contains(&ours)
                    && e.contains("set job-network to shared"),
                "{e}"
            );
        }
        // a neighbouring range is not in the way
        let near = format!(
            r#"[{{"ifname":"eth0","addr_info":[{{"local":"{a}.{b}.{}.5","prefixlen":24,"scope":"global"}}]}}]"#,
            c + 1
        );
        assert_eq!(clash(&near, "[]"), None);
        // a route into the range that is not the bridge's (a VPN, a static route), also to one
        // address of it
        for dst in [
            format!("{a}.{b}.0.0/16"),
            format!("{a}.{b}.{c}.64/26"),
            format!("{a}.{b}.{c}.9"),
        ] {
            let r = format!(
                r#"[{{"dst":"default","gateway":"192.0.2.1","dev":"eth0"}},{{"dst":"{dst}","gateway":"192.0.2.254","dev":"tun0"}}]"#
            );
            let e = clash("[]", &r).unwrap_or_default();
            assert!(
                e.contains(&format!("has a route to {a}.{b}.")) && e.contains("(through tun0)"),
                "{dst}: {e}"
            );
        }
    }

    #[test]
    fn resolv_keeps_search_and_options() {
        let r =
            resolv("# stub\nnameserver 127.0.0.53\noptions edns0 trust-ad\nsearch example.org\n");
        assert_eq!(
            r.lines()
                .filter(|l| !l.starts_with('#'))
                .collect::<Vec<_>>(),
            [
                "nameserver 10.237.0.1",
                "options edns0 trust-ad",
                "search example.org"
            ]
        );
    }

    #[test]
    fn lists_from_the_dropin() {
        let (d, a) = lists(
            "[Service]\nIPAddressDeny=\nIPAddressDeny=10.0.0.0/8 fc00::/7\n# x\nIPAddressDeny=192.0.2.0/24\nIPAddressAllow=\nIPAddressAllow=127.0.0.0/8 ::1/128\n",
        );
        assert_eq!(d, ["10.0.0.0/8", "fc00::/7", "192.0.2.0/24"]);
        assert_eq!(a, ["127.0.0.0/8", "::1/128"]);
    }

    #[test]
    fn namespace_rules_allow_the_gateway_and_refuse_the_rest_at_once() {
        let r = ns_rules(
            &["10.0.0.0/8".into(), "fc00::/7".into()],
            &["127.0.0.0/8".into(), "::1/128".into()],
        );
        assert!(r.contains("elements = { 10.0.0.0/8 }"));
        assert!(r.contains("elements = { fc00::/7 }"));
        assert!(r.contains("elements = { 127.0.0.0/8, 10.237.0.1/32 }"));
        let allow = r.find("@allow accept").unwrap_or(usize::MAX);
        let reject = r.find("reject").unwrap_or(0);
        assert!(allow < reject);
    }

    #[test]
    fn host_rules_forward_only_the_runners_unless_a_router() {
        assert!(host_rules(false).contains("\t\tcounter drop\n\t}"));
        assert!(!host_rules(true).contains("\t\tcounter drop\n\t}"));
        assert!(host_rules(true).contains("th dport 53 accept"));
    }

    #[test]
    fn refused_in_one_line() {
        assert_eq!(refused_line(""), None);
        let l = refused_line("192.0.2.7:22\n198.51.100.1:80\n").unwrap_or_default();
        assert!(l.starts_with(
            "::warning title=runyard refused connections::192.0.2.7:22, 198.51.100.1:80: "
        ));
        let many: String = (1..=10).map(|i| format!("192.0.2.{i}:22\n")).collect();
        assert!(
            refused_line(&many)
                .unwrap_or_default()
                .contains("192.0.2.8:22 and 2 more")
        );
    }

    #[test]
    fn refused_elements() {
        let j = r#"{"nftables":[{"metainfo":{}},{"set":{"name":"refused","elem":[{"elem":{"val":{"concat":["192.0.2.7",22]},"expires":80000}},{"concat":["198.51.100.1",80]}]}}]}"#;
        assert_eq!(parse_refused(j), ["192.0.2.7:22", "198.51.100.1:80"]);
        let j6 = r#"{"nftables":[{"set":{"elem":[{"concat":["2001:db8::1",443]}]}}]}"#;
        assert_eq!(parse_refused(j6), ["[2001:db8::1]:443"]);
    }
}
