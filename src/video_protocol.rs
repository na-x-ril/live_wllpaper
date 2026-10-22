//! Wire format shared by the daemon and the dmabuf video helper.
//!
//! The helper and the daemon talk over a Unix `SOCK_SEQPACKET` socket. One
//! `sendmsg` call carries one JSON message plus the dmabuf object file
//! descriptors as `SCM_RIGHTS` ancillary data. Packet boundaries keep a frame's
//! metadata attached to its fds without a length prefix.
//!
//! This file is compiled into both binaries: the daemon includes it as
//! `crate::video_protocol`, while `video_helper.rs` includes it with
//! `#[path = "video_protocol.rs"] mod protocol`.

// Each binary uses a different half of the protocol, so unused items are
// expected here.
#![allow(dead_code)]

use std::io::IoSlice;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};

use anyhow::{Context, Result, bail};
use nix::errno::Errno;
use nix::sys::socket::{ControlMessage, ControlMessageOwned, MsgFlags, UnixAddr, recvmsg, sendmsg};
use serde::Serialize;
use serde::de::DeserializeOwned;

// This file sits at the crate root in both binaries, so `super` is the crate
// root in each of them.
use super::util::dims;

/// The NV12 luma layer format reported by `vaExportSurfaceHandle`.
pub const FOURCC_R8: u32 = 0x2020_3852;
/// The interleaved NV12 chroma layer format reported by `vaExportSurfaceHandle`.
pub const FOURCC_GR88: u32 = 0x3838_5247;

/// The VAAPI descriptor has room for four objects, layers, and planes. Keep the
/// wire format bounded by the same sizes so a malformed message cannot make the
/// daemon allocate unbounded state.
pub const MAX_OBJECTS: usize = 4;
pub const MAX_LAYERS: usize = 4;
pub const MAX_PLANES: usize = 4;

/// Frames the helper may hold while the daemon finishes presenting them.
///
/// The daemon releases a frame when its render slot is replaced and the GPU
/// has finished the work that sampled it. In practice two frames are in
/// flight; four still absorbs a slow GPU while keeping the surface pool small.
pub const MAX_IN_FLIGHT: usize = 4;

/// Largest metadata message accepted from the helper.
const MAX_MESSAGE: usize = 16 * 1024;

/// Stack space for the ancillary data of one rights message.
const CMSG_BUFFER_SIZE: usize = nix::sys::socket::cmsg_space::<[RawFd; MAX_OBJECTS]>();

#[derive(Debug, Clone, Serialize, serde::Deserialize)]
pub struct ObjectMeta {
    pub size: u32,
    pub modifier: u64,
}

#[derive(Debug, Clone, Serialize, serde::Deserialize)]
pub struct PlaneMeta {
    pub object: u32,
    pub offset: u32,
    pub pitch: u32,
}

#[derive(Debug, Clone, Serialize, serde::Deserialize)]
pub struct LayerMeta {
    pub format: u32,
    pub planes: Vec<PlaneMeta>,
}

#[derive(Debug, Clone, Serialize, serde::Deserialize)]
pub struct FrameMeta {
    pub id: u64,
    /// VAAPI surface that backs this frame. The helper recycles a fixed pool,
    /// so the daemon can cache the imported textures by this id.
    pub surface: u32,
    /// Visible width of the decoded frame. It can be smaller than the allocated
    /// surface because VAAPI pads 1080p to 1088 rows.
    pub width: u32,
    pub height: u32,
    /// Allocated surface dimensions, for diagnostics only.
    pub surface_width: u32,
    pub surface_height: u32,
    pub objects: Vec<ObjectMeta>,
    pub layers: Vec<LayerMeta>,
}

#[derive(Debug, Serialize, serde::Deserialize)]
pub enum Command {
    /// Decode and export one frame.
    Next,
    /// The daemon is done sampling the frame with this id.
    Release { id: u64 },
    /// Seek back to the start of the stream.
    Rewind,
    /// Shut down the helper.
    Quit,
}

#[derive(Debug, Serialize, serde::Deserialize)]
pub enum Reply {
    /// The decoder opened successfully and is ready for `Next`.
    Ready {
        width: u32,
        height: u32,
    },
    /// One exported frame. The message carries one fd per object.
    Frame(FrameMeta),
    /// The stream ended and `once` was requested.
    End,
    Error {
        message: String,
    },
}

impl FrameMeta {
    /// Validate metadata received with `fds`. The fd vector is consumed or
    /// closed by the caller after this check.
    pub fn validate(&self, fds: &[OwnedFd]) -> Result<()> {
        if self.surface == 0 {
            bail!("dmabuf frame has no VAAPI surface id");
        }
        if self.width == 0 || self.height == 0 {
            bail!("dmabuf frame has empty visible dimensions");
        }
        if !dims::is_even(self.width) || !dims::is_even(self.height) {
            bail!(
                "dmabuf frame {}x{} is not NV12 aligned",
                self.width,
                self.height
            );
        }
        if self.objects.is_empty() || self.objects.len() > MAX_OBJECTS {
            bail!("dmabuf frame has {} objects", self.objects.len());
        }
        if self.objects.len() != fds.len() {
            bail!(
                "dmabuf frame has {} objects but {} file descriptors",
                self.objects.len(),
                fds.len()
            );
        }
        if self.layers.is_empty() || self.layers.len() > MAX_LAYERS {
            bail!("dmabuf frame has {} layers", self.layers.len());
        }
        for layer in &self.layers {
            if layer.planes.is_empty() || layer.planes.len() > MAX_PLANES {
                bail!("dmabuf layer has {} planes", layer.planes.len());
            }
            for plane in &layer.planes {
                if plane.object as usize >= self.objects.len() {
                    bail!(
                        "dmabuf plane references object {} of {}",
                        plane.object,
                        self.objects.len()
                    );
                }
            }
        }
        Ok(())
    }
}

