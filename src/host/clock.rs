//! The host clock. A wrong clock makes GitHub reject the runner's sign-in (its OAuth client
//! assertion carries timestamps), and the runner then reports "The runner registration has been
//! deleted from the server" and stops for good. Machines that came from Windows often keep the
//! hardware clock in local time, so Linux starts hours off until network time corrects it.

use crate::sys;
use std::time::{SystemTime, UNIX_EPOCH};

/// Largest difference from GitHub's clock that is treated as fine.
pub const MAX_SKEW_SECS: i64 = 60;

/// Seconds since the epoch for an HTTP date such as "Thu, 11 Dec 2026 09:31:00 GMT".
pub fn parse_http_date(s: &str) -> Option<i64> {
    let parts: Vec<&str> = s.split_whitespace().collect();
    let [_, day, month, year, time, "GMT"] = parts.as_slice() else {
        return None;
    };
    let day: i64 = day.parse().ok()?;
    let month = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ]
    .iter()
    .position(|m| m == month)? as i64
        + 1;
    let year: i64 = year.parse().ok()?;
    let hms: Vec<i64> = time
        .split(':')
        .map(|x| x.parse().ok())
        .collect::<Option<_>>()?;
    let [h, m, sec] = hms.as_slice() else {
        return None;
    };
    if !(1..=31).contains(&day) {
        return None;
    }
    // Days from civil (Howard Hinnant's algorithm).
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    Some(days * 86400 + h * 3600 + m * 60 + sec)
}

/// How many answers of GitHub the clock is compared with. One is not enough: the Date header of
/// api.github.com differs from answer to answer by several seconds, and an answer can carry a
/// time a minute old (64 s, seen in CI on 2026-12-21), which alone would refuse a right clock or,
/// in runyard-clock, set it a minute wrong.
pub const SAMPLES: usize = 3;

/// Local clock minus GitHub's clock, in seconds (positive: this machine is ahead): the median of
/// [`SAMPLES`] answers, so that one answer far from the others does not decide.
pub fn skew_against_github() -> Result<i64, String> {
    if !sys::have("curl") {
        return Err("curl is not installed".into());
    }
    let mut skews = Vec::with_capacity(SAMPLES);
    let mut error = None;
    for _ in 0..SAMPLES {
        match one_skew() {
            Ok(s) => skews.push(s),
            Err(e) => error = Some(e),
        }
    }
    median(&mut skews).ok_or_else(|| error.unwrap_or_else(|| "no answer from GitHub".into()))
}

/// The median; of an even number, the mean of the two in the middle. None when empty.
pub fn median(v: &mut [i64]) -> Option<i64> {
    v.sort_unstable();
    let n = v.len();
    let hi = *v.get(n / 2)?;
    if n % 2 == 1 {
        Some(hi)
    } else {
        Some((*v.get(n / 2 - 1)? + hi).div_euclid(2))
    }
}

/// One answer: local clock minus the Date header of api.github.com. `Cache-Control: no-cache`
/// asks a cache on the way not to hand back an answer it keeps (the root of the API may be kept
/// 60 s).
fn one_skew() -> Result<i64, String> {
    let o = sys::capture(
        "curl",
        &[
            "-sSI",
            "-m",
            "10",
            "-H",
            "Cache-Control: no-cache",
            "https://api.github.com/",
        ],
    );
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    if !o.ok {
        return Err(format!(
            "could not reach https://api.github.com/: {}",
            o.stderr.trim()
        ));
    }
    let date = o
        .stdout
        .lines()
        .find_map(|l| {
            l.split_once(':')
                .filter(|(k, _)| k.eq_ignore_ascii_case("date"))
                .map(|(_, v)| v.trim().to_string())
        })
        .ok_or("GitHub's answer had no Date header")?;
    let remote = parse_http_date(&date)
        .ok_or_else(|| format!("could not parse GitHub's Date header '{date}'"))?;
    Ok(now - remote)
}

#[derive(Debug, Default)]
pub struct State {
    pub synchronized: Option<bool>,
    pub ntp_on: Option<bool>,
    pub local_rtc: Option<bool>,
    pub timezone: String,
}

