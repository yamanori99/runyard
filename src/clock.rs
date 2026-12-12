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

/// Local clock minus GitHub's clock, in seconds (positive: this machine is ahead).
pub fn skew_against_github() -> Result<i64, String> {
    if !sys::have("curl") {
        return Err("curl is not installed".into());
    }
    let o = sys::capture("curl", &["-sSI", "-m", "10", "https://api.github.com/"]);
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
                       'System clock synchronized: yes', then sudo hwclock --systohc (docs/troubleshooting.md, section 7)";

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
                eprintln!(
                    "runyard: could not compare the clock with GitHub ({e}); continuing because NTP reports it synchronized"
                );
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
    fn skew_words() {
        assert_eq!(describe_skew(32400), "9h 00m ahead of GitHub");
        assert_eq!(describe_skew(-5), "5 s behind GitHub");
    }
}