/// Send one JSON message, optionally attaching file descriptors.
pub fn send_message<T: Serialize>(fd: RawFd, message: &T, fds: &[RawFd]) -> Result<()> {
    let data = serde_json::to_vec(message).context("cannot encode helper message")?;
    let iov = [IoSlice::new(&data)];
    let rights = [ControlMessage::ScmRights(fds)];
    let cmsgs: &[ControlMessage<'_>] = if fds.is_empty() { &[] } else { &rights };

    loop {
        match sendmsg::<UnixAddr>(fd, &iov, cmsgs, MsgFlags::MSG_NOSIGNAL, None) {
            Ok(sent) if sent == data.len() => return Ok(()),
            Ok(sent) => bail!("short helper message: {sent} of {} bytes", data.len()),
            Err(Errno::EINTR) => continue,
            Err(err) => return Err(err).context("cannot send helper message"),
        }
    }
}

/// Receive one JSON message and its file descriptors.
pub fn recv_message<T: DeserializeOwned>(fd: RawFd) -> Result<(T, Vec<OwnedFd>)> {
    let mut buffer = [0u8; MAX_MESSAGE];
    let mut cmsg_buffer = [0u8; CMSG_BUFFER_SIZE];
    let (bytes, fds) = recv_raw(fd, &mut buffer, &mut cmsg_buffer)?;
    let value = serde_json::from_slice(&buffer[..bytes]).context("cannot decode helper message")?;
    Ok((value, fds))
}

/// Receive one packet and its ancillary file descriptors.
///
/// The returned length and descriptors do not borrow the buffers, so the
/// caller can read the message bytes afterwards.
fn recv_raw(fd: RawFd, buffer: &mut [u8], cmsg_buffer: &mut [u8]) -> Result<(usize, Vec<OwnedFd>)> {
    let mut iov = [std::io::IoSliceMut::new(buffer)];

    loop {
        let message = match recvmsg::<UnixAddr>(
            fd,
            &mut iov,
            Some(cmsg_buffer),
            MsgFlags::MSG_CMSG_CLOEXEC,
        ) {
            Ok(message) => message,
            Err(Errno::EINTR) => continue,
            Err(err) => return Err(err).context("cannot receive helper message"),
        };

        if message.bytes == 0 {
            bail!("video helper closed the socket");
        }
        if message.flags.contains(MsgFlags::MSG_TRUNC) {
            bail!("video helper message is larger than {MAX_MESSAGE} bytes");
        }

        let mut fds = Vec::new();
        for control in message.cmsgs()? {
            if let ControlMessageOwned::ScmRights(received) = control {
                for raw in received {
                    if fds.len() >= MAX_OBJECTS {
                        // Close the excess immediately. The kernel duplicates
                        // fds into our table before we see the cmsg.
                        unsafe { libc::close(raw) };
                        bail!("video helper sent more than {MAX_OBJECTS} file descriptors");
                    }
                    // SAFETY: the kernel owns the descriptor and has handed it
                    // to this process. OwnedFd is now responsible for closing it.
                    fds.push(unsafe { OwnedFd::from_raw_fd(raw) });
                }
            }
        }

        return Ok((message.bytes, fds));
    }
}

/// Connect a helper to the daemon's listening socket.
pub fn connect(path: &std::path::Path) -> Result<OwnedFd> {
    use nix::sys::socket::{AddressFamily, SockFlag, SockType, connect, socket};

    let fd = socket(
        AddressFamily::Unix,
        SockType::SeqPacket,
        SockFlag::SOCK_CLOEXEC,
        None,
    )
    .context("cannot create the video helper socket")?;
    let address = UnixAddr::new(path)
        .with_context(|| format!("invalid video helper socket path {}", path.display()))?;
    connect(fd.as_raw_fd(), &address)
        .with_context(|| format!("cannot connect to the daemon at {}", path.display()))?;
    Ok(fd)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_a_frame_with_missing_fds() {
        let meta = FrameMeta {
            id: 1,
            surface: 7,
            width: 1920,
            height: 1080,
            surface_width: 1920,
            surface_height: 1088,
            objects: vec![ObjectMeta {
                size: 4096,
                modifier: 0,
            }],
            layers: vec![LayerMeta {
                format: FOURCC_R8,
                planes: vec![PlaneMeta {
                    object: 0,
                    offset: 0,
                    pitch: 1920,
                }],
            }],
        };
        assert!(meta.validate(&[]).is_err());
    }

    #[test]
    fn rejects_an_odd_visible_size() {
        let meta = FrameMeta {
            id: 1,
            surface: 7,
            width: 1919,
            height: 1080,
            surface_width: 1920,
            surface_height: 1088,
            objects: Vec::new(),
            layers: Vec::new(),
        };
        assert!(meta.validate(&[]).is_err());
    }
}
