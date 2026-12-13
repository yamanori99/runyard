// No panics in the program: failures are values (Result) that say what went wrong and why.
// Enforced here for everything but tests; scripts/check-rust-rules.sh runs clippy with these.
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
//! runyard: run a yard of self-hosted GitHub Actions runners on your own Linux machines.
//!
//! One program does everything: on your machine it drives the hosts over SSH (`--host`, `sync`);
//! on a host it is the runner hooks, the update, the timers and the admin commands. The program is
//! installed as `runyard`.

pub mod app;
mod cli;
mod clock;
mod config;
mod dist;
mod host;
mod instance;
mod names;
mod orggroup;
mod readtoken;
mod run;
pub(crate) mod runner_name;
mod slots;
mod sys;
mod token;
mod ui;
