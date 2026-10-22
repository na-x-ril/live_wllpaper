//! Zero-copy video through the VA-API dmabuf helper.
//!
//! The helper decodes one frame per `Next` command and exports the VA-API
//! surface as dmabuf object fds. The daemon imports those planes into Vulkan
//! textures, so pixels never cross the CPU. The helper keeps the decoded
//! `AVFrame` alive until the renderer reports that the GPU is done with it.
//!
//! This backend is deliberately conservative: it handles constant-rate,
//! unrotated sources whose rate is not above the configured cap. Everything
//! else stays on the `ffmpeg` command line, which can resample and rotate.

use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use nix::sys::socket::{
    AddressFamily, Backlog, SockFlag, SockType, UnixAddr, accept4, bind, listen, socket,
};

use super::FrameData;
use super::video::{HwAccel, VideoOptions, decode_rate, probe};
use crate::util::dims;
use crate::util::paths;
use crate::video_protocol::{self as protocol, LayerMeta, ObjectMeta};

/// Connect timeout for a freshly spawned helper. Decoder creation happens after
/// the helper connects, so this only covers process startup and `exec`.
const HELPER_CONNECT_TIMEOUT_MS: u16 = 5_000;

/// One decoded frame exported from the helper.
///
/// The file descriptors are duplicates owned by this process. Importing a layer
/// duplicates the object fd once per texture, so one NV12 object can back both
/// the luma and chroma textures.
pub struct DmabufFrame {
    pub id: u64,
    pub surface: u32,
    pub width: u32,
    pub height: u32,
    pub surface_width: u32,
    pub surface_height: u32,
    pub objects: Vec<ObjectMeta>,
    pub layers: Vec<LayerMeta>,
    pub fds: Vec<OwnedFd>,
    /// The renderer clones this sender into a `Queue::on_submitted_work_done`
    /// callback after the frame is replaced in its texture slot.
    pub release: Sender<u64>,
}

pub struct DmabufVideo {
    path: PathBuf,
    child: Option<Child>,
    socket: Option<OwnedFd>,
    placeholder: FrameData,
    pending: Option<DmabufFrame>,
    release_tx: Sender<u64>,
    release_rx: Receiver<u64>,
    delay: Duration,
}