pub fn state() -> Result<State, String> {
    let o = sys::capture(
        "timedatectl",
        &[
            "show",
            "-p",
            "NTPSynchronized",
            "-p",
            "NTP",
            "-p",
            "LocalRTC",
            "-p",
            "Timezone",
        ],
    );
    if !o.ok {
        return Err(o.stderr.trim().to_string());
    }
    let kv = sys::parse_kv(&o.stdout);
    let b = |k: &str| kv.get(k).map(|v| v == "yes");
    Ok(State {
        synchronized: b("NTPSynchronized"),
        ntp_on: b("NTP"),
        local_rtc: b("LocalRTC"),
        timezone: kv.get("Timezone").cloned().unwrap_or_else(|| "?".into()),
    })
}

/// Why chrony does not synchronize, read from `chronyc -c -n selectdata` (one source per line:
/// state, address, authenticated Y/N, then fields this does not read), when the reason is the one a network that blocks NTS
/// (TCP 4460) gives. Ubuntu sets only NTS servers. A plain NTP server added next to them is held
/// back (state W, or N) for as long as no authenticated server answers: chrony's default
/// `authselectmode mix`. None when the sources say something else.
pub fn nts_hint(selectdata: &str) -> Option<String> {
    let rows: Vec<(&str, bool)> = selectdata
        .lines()
        .filter_map(|l| {
            let mut f = l.split(',');
            let (state, _name, auth) = (f.next()?, f.next()?, f.next()?);
            Some((state.trim(), auth.trim() == "Y"))
        })
        .collect();
    let nts = rows.iter().filter(|(_, a)| *a).count();
    if nts == 0 || rows.iter().any(|(s, a)| *a && *s != "M") {
        return None;
    }
    let held = rows
        .iter()
        .filter(|(s, a)| !*a && matches!(*s, "W" | "N"))
        .count();
    let plain = rows.len() - nts;
    if held > 0 {
        Some(format!(
            "none of the {nts} NTS servers answers (the network may block TCP 4460), and chrony holds the {held} plain NTP server(s) that answer back until an authenticated one does. To let it use them, without NTS's authentication: {ALLOW_PLAIN}"
        ))
    } else if plain == 0 {
        Some(format!(
            "none of the {nts} NTS servers answers (the network may block TCP 4460), and no plain NTP server is set. To add one, without NTS's authentication (pool.ntp.org is an example): echo 'pool pool.ntp.org iburst' | sudo tee /etc/chrony/sources.d/plain-ntp.sources && {ALLOW_PLAIN}"
        ))
    } else {
        None
    }
}

const ALLOW_PLAIN: &str = "echo 'authselectmode ignore' | sudo tee /etc/chrony/conf.d/plain-ntp.conf && sudo systemctl restart chrony";

/// [`nts_hint`] of this host. None when chronyc is missing, refuses (it answers root only) or
/// shows another reason.
pub fn nts_hint_here() -> Option<String> {
    let o = sys::capture("chronyc", &["-c", "-n", "selectdata"]);
    o.ok.then(|| nts_hint(&o.stdout)).flatten()
}

pub fn describe_skew(skew: i64) -> String {
    let a = skew.abs();
    let dir = if skew >= 0 { "ahead of" } else { "behind" };
    if a >= 3600 {
        format!("{}h {:02}m {dir} GitHub", a / 3600, (a % 3600) / 60)
    } else {
        format!("{a} s {dir} GitHub")
    }
}

pub const FIX: &str = "fix with: sudo timedatectl set-local-rtc 0 && sudo timedatectl set-ntp true, wait until `timedatectl` shows \
                       'System clock synchronized: yes', then sudo hwclock --systohc";

