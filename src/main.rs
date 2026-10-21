//! `lwp`: GPU-accelerated static and live wallpapers for Wayland.
//!
//! The binary is both the CLI and the daemon. The CLI is a thin IPC client;
//! `lwp daemon` owns all state.

mod cli;
mod daemon;
mod doctor;
mod ipc;
mod render;
mod source;
mod util;
#[cfg(feature = "video-dmabuf")]
mod video_protocol;
mod wayland;

use std::process::ExitCode;

use anyhow::Context;
use clap::Parser;
use cli::{Cli, Command};
use ipc::{Request, Response, SetRequest};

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
            ExitCode::from(util::exit::GENERAL)
        }
    }
}

fn run(cli: Cli) -> anyhow::Result<ExitCode> {
    match cli.command {
        Command::Doctor => Ok(doctor::run(cli.json)),
        Command::Daemon(args) => {
            daemon::run(args.foreground)?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Set(args) => {
            // Resolve against the client's working directory: the daemon may
            // have been started elsewhere and must not guess.
            let source = std::path::absolute(&args.source)
                .with_context(|| format!("cannot resolve {}", args.source.display()))?;
            let request = Request::Set(SetRequest {
                source,
                outputs: args.output,
                fit: args.fit,
                fps: args.fps,
                once: args.once,
                transition: args.transition,
            });
            send(request, cli.json)
        }
        Command::Unset(args) => send(
            Request::Unset {
                outputs: args.output,
            },
            cli.json,
        ),
        Command::List => send(Request::List, cli.json),
        Command::Outputs => send(Request::Outputs, cli.json),
        Command::Status => send(Request::Status, cli.json),
        Command::Pause(args) => send(
            Request::Pause {
                outputs: args.output,
            },
            cli.json,
        ),
        Command::Resume(args) => send(
            Request::Resume {
                outputs: args.output,
            },
            cli.json,
        ),
        Command::Next(args) => send(
            Request::Next {
                playlist: args.playlist,
            },
            cli.json,
        ),
        Command::Prev(args) => send(
            Request::Prev {
                playlist: args.playlist,
            },
            cli.json,
        ),
        Command::Reload => send(Request::Reload, cli.json),
    }
}

fn send(request: Request, json: bool) -> anyhow::Result<ExitCode> {
    let response = ipc::request(&request)?;

    if json {
        println!("{}", serde_json::to_string(&response)?);
        return Ok(exit_code(&response));
    }

    match (&response.ok, &response.error) {
        (true, _) => {
            print_human(&response);
            Ok(ExitCode::SUCCESS)
        }
        (false, Some(error)) => {
            eprintln!("lwp: {}", error.message);
            Ok(exit_code(&response))
        }
        (false, None) => {
            eprintln!("lwp: daemon returned an unspecified error");
            Ok(ExitCode::from(util::exit::GENERAL))
        }
    }
}

fn exit_code(response: &Response) -> ExitCode {
    if response.ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(util::exit::GENERAL)
    }
}

fn print_human(response: &Response) {
    let Some(data) = &response.data else {
        println!("ok");
        return;
    };

    if let Some(rows) = data.get("outputs").and_then(|value| value.as_array()) {
        if rows.is_empty() {
            println!("no outputs");
            return;
        }
        for row in rows {
            let output = row
                .get("output")
                .or_else(|| row.get("name"))
                .and_then(|value| value.as_str())
                .unwrap_or("?");
            if let Some(source) = row.get("source").and_then(|value| value.as_str()) {
                let fit = row
                    .get("fit")
                    .and_then(|value| value.as_str())
                    .unwrap_or("-");
                let kind = row.get("kind").and_then(|value| value.as_str()).unwrap_or(
                    if row
                        .get("animated")
                        .and_then(|value| value.as_bool())
                        .unwrap_or(false)
                    {
                        "animation"
                    } else {
                        "still"
                    },
                );
                let label = if kind == "still" {
                    kind.to_string()
                } else {
                    let playing = row
                        .get("playing")
                        .and_then(|value| value.as_bool())
                        .unwrap_or(false);
                    if playing {
                        format!("{kind}, playing")
                    } else {
                        format!("{kind}, paused")
                    }
                };
                println!("{output:<16} {fit:<8} {label:<18} {source}");
            } else if row.get("physical_width").is_some() {
                let w = row
                    .get("logical_width")
                    .and_then(|value| value.as_u64())
                    .unwrap_or(0);
                let h = row
                    .get("logical_height")
                    .and_then(|value| value.as_u64())
                    .unwrap_or(0);
                let scale = row
                    .get("scale")
                    .and_then(|value| value.as_u64())
                    .unwrap_or(1);
                let configured = row
                    .get("configured")
                    .and_then(|value| value.as_bool())
                    .unwrap_or(false);
                let state = if configured { "ready" } else { "waiting" };
                println!("{output:<16} {w}x{h} @{scale}x  {state}");
            } else {
                println!("{output}");
            }
        }
        return;
    }

    if let Some(applied) = data.get("applied").and_then(|value| value.as_array()) {
        let names = applied
            .iter()
            .filter_map(|value| value.as_str())
            .collect::<Vec<_>>();
        if names.is_empty() {
            println!("applied to no outputs");
        } else {
            println!("applied to {}", names.join(", "));
        }
        return;
    }

    if let Some(cleared) = data.get("cleared").and_then(|value| value.as_array()) {
        let names = cleared
            .iter()
            .filter_map(|value| value.as_str())
            .collect::<Vec<_>>();
        if names.is_empty() {
            println!("nothing to clear");
        } else {
            println!("cleared {}", names.join(", "));
        }
        return;
    }

    if let Some(source) = data.get("source").and_then(|value| value.as_str()) {
        let playlist = data
            .get("playlist")
            .and_then(|value| value.as_str())
            .unwrap_or("default");
        let index = data
            .get("index")
            .and_then(|value| value.as_u64())
            .unwrap_or(0);
        println!("playlist {playlist}: item {index} -> {source}");
        return;
    }

    if let Some(running) = data.get("running").and_then(|value| value.as_bool()) {
        println!(
            "running: {running}, pid {}, uptime {}s, outputs {}, animating {}",
            data.get("pid")
                .and_then(|value| value.as_u64())
                .unwrap_or(0),
            data.get("uptime_secs")
                .and_then(|value| value.as_u64())
                .unwrap_or(0),
            data.get("outputs")
                .and_then(|value| value.as_u64())
                .unwrap_or(0),
            data.get("animating")
                .and_then(|value| value.as_u64())
                .unwrap_or(0),
        );
        if let Some(gpu) = data.get("gpu").and_then(|value| value.as_str()) {
            println!("gpu: {gpu}");
        }
        return;
    }

    if data.get("reloaded").is_some() {
        println!("configuration reloaded");
        return;
    }

    if data.get("pong").is_some() {
        println!("pong");
        return;
    }

    println!("{}", serde_json::to_string_pretty(data).unwrap_or_default());
}
