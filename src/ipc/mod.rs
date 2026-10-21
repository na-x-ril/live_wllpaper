//! Daemon IPC: newline-delimited JSON over a per-display Unix socket.
//!
//! The CLI is a thin client. It connects, sends one request, prints the
//! response, and exits. If no daemon answers, the client starts one.

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::cli::{Fit, Transition};
use crate::util::paths;

const MAX_LINE: u64 = 1024 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const REPLY_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "kebab-case")]
pub enum Request {
    Set(SetRequest),
    Unset {
        #[serde(default)]
        outputs: Vec<String>,
    },
    List,
    Outputs,
    Status,
    Pause {
        #[serde(default)]
        outputs: Vec<String>,
    },
    Resume {
        #[serde(default)]
        outputs: Vec<String>,
    },
    Next {
        playlist: String,
    },
    Prev {
        playlist: String,
    },
    Reload,
    Ping,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct SetRequest {
    pub source: PathBuf,
    #[serde(default)]
    pub outputs: Vec<String>,
    pub fit: Fit,
    #[serde(default)]
    pub fps: Option<u32>,
    #[serde(default)]
    pub once: bool,
    pub transition: Transition,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ApiError {
    pub code: String,
    pub message: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Response {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<ApiError>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<serde_json::Value>,
}

impl Response {
    pub fn ok(data: serde_json::Value) -> Self {
        Self {
            ok: true,
            error: None,
            data: Some(data),
        }
    }

    pub fn error(code: &str, message: impl Into<String>) -> Self {
        Self {
            ok: false,
            error: Some(ApiError {
                code: code.to_string(),
                message: message.into(),
            }),
            data: None,
        }
    }
}

pub struct Envelope {
    pub request: Request,
    pub reply: mpsc::Sender<Response>,
}

/// Accept loop. Runs on its own thread; requests are handed to the calloop
/// loop through `tx`, and the response travels back on the envelope channel.
pub fn serve(listener: UnixListener, tx: calloop::channel::Sender<Envelope>) {
    std::thread::Builder::new()
        .name("lwp-ipc".into())
        .spawn(move || {
            for stream in listener.incoming() {
                let stream = match stream {
                    Ok(stream) => stream,
                    Err(err) => {
                        tracing::warn!("IPC accept failed: {err}");
                        continue;
                    }
                };
                if let Err(err) = handle(stream, &tx) {
                    tracing::debug!("IPC request failed: {err:#}");
                }
            }
        })
        .ok();
}

fn handle(stream: UnixStream, tx: &calloop::channel::Sender<Envelope>) -> Result<()> {
    let credentials =
        nix::sys::socket::getsockopt(&stream, nix::sys::socket::sockopt::PeerCredentials)
            .context("cannot read peer credentials")?;
    let current = nix::unistd::Uid::current();
    if credentials.uid() != current.as_raw() {
        let response = Response::error("forbidden", "client UID does not match daemon UID");
        write_response(&stream, &response)?;
        return Ok(());
    }

    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .context("cannot set read timeout")?;
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .context("cannot set write timeout")?;

    let mut reader = BufReader::new(stream.try_clone().context("cannot clone socket")?);
    let mut line = String::new();
    let read = reader
        .by_ref()
        .take(MAX_LINE)
        .read_line(&mut line)
        .context("cannot read request")?;
    if read == 0 {
        bail!("client closed the connection without a request");
    }
    if read as u64 == MAX_LINE {
        let response = Response::error("invalid", "request is too large");
        return write_response(&stream, &response);
    }

    let request: Request = serde_json::from_str(line.trim()).context("invalid request JSON")?;
    let (reply_tx, reply_rx) = mpsc::channel();
    tx.send(Envelope {
        request,
        reply: reply_tx,
    })
    .map_err(|_| anyhow::anyhow!("daemon event loop is gone"))?;

    let response = reply_rx
        .recv_timeout(REPLY_TIMEOUT)
        .unwrap_or_else(|_| Response::error("timeout", "daemon did not reply in time"));
    write_response(&stream, &response)
}

fn write_response(mut stream: &UnixStream, response: &Response) -> Result<()> {
    let payload = serde_json::to_string(response)?;
    stream.write_all(payload.as_bytes())?;
    stream.write_all(b"\n")?;
    stream.flush()?;
    Ok(())
}

/// Send one request, starting the daemon if the socket is cold.
pub fn request(request: &Request) -> Result<Response> {
    let path = paths::socket_path();
    let mut stream = match UnixStream::connect(&path) {
        Ok(stream) => stream,
        Err(_) => {
            spawn_daemon()?;
            connect_with_retry(&path)?
        }
    };

    stream
        .set_read_timeout(Some(REPLY_TIMEOUT))
        .context("cannot set read timeout")?;

    let payload = serde_json::to_string(request)?;
    stream.write_all(payload.as_bytes())?;
    stream.write_all(b"\n")?;
    stream.flush()?;

    let mut reader = BufReader::new(stream.try_clone().context("cannot clone socket")?);
    let mut line = String::new();
    let read = reader
        .by_ref()
        .take(MAX_LINE)
        .read_line(&mut line)
        .context("cannot read daemon reply")?;
    if read == 0 {
        bail!("daemon closed the connection without a reply");
    }

    let response: Response =
        serde_json::from_str(line.trim()).context("daemon sent malformed JSON")?;
    Ok(response)
}

pub fn spawn_daemon() -> Result<()> {
    let exe = std::env::current_exe().context("cannot locate the lwp binary")?;
    Command::new(exe)
        .arg("daemon")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("cannot start the lwp daemon")?;
    Ok(())
}

fn connect_with_retry(path: &PathBuf) -> Result<UnixStream> {
    let deadline = Instant::now() + CONNECT_TIMEOUT;
    let mut last = None;
    while Instant::now() < deadline {
        match UnixStream::connect(path) {
            Ok(stream) => return Ok(stream),
            Err(err) => last = Some(err),
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    let err = last
        .map(|err| err.to_string())
        .unwrap_or_else(|| "unknown error".to_string());
    bail!(
        "cannot connect to {}: {err}. Try `lwp doctor` to check the session",
        path.display()
    )
}
