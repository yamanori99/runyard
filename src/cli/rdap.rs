//! Who holds an address, from RDAP (the registries' successor to whois): for `sync`, which
//! suggests `deny-networks` when a host's jobs reach addresses past its router that may be the
//! site's own network. Asked through rdap.org, which sends each address to its registry; an
//! answer is kept for 30 days under ~/.cache/runyard/rdap. Only this machine asks, never a host.

use crate::host::master::network::Net;
use std::net::IpAddr;
use std::path::PathBuf;

/// A block of addresses and who holds it, as the registry says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Block {
    pub nets: Vec<Net>,
    pub holder: String,
}

/// The smallest list of ranges that covers start..=end exactly.
pub fn ranges(start: IpAddr, end: IpAddr) -> Vec<Net> {
    let (bits, a, b) = match (start, end) {
        (IpAddr::V4(s), IpAddr::V4(e)) => {
            (32u32, u128::from(u32::from(s)), u128::from(u32::from(e)))
        }
        (IpAddr::V6(s), IpAddr::V6(e)) => (128u32, u128::from(s), u128::from(e)),
        _ => return vec![],
    };
    let mut out = vec![];
    let mut cur = a;
    while cur <= b && out.len() < 16 {
        // the largest aligned block at cur that ends within b
        let mut size = if cur == 0 {
            bits
        } else {
            cur.trailing_zeros().min(bits)
        };
        while size > 0
            && (size >= 128
                || cur
                    .checked_add((1u128 << size) - 1)
                    .is_none_or(|last| last > b))
        {
            size -= 1;
        }
        let prefix = u8::try_from(bits - size).unwrap_or(0);
        let addr = if bits == 32 {
            IpAddr::V4(std::net::Ipv4Addr::from(u32::try_from(cur).unwrap_or(0)))
        } else {
            IpAddr::V6(std::net::Ipv6Addr::from(cur))
        };
        out.push(Net::new(addr, prefix));
        let Some(next) = cur.checked_add(1u128 << size) else {
            break;
        };
        cur = next;
    }
    out
}

/// A registry's answer for an IP network object.
pub fn parse(json: &str) -> Result<Block, String> {
    let v: serde_json::Value =
        serde_json::from_str(json).map_err(|e| format!("not an RDAP answer: {e}"))?;
    let s = |k: &str| v.get(k).and_then(|x| x.as_str());
    let mut nets: Vec<Net> = v
        .get("cidr0_cidrs")
        .and_then(|c| c.as_array())
        .into_iter()
        .flatten()
        .filter_map(|c| {
            let a = c
                .get("v4prefix")
                .or_else(|| c.get("v6prefix"))
                .and_then(|a| a.as_str())?;
            let l = c.get("length").and_then(|l| l.as_u64())?;
            Net::parse(&format!("{a}/{l}"))
        })
        .collect();
    if nets.is_empty()
        && let (Some(a), Some(b)) = (
            s("startAddress").and_then(|a| a.parse().ok()),
            s("endAddress").and_then(|a| a.parse().ok()),
        )
    {
        nets = ranges(a, b);
    }
    if nets.is_empty() {
        return Err("the answer names no address range".into());
    }
    let registrant = v
        .get("entities")
        .and_then(|e| e.as_array())
        .into_iter()
        .flatten()
        .filter(|e| {
            e.get("roles")
                .and_then(|r| r.as_array())
                .is_some_and(|r| r.iter().any(|x| x.as_str() == Some("registrant")))
        })
        .find_map(|e| {
            e.pointer("/vcardArray/1")?
                .as_array()?
                .iter()
                .find(|p| p.get(0).and_then(|n| n.as_str()) == Some("fn"))?
                .get(3)?
                .as_str()
                .map(String::from)
        });
    let described = v
        .pointer("/remarks/0/description/0")
        .and_then(|d| d.as_str())
        .map(String::from);
    let holder = registrant
        .or(described)
        .or(s("name").map(String::from))
        .unwrap_or_else(|| "(the registry names no holder)".into());
    Ok(Block {
        nets,
        holder: holder.trim().to_string(),
    })
}

fn cache_dir() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CACHE_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))?;
    Some(base.join("runyard").join("rdap"))
}

const KEEP_SECS: u64 = 30 * 24 * 3600;

/// Who holds `ip`: from the cache, else asked of rdap.org (10 s at most).
pub fn lookup(ip: IpAddr) -> Result<Block, String> {
    let file = cache_dir().map(|d| d.join(format!("{ip}.json").replace(':', "_")));
    if let Some(f) = &file
        && let Ok(m) = std::fs::metadata(f)
        && m.modified()
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|a| a.as_secs() < KEEP_SECS)
        && let Ok(t) = std::fs::read_to_string(f)
        && let Ok(b) = parse(&t)
    {
        return Ok(b);
    }
    if !crate::sys::have("curl") {
        return Err("curl is not installed".into());
    }
    let o = crate::sys::capture(
        "curl",
        &[
            "-sSfL",
            "-m",
            "10",
            "-H",
            "Accept: application/rdap+json",
            &format!("https://rdap.org/ip/{ip}"),
        ],
    );
    if !o.ok {
        return Err(format!("rdap.org did not answer ({})", o.stderr.trim()));
    }
    let b = parse(&o.stdout)?;
    if let Some(f) = &file {
        if let Some(d) = f.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        let _ = std::fs::write(f, &o.stdout);
    }
    Ok(b)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn n(v: &[Net]) -> Vec<String> {
        v.iter().map(Net::to_string).collect()
    }

    #[test]
    fn ranges_of_a_block() {
        let r = |a: &str, b: &str| n(&ranges(a.parse().unwrap(), b.parse().unwrap()));
        assert_eq!(r("198.51.100.0", "198.51.100.255"), ["198.51.100.0/24"]);
        assert_eq!(
            r("198.51.100.0", "198.51.101.127"),
            ["198.51.100.0/24", "198.51.101.0/25"]
        );
        assert_eq!(
            r("2001:db8::", "2001:db8:ffff:ffff:ffff:ffff:ffff:ffff"),
            ["2001:db8::/32"]
        );
        assert!(r("198.51.100.0", "2001:db8::").is_empty());
    }

    #[test]
    fn an_answer() {
        let b = parse(r#"{"objectClassName":"ip network","startAddress":"198.51.100.0","endAddress":"198.51.100.255","name":"EXAMPLE-NET","entities":[{"roles":["registrant"],"vcardArray":["vcard",[["version",{},"text","4.0"],["fn",{},"text","Example University"]]]}]}"#).unwrap();
        assert_eq!(n(&b.nets), ["198.51.100.0/24"]);
        assert_eq!(b.holder, "Example University");
        let b = parse(r#"{"cidr0_cidrs":[{"v4prefix":"203.0.113.0","length":24}],"name":"EXAMPLE-NET","remarks":[{"description":["Example Campus Network"]}]}"#).unwrap();
        assert_eq!(n(&b.nets), ["203.0.113.0/24"]);
        assert_eq!(b.holder, "Example Campus Network");
        assert!(parse("{}").is_err());
        assert!(parse("<html>").is_err());
    }
}