impl DmabufVideo {
    pub fn open(path: &Path, options: VideoOptions) -> Result<Self> {
        if !options.dmabuf {
            bail!("dmabuf video is disabled");
        }
        if options.hwaccel == HwAccel::Software {
            bail!("dmabuf video needs hardware decode");
        }

        let probe = probe(path)?;
        if !probe.constant_rate {
            bail!("variable frame rate source uses the ffmpeg path");
        }
        if probe.rotation.rem_euclid(360) != 0 {
            bail!("rotated source uses the ffmpeg path");
        }
        if !dims::is_even(probe.width) || !dims::is_even(probe.height) {
            bail!("odd frame size uses the ffmpeg path");
        }
        let (decode_fps, delay) = decode_rate(probe.fps, options.fps);
        if probe.fps > decode_fps as f32 + 0.01 {
            // The helper decodes one frame per request. Without timestamp
            // resampling, a source above the cap would play slower than real
            // time, so leave frame dropping to the ffmpeg filter graph.
            bail!("source rate exceeds the frame-rate cap and uses the ffmpeg path");
        }

        let runtime = paths::runtime_dir();
        std::fs::create_dir_all(&runtime)
            .with_context(|| format!("cannot create {}", runtime.display()))?;
        let socket_path = unique_socket_path(&runtime);
        let path_guard = SocketPathGuard(socket_path.clone());

        let listener = socket(
            AddressFamily::Unix,
            SockType::SeqPacket,
            SockFlag::SOCK_CLOEXEC,
            None,
        )
        .context("cannot create the video helper listener")?;
        let address = UnixAddr::new(&socket_path)
            .with_context(|| format!("invalid socket path {}", socket_path.display()))?;
        bind(listener.as_raw_fd(), &address).context("cannot bind the video helper socket")?;
        std::fs::set_permissions(&socket_path, std::fs::Permissions::from_mode(0o600))
            .with_context(|| format!("cannot restrict {}", socket_path.display()))?;
        listen(&listener, Backlog::new(1)?).context("cannot listen for the video helper")?;

        let helper = find_helper()?;
        let mut command = Command::new(&helper);
        command
            .arg(path)
            .arg("--socket")
            .arg(&socket_path)
            .arg("--pool")
            .arg(options.pool.to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit());
        if options.once {
            command.arg("--once");
        }
        let child = command
            .spawn()
            .with_context(|| format!("cannot start {} for {}", helper.display(), path.display()))?;
        let mut child_guard = ChildGuard(Some(child));

        let mut pollfd = PollFd::new(listener.as_fd(), PollFlags::POLLIN);
        let ready = poll(
            std::slice::from_mut(&mut pollfd),
            PollTimeout::from(HELPER_CONNECT_TIMEOUT_MS),
        )
        .context("cannot wait for the video helper")?;
        if ready == 0 {
            bail!(
                "video helper did not connect within {} ms",
                HELPER_CONNECT_TIMEOUT_MS
            );
        }
        let raw = accept4(listener.as_raw_fd(), SockFlag::SOCK_CLOEXEC)
            .context("cannot accept the video helper connection")?;
        // SAFETY: accept4 returned a fresh descriptor owned by this process.
        let socket = unsafe { OwnedFd::from_raw_fd(raw) };
        // The helper is connected; the path is no longer needed. The guard also
        // removes it on every earlier error path.
        drop(path_guard);

        let (reply, fds) = protocol::recv_message::<protocol::Reply>(socket.as_raw_fd())
            .context("cannot read the helper handshake")?;
        if !fds.is_empty() {
            bail!("video helper sent file descriptors with its handshake");
        }
        let (helper_width, helper_height) = match reply {
            protocol::Reply::Ready { width, height } => (width, height),
            protocol::Reply::Error { message } => bail!("video helper: {message}"),
            other => bail!("video helper sent an unexpected handshake: {other:?}"),
        };
        if (helper_width, helper_height) != (probe.width, probe.height) {
            tracing::debug!(
                "video {}: helper reports {}x{}, ffprobe reports {}x{}",
                path.display(),
                helper_width,
                helper_height,
                probe.width,
                probe.height
            );
        }

        // The daemon takes ownership only after the handshake succeeded, so any
        // error above kills the child and removes the socket through the guards.
        let child = child_guard.0.take().expect("child was set");
        let (release_tx, release_rx) = mpsc::channel();

        tracing::info!(
            "video {}: dmabuf decode, {}x{} at {} fps (CFR)",
            path.display(),
            probe.width,
            probe.height,
            decode_fps
        );

        let mut video = Self {
            path: path.to_path_buf(),
            child: Some(child),
            socket: Some(socket),
            placeholder: FrameData::rgba(1, 1, vec![0, 0, 0, 255]),
            pending: None,
            release_tx,
            release_rx,
            delay,
        };
        // Match the CLI backend, which reads the first frame during open. The
        // daemon can then install the real frame in `apply_spec` instead of
        // showing one interval of black.
        if !video.advance()? {
            bail!("video helper produced no frames for {}", path.display());
        }
        Ok(video)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn current(&self) -> &FrameData {
        &self.placeholder
    }

    pub fn delay(&self) -> Duration {
        self.delay
    }

    /// Fetch the next frame and keep it pending until the daemon takes it.
    pub fn advance(&mut self) -> Result<bool> {
        if let Some(old) = self.pending.take() {
            // The previous frame was never imported. Tell the helper to release
            // it instead of leaving it in the in-flight map.
            self.send(&protocol::Command::Release { id: old.id })?;
        }
        for id in self.release_rx.try_iter() {
            self.send(&protocol::Command::Release { id })?;
        }

        self.send(&protocol::Command::Next)?;
        let (reply, fds) = self.recv()?;
        match reply {
            protocol::Reply::Frame(meta) => {
                if let Err(err) = meta.validate(&fds) {
                    let _ = self.send(&protocol::Command::Release { id: meta.id });
                    return Err(err);
                }
                self.pending = Some(DmabufFrame {
                    id: meta.id,
                    surface: meta.surface,
                    width: meta.width,
                    height: meta.height,
                    surface_width: meta.surface_width,
                    surface_height: meta.surface_height,
                    objects: meta.objects,
                    layers: meta.layers,
                    fds,
                    release: self.release_tx.clone(),
                });
                Ok(true)
            }
            protocol::Reply::End => Ok(false),
            protocol::Reply::Error { message } => bail!("video helper: {message}"),
            protocol::Reply::Ready { .. } => bail!("video helper sent an unexpected Ready"),
        }
    }

    pub fn take_frame(&mut self) -> Option<DmabufFrame> {
        self.pending.take()
    }

    /// Seek to the first frame and fetch it, so the caller can present it
    /// immediately instead of showing the placeholder.
    pub fn rewind(&mut self) -> Result<()> {
        self.pending = None;
        self.send(&protocol::Command::Rewind)?;
        let _ = self.advance()?;
        Ok(())
    }

    fn send(&self, command: &protocol::Command) -> Result<()> {
        let socket = self
            .socket
            .as_ref()
            .context("video helper is not connected")?;
        protocol::send_message(socket.as_raw_fd(), command, &[])
    }

    fn recv(&self) -> Result<(protocol::Reply, Vec<OwnedFd>)> {
        let socket = self
            .socket
            .as_ref()
            .context("video helper is not connected")?;
        protocol::recv_message(socket.as_raw_fd())
    }

    fn stop(&mut self) {
        if let Some(socket) = self.socket.as_ref() {
            let _ = protocol::send_message(socket.as_raw_fd(), &protocol::Command::Quit, &[]);
        }
        self.socket = None;
        self.pending = None;
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for DmabufVideo {
    fn drop(&mut self) {
        self.stop();
    }
}

fn unique_socket_path(runtime: &Path) -> PathBuf {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    runtime.join(format!("video-{}-{stamp}.sock", std::process::id()))
}

/// Find the helper binary.
///
/// The lookup order is `LWP_VIDEO_HELPER`, then a sibling of the current
/// executable, then `PATH`. The sibling case is what the Nix package relies
/// on: both binaries land in the same `bin` directory.
pub fn find_helper() -> Result<PathBuf> {
    if let Some(configured) = std::env::var_os("LWP_VIDEO_HELPER") {
        let configured = PathBuf::from(configured);
        if configured.is_file() {
            return Ok(configured);
        }
        bail!("LWP_VIDEO_HELPER is not a file: {}", configured.display());
    }

    if let Ok(executable) = std::env::current_exe() {
        if let Some(parent) = executable.parent() {
            let candidate = parent.join("lwp-video-helper");
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
    }

    if let Some(path) = std::env::var_os("PATH") {
        for directory in std::env::split_paths(&path) {
            let candidate = directory.join("lwp-video-helper");
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
    }

    bail!(
        "cannot find lwp-video-helper; build with --features video-dmabuf or set LWP_VIDEO_HELPER"
    )
}

struct SocketPathGuard(PathBuf);

impl Drop for SocketPathGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

struct ChildGuard(Option<Child>);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}