/// Refuse to register or start runners while the clock is wrong.
pub fn require_good_clock() -> Result<(), String> {
    match skew_against_github() {
        Ok(s) if s.abs() <= MAX_SKEW_SECS => Ok(()),
        Ok(s) => Err(format!(
            "the clock of this host is {}; GitHub would reject the runner's sign-in. {FIX}",
            describe_skew(s)
        )),
        Err(e) => match state() {
            Ok(st) if st.synchronized == Some(true) => {
                crate::out::error(&format!(
                    "runyard: could not compare the clock with GitHub ({e}); continuing because NTP reports it synchronized"
                ));
                Ok(())
            }
            _ => Err(format!(
                "could not compare the clock with GitHub ({e}) and NTP does not report it synchronized. {FIX}"
            )),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn http_dates() {
        assert_eq!(parse_http_date("Thu, 01 Jan 1970 00:00:00 GMT"), Some(0));
        assert_eq!(
            parse_http_date("Fri, 11 Dec 2026 09:31:00 GMT"),
            Some(1_796_981_460)
        );
        assert_eq!(
            parse_http_date("Tue, 29 Feb 2028 12:00:00 GMT"),
            Some(1_835_438_400)
        );
        assert_eq!(parse_http_date("11 Dec 2026"), None);
        assert_eq!(parse_http_date("Fri, 11 Foo 2026 09:31:00 GMT"), None);
    }

    #[test]
    fn one_answer_far_from_the_others_does_not_decide() {
        assert_eq!(median(&mut []), None);
        assert_eq!(median(&mut [64]), Some(64));
        assert_eq!(median(&mut [1, 64, -2]), Some(1));
        assert_eq!(median(&mut [64, 65, 1]), Some(64));
        assert_eq!(median(&mut [3, -5]), Some(-1));
        assert_eq!(median(&mut [-3, -4]), Some(-4));
    }

    #[test]
    fn skew_words() {
        assert_eq!(describe_skew(32400), "9h 00m ahead of GitHub");
        assert_eq!(describe_skew(-5), "5 s behind GitHub");
    }

    #[test]
    fn plain_servers_held_back_behind_silent_nts_servers_are_named() {
        let nts = "M,192.0.2.1,Y,-,P,-,-,-,-,P,T,R,-,0,1.0,0.000000000,0.000000000,Not synchronised\nM,192.0.2.2,Y,-,-,-,-,-,-,-,T,R,-,0,1.0,0.000000000,0.000000000,Not synchronised\n";
        // a plain server answers and waits for an authenticated one
        let held = format!(
            "{nts}W,198.51.100.1,N,-,-,-,-,-,-,-,-,-,-,9,1.0,5.377000000,5.355000000,Normal\n"
        );
        let why = nts_hint(&held).unwrap();
        assert!(why.contains("holds the 1 plain NTP server(s)"), "{why}");
        assert!(why.contains("authselectmode ignore"), "{why}");
        assert!(!why.contains("sources.d"), "{why}");
        // `authselectmode prefer` shuts the plain server out the same way
        let shut = format!(
            "{nts}N,198.51.100.1,N,-,-,-,-,-,N,-,-,-,-,0,1.0,0.000000000,0.000000000,Normal\n"
        );
        assert!(nts_hint(&shut).unwrap().contains("holds the 1 plain"));
        // only NTS servers, none answers: a plain one is to be added too
        let why = nts_hint(nts).unwrap();
        assert!(why.contains("no plain NTP server is set"), "{why}");
        assert!(why.contains("sources.d/plain-ntp.sources"), "{why}");
    }

    #[test]
    fn other_states_of_the_sources_give_no_hint() {
        // an NTS server answers: the reason is another one
        assert_eq!(
            nts_hint(
                "*,192.0.2.1,Y,-,-,-,-,-,-,-,T,R,-,3,1.0,0.001000000,0.001000000,Normal\nW,198.51.100.1,N,-,-,-,-,-,-,-,-,-,-,9,1.0,0.001000000,0.001000000,Normal\n"
            ),
            None
        );
        // no NTS server is set
        assert_eq!(
            nts_hint(
                "M,198.51.100.1,N,-,-,-,-,-,-,-,-,-,-,0,1.0,0.000000000,0.000000000,Not synchronised\n"
            ),
            None
        );
        // NTS servers silent, the plain one silent too (state M): UDP 123 may be blocked as well
        assert_eq!(
            nts_hint(
                "M,192.0.2.1,Y,-,-,-,-,-,-,-,T,R,-,0,1.0,0.000000000,0.000000000,Not synchronised\nM,198.51.100.1,N,-,-,-,-,-,-,-,-,-,-,0,1.0,0.000000000,0.000000000,Not synchronised\n"
            ),
            None
        );
        assert_eq!(nts_hint(""), None);
        assert_eq!(nts_hint("506 Cannot talk to daemon\n"), None);
    }
}
