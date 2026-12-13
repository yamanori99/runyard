//! CPU admission: no new seat while the jobs keep waiting for CPU.
//!
//! CPU is shared by weight and never runs out the way memory does: another job only makes every
//! job slower. Past a point, though, a job more on a busy host makes the jobs together finish
//! later, not sooner, and each of them uses more of its time limit. So while the runners'
//! tasks wait for CPU much of the time (runyard.slice's `cpu.pressure`, "some avg60") and at
//! least [`MIN_JOBS`] jobs run, no runner goes online; the queued job waits on GitHub, where
//! waiting costs no job time. Nothing that runs is slowed or stopped for it. The gate closes
//! after [`CLOSE_SECS`] above [`CLOSE_PCT`], and opens after [`OPEN_SECS`] below [`OPEN_PCT`], so
//! that one burst neither closes it nor one pause opens it.

/// Pressure (percent of time some runnable task of the runners waits for CPU) that closes the
/// gate once it lasts [`CLOSE_SECS`].
pub const CLOSE_PCT: f64 = 40.0;
pub const CLOSE_SECS: f64 = 120.0;
/// Pressure below which the gate opens again once it lasts [`OPEN_SECS`].
pub const OPEN_PCT: f64 = 20.0;
pub const OPEN_SECS: f64 = 60.0;
/// The gate holds new seats back only while at least this many jobs run: one job alone, however
/// it loads the CPU, never keeps a second from starting.
pub const MIN_JOBS: usize = 2;

/// What the gate remembers between looks.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Gate {
    /// Closed since (seconds of the caller's clock).
    pub closed_since: Option<f64>,
    above_since: Option<f64>,
    below_since: Option<f64>,
    /// The last pressure seen (None: not known).
    pub last: Option<f64>,
}

/// The "some avg60" of a cgroup's cpu.pressure, in percent.
pub fn parse_pressure(text: &str) -> Option<f64> {
    text.lines()
        .find_map(|l| l.strip_prefix("some "))?
        .split_whitespace()
        .find_map(|kv| kv.strip_prefix("avg60="))?
        .parse()
        .ok()
}

impl Gate {
    /// A look at `now` with the pressure seen (None: it cannot be read; the gate opens, as CPU
    /// is slowed, never lost).
    pub fn look(&mut self, now: f64, pressure: Option<f64>) {
        self.last = pressure;
        let Some(p) = pressure else {
            *self = Gate::default();
            return;
        };
        if p >= CLOSE_PCT {
            self.below_since = None;
            let since = *self.above_since.get_or_insert(now);
            if self.closed_since.is_none() && now - since >= CLOSE_SECS {
                self.closed_since = Some(now);
            }
        } else {
            self.above_since = None;
            if p < OPEN_PCT {
                let since = *self.below_since.get_or_insert(now);
                if now - since >= OPEN_SECS {
                    self.closed_since = None;
                }
            } else {
                self.below_since = None;
            }
        }
    }

    /// May another runner go online, with `jobs` jobs running? Err: the reason.
    pub fn admit(&self, now: f64, jobs: usize) -> Result<(), String> {
        match self.closed_since {
            Some(since) if jobs >= MIN_JOBS => Err(format!(
                "cpu: the {jobs} running jobs have waited for CPU {:.0} % of the last minute (for {:.0} s now; a seat is given again below {OPEN_PCT:.0} % for {OPEN_SECS:.0} s)",
                self.last.unwrap_or(0.0),
                (now - since).max(0.0)
            )),
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_some_line() {
        let t = "some avg10=88.50 avg60=72.25 avg300=40.00 total=1\nfull avg10=1.00 avg60=0.50 avg300=0.10 total=2\n";
        assert_eq!(parse_pressure(t), Some(72.25));
        assert_eq!(parse_pressure("full avg10=1.00 avg60=2.00"), None);
    }

    #[test]
    fn the_gate_closes_after_two_minutes_of_waiting_and_opens_after_one_quiet_minute() {
        let mut g = Gate::default();
        g.look(0.0, Some(90.0));
        g.look(60.0, Some(90.0));
        assert!(g.admit(60.0, 4).is_ok(), "one minute is not enough");
        g.look(120.0, Some(45.0));
        let e = g.admit(130.0, 4).err();
        assert!(
            e.is_some_and(|e| e.starts_with("cpu: the 4 running jobs have waited for CPU 45 %"))
        );
        // one job alone never holds another back
        assert!(g.admit(130.0, 1).is_ok());
        // between the two thresholds it stays closed
        g.look(200.0, Some(30.0));
        g.look(400.0, Some(30.0));
        assert!(g.admit(400.0, 2).is_err());
        // a short dip does not open it, a quiet minute does
        g.look(410.0, Some(10.0));
        g.look(440.0, Some(50.0));
        g.look(450.0, Some(10.0));
        g.look(500.0, Some(10.0));
        assert!(g.admit(500.0, 2).is_err());
        g.look(510.0, Some(10.0));
        assert!(g.admit(510.0, 2).is_ok());
        // a burst shorter than two minutes does not close it
        g.look(600.0, Some(95.0));
        g.look(700.0, Some(15.0));
        g.look(710.0, Some(95.0));
        assert!(g.admit(710.0, 4).is_ok());
    }

    #[test]
    fn without_pressure_the_gate_is_open() {
        let mut g = Gate::default();
        g.look(0.0, Some(90.0));
        g.look(200.0, Some(90.0));
        assert!(g.admit(200.0, 3).is_err());
        g.look(210.0, None);
        assert!(g.admit(210.0, 3).is_ok());
    }
}
