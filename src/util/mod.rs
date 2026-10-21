//! Shared helpers: dimension rules, logging, XDG paths, exit codes.

pub mod dims;
pub mod logging;
pub mod paths;

/// Exit codes are part of the CLI contract (see `PLAN.md` §8).
#[allow(dead_code)]
pub mod exit {
    pub const OK: u8 = 0;
    pub const GENERAL: u8 = 1;
    pub const USAGE: u8 = 2;
    pub const DAEMON: u8 = 3;
    pub const UNSUPPORTED: u8 = 4;
    pub const SOURCE: u8 = 5;
    pub const OUTPUT: u8 = 6;
    pub const GPU: u8 = 7;
}
