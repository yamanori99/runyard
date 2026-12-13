//! `cargo xtask sim [RUNS]`: the scheduler's policies on the same simulated workloads
//! (runyard_scheduler::sim::lab_like, seeds 1..=RUNS, 20 by default), side by side. Fails if any run
//! breaks an invariant.

use runyard_scheduler::sim::{self, Report};

pub fn run(runs: u64) -> Result<i32, String> {
    let policies: [(&str, Option<u64>); 3] = [
        ("turns (no demand)", None),
        ("demand, poll 15 s", Some(15)),
        ("demand, poll 60 s", Some(60)),
    ];
    println!(
        "{runs} runs of 8 h each: 3 repositories x 3 runners, 3 seats (runyard-scheduler/src/sim.rs, lab_like)\n"
    );
    println!(
        "{:<20} {:>6} {:>10} {:>9} {:>9} {:>8} {:>14}",
        "policy", "jobs", "wait mean", "wait p90", "wait max", "moves", "wasted seat-h"
    );
    let mut bad = 0;
    for (name, poll) in policies {
        let reps: Vec<Report> = (1..=runs)
            .map(|s| sim::run(&sim::lab_like(s, poll)))
            .collect();
        let n = reps.len().max(1) as f64;
        let mean = |f: &dyn Fn(&Report) -> f64| reps.iter().map(f).sum::<f64>() / n;
        for (i, r) in reps.iter().enumerate() {
            for v in &r.violations {
                eprintln!("sim: {name}, seed {}: {v}", i + 1);
                bad += 1;
            }
        }
        println!(
            "{:<20} {:>6.0} {:>9.0}s {:>8.0}s {:>8.0}s {:>8.1} {:>14.2}",
            name,
            mean(&|r| r.jobs as f64),
            mean(&|r| r.wait_mean),
            mean(&|r| r.wait_p90 as f64),
            mean(&|r| r.wait_max as f64),
            mean(&|r| r.moves as f64),
            mean(&|r| r.wasted_slot_seconds as f64 / 3600.0),
        );
    }
    println!(
        "\n(means over the runs; wasted seat-h: seat hours offline or idle while a job was queued)"
    );
    if bad > 0 {
        println!("sim: FAIL: {bad} broken invariant(s)");
        return Ok(1);
    }
    println!("sim: every run kept the invariants (limit, no job cut, every job run)");
    Ok(0)
}
