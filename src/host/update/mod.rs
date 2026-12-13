//! Updates: the host follows its channel, checks the new version, switches and rolls back.

pub mod bootstrap;
pub mod channel;
pub mod osupdate;
pub mod preflight;
pub mod release;
pub mod run_update;
pub mod steps;
pub mod supervise;
pub mod timers;
pub mod upgrade;
