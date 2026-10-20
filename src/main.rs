//! `lwp`: GPU-accelerated static and live wallpapers for Wayland.
//!
//! Milestone M0: CLI shell + `doctor`. The daemon and renderer land in M1.

mod cli;
mod doctor;
mod util;
mod wayland;

use std::process::ExitCode;

use clap::Parser;
use cli::{Cli, Command};

fn main() -> ExitCode {
    let cli = Cli::parse();
    util::logging::init();

    let json = cli.json;
    match run(cli) {
        Ok(code) => code,
        Err(err) => {
            if json {
                let payload = serde_json::json!({
                    "ok": false,
                    "error": { "code": "error", "message": format!("{err:#}") }
                });
                println!("{payload}");
            } else {
                eprintln!("lwp: {err:#}");
            }
            ExitCode::from(1)
        }
    }
}

fn run(cli: Cli) -> anyhow::Result<ExitCode> {
    match cli.command {
        Command::Doctor => Ok(doctor::run(cli.json)),
        Command::Daemon(args) => {
            let _ = args;
            anyhow::bail!("daemon not implemented yet (milestone M1)")
        }
        Command::Set(args) => {
            let _ = args;
            anyhow::bail!("`lwp set` not implemented yet (milestone M1)")
        }
        Command::Unset(args) => {
            let _ = args;
            anyhow::bail!("`lwp unset` not implemented yet (milestone M1)")
        }
        Command::List => anyhow::bail!("`lwp list` not implemented yet (milestone M1)"),
        Command::Outputs => anyhow::bail!("`lwp outputs` not implemented yet (milestone M1)"),
        Command::Status => anyhow::bail!("`lwp status` not implemented yet (milestone M1)"),
        Command::Pause(args) => {
            let _ = args;
            anyhow::bail!("`lwp pause` not implemented yet (milestone M2)")
        }
        Command::Resume(args) => {
            let _ = args;
            anyhow::bail!("`lwp resume` not implemented yet (milestone M2)")
        }
        Command::Next(args) => {
            let _ = args;
            anyhow::bail!("`lwp next` not implemented yet (milestone M2)")
        }
        Command::Prev(args) => {
            let _ = args;
            anyhow::bail!("`lwp prev` not implemented yet (milestone M2)")
        }
        Command::Reload => anyhow::bail!("`lwp reload` not implemented yet (milestone M2)"),
    }
}
