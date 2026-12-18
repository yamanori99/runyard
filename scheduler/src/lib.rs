// No panics: the decisions are total functions of what they are given.
#![cfg_attr(
    not(test),
    deny(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::indexing_slicing,
        clippy::unreachable,
        clippy::todo,
        clippy::unimplemented
    )
)]
//! The decisions of runyard's host scheduler, as pure functions.
//!
//! Nothing here reads a file, runs a command, asks GitHub or looks at the clock: each function
//! takes what the host looks like (as the caller saw it) and returns what to do, with the reason.
//! runyard observes the host, calls these functions and carries the decisions out. Keeping the
//! decisions apart lets them be tested on their own, case by case and against invariants.
//!
//! - [`seats`]: which waiting runner gets a free seat, and which online runner gives its
//!   seat up (the limit was lowered, or another repository needs it).
//! - [`memory`]: what a job may use of the host's memory.
//! - [`disk`]: whether the disk has room for another job.
//! - [`cpu`]: whether the jobs wait so much for CPU that no other job should start.
//! - [`fresh`]: how old an input from another process may be before it is not acted on.
//! - [`inventory`]: what runs on a host, against what is expected there, and over time.
//! - [`footprint`]: what runyard leaves on a host (units, users, directories, namespaces, ...),
//!   against what the host's records account for.
//! - [`threads`]: how many threads a job's tools use by default.
//! - [`sim`]: a simulator of one host, to compare policies on the same workload and to check
//!   invariants over whole runs.
//! - [`tuning`]: the values of these decisions that a host may set.

pub mod cpu;
pub mod disk;
pub mod footprint;
pub mod fresh;
pub mod inventory;
pub mod memory;
pub mod seats;
pub mod sim;
pub mod threads;
pub mod tuning;

pub use seats::Need;
