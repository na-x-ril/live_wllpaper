//! VA-API decode helper for the zero-copy dmabuf path.
//!
//! This binary is built only with the `video-dmabuf` feature. It decodes a
//! video through VA-API and exports each surface as a DRM PRIME dmabuf.
//!
//! Two modes exist. Without `--socket` the helper probes a file and prints
//! the exported layout. With `--socket` it serves frames to the daemon over a
//! Unix socket: one JSON metadata message plus the dmabuf object descriptors
//! per frame, sent as `SCM_RIGHTS` ancillary data.
//!
//! The helper is intentionally separate from the daemon so a decoder bug or a
//! driver crash cannot take the compositor down. The fallback path in
//! `src/source/video.rs` keeps using the `ffmpeg` command line.

use std::collections::{HashMap, VecDeque};
use std::ffi::{CStr, CString, c_char, c_int};
use std::os::fd::{AsRawFd, RawFd};
use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{Context, Result, bail};
use clap::Parser;
use ffmpeg_sys_next as ffi;

#[path = "video_protocol.rs"]
mod protocol;

/// The helper only needs the dimension rules from the shared utilities. The
/// inline module resolves to `src/util/dims.rs`, the same file the daemon
/// uses, so both agree on what "even" means.
#[allow(dead_code)]
mod util {
    pub mod dims;
}

const VA_SURFACE_ATTRIB_MEM_TYPE_DRM_PRIME_2: u32 = 0x4000_0000;
const VA_STATUS_SUCCESS: c_int = 0;

/// Upper bound on frames taken from the decoder in one call. The daemon
/// consumes one frame at a time, so this only matters when a packet produces
/// several frames at once.
const MAX_DRAIN: usize = 4;

#[derive(Debug, Parser)]
#[command(
    name = "lwp-video-helper",
    about = "Decode a video through VA-API and export DRM PRIME surfaces"
)]
struct Args {
    /// Video file to decode.
    path: PathBuf,
    /// Number of frames to export. Zero decodes the whole file.
    #[arg(long, default_value_t = 3)]
    frames: u32,
    /// Suppress the per-frame dmabuf layout output.
    #[arg(long)]
    quiet: bool,
    /// DRM render node for VA-API, for example /dev/dri/renderD128.
    #[arg(long)]
    device: Option<String>,
    /// Serve frames to the daemon over this Unix socket instead of probing.
    #[arg(long)]
    socket: Option<PathBuf>,
    /// VAAPI surface pool size. Zero keeps the decoder default.
    #[arg(long, default_value_t = 0)]
    pool: u32,
    /// Stop at the end of the stream instead of looping.
    #[arg(long)]
    once: bool,
}

fn main() -> Result<()> {
    let args = Args::parse();
    // Keep FFmpeg's own probe output out of the helper's stdout contract.
    unsafe { ffi::av_log_set_level(ffi::AV_LOG_ERROR) };
    match &args.socket {
        Some(socket) => serve(&args, socket),
        None => probe(&args),
    }
}

fn probe(args: &Args) -> Result<()> {
    let started = Instant::now();
    let mut decoder = Decoder::open(&args.path, args.device.as_deref(), args.pool)?;
    println!(
        "decoder: {}x{} stream={}",
        decoder.width, decoder.height, decoder.stream_index
    );

    let mut seen = 0u32;
    let mut exported = 0u32;

    while args.frames == 0 || exported < args.frames {
        let Some(decoded) = decoder.next_frame(true)? else {
            break;
        };
        export_frame(&decoder, &decoded, seen, args.quiet)?;
        seen += 1;
        exported += 1;
    }

    let elapsed = started.elapsed();
    println!(
        "decoded {seen} frames, exported {exported} in {:.3}s",
        elapsed.as_secs_f64()
    );
    if elapsed.as_secs_f64() > 0.0 {
        println!(
            "decode rate: {:.1} fps",
            f64::from(seen) / elapsed.as_secs_f64()
        );
    }
    Ok(())
}

/// Serve decoded frames to the daemon until it disconnects.
///
/// The helper owns the decoded frames. A frame stays alive until the daemon
/// reports that the GPU is done with it, because the VA-API surface must not
/// be recycled while the compositor still samples it.
fn serve(args: &Args, socket_path: &Path) -> Result<()> {
    let socket = protocol::connect(socket_path)?;
    let fd = socket.as_raw_fd();

    let mut decoder = match Decoder::open(&args.path, args.device.as_deref(), args.pool) {
        Ok(decoder) => decoder,
        Err(err) => {
            let _ = protocol::send_message(
                fd,
                &protocol::Reply::Error {
                    message: format!("{err:#}"),
                },
                &[],
            );
            return Err(err);
        }
    };

    protocol::send_message(
        fd,
        &protocol::Reply::Ready {
            width: decoder.width,
            height: decoder.height,
        },
        &[],
    )?;

    let mut held: HashMap<u64, DecodedFrame> = HashMap::new();
    let mut next_id: u64 = 1;

    loop {
        let (command, extra) = protocol::recv_message::<protocol::Command>(fd)?;
        if !extra.is_empty() {
            bail!("command carried unexpected file descriptors");
        }

        match command {
            protocol::Command::Next => {
                if held.len() >= protocol::MAX_IN_FLIGHT {
                    let message = format!("too many unreleased frames ({})", held.len());
                    let _ = protocol::send_message(
                        fd,
                        &protocol::Reply::Error {
                            message: message.clone(),
                        },
                        &[],
                    );
                    bail!("{message}");
                }

                let Some(decoded) = decoder.next_frame(args.once)? else {
                    protocol::send_message(fd, &protocol::Reply::End, &[])?;
                    continue;
                };

                let id = next_id;
                next_id += 1;

                let descriptor = match export_surface(&decoder, &decoded, id) {
                    Ok(descriptor) => descriptor,
                    Err(err) => {
                        let _ = protocol::send_message(
                            fd,
                            &protocol::Reply::Error {
                                message: format!("{err:#}"),
                            },
                            &[],
                        );
                        return Err(err);
                    }
                };

                let fds = descriptor_fds(&descriptor);
                let meta = descriptor_meta(&descriptor, &decoded, id);
                let sent = protocol::send_message(fd, &protocol::Reply::Frame(meta), &fds);
                close_fds(&fds);
                sent?;
                held.insert(id, decoded);
            }
            protocol::Command::Release { id } => {
                // Dropping the frame returns the surface to the VAAPI pool.
                drop(held.remove(&id));
            }
            protocol::Command::Rewind => decoder.rewind()?,
            protocol::Command::Quit => break,
        }
    }

    // The frames are released before the decoder, so the hardware frame pool
    // outlives every frame that references it.
    drop(held);
    Ok(())
}

/// A decoded frame that the helper owns.
///
/// The clone keeps a reference to the hardware frame, so the VA-API surface
/// is not recycled while the compositor samples the imported dmabuf.
struct DecodedFrame {
    frame: *mut ffi::AVFrame,
    surface: ffi::VASurfaceID,
    width: u32,
    height: u32,
}

impl Drop for DecodedFrame {
    fn drop(&mut self) {
        // SAFETY: the pointer comes from `av_frame_clone` and is only freed
        // once. `av_frame_free` clears it, so a second call is a no-op.
        unsafe { ffi::av_frame_free(&mut self.frame) };
    }
}

/// Export the VA-API surface behind `decoded` and print its DRM layout.
fn export_frame(decoder: &Decoder, decoded: &DecodedFrame, index: u32, quiet: bool) -> Result<()> {
    let descriptor = export_surface(decoder, decoded, u64::from(index))?;

    let object_count = (descriptor.num_objects as usize).min(descriptor.objects.len());
    let layer_count = (descriptor.num_layers as usize).min(descriptor.layers.len());

    if !quiet {
        println!(
            "frame {index}: {}x{} fourcc=0x{:08x} objects={} layers={}",
            descriptor.width,
            descriptor.height,
            descriptor.fourcc,
            descriptor.num_objects,
            descriptor.num_layers
        );

        for (object_index, object) in descriptor.objects[..object_count].iter().enumerate() {
            println!(
                "  object {object_index}: fd={} size={} modifier=0x{:016x}",
                object.fd, object.size, object.drm_format_modifier
            );
        }

        for (layer_index, layer) in descriptor.layers[..layer_count].iter().enumerate() {
            println!(
                "  layer {layer_index}: fourcc=0x{:08x} planes={}",
                layer.drm_format, layer.num_planes
            );
            let plane_count = (layer.num_planes as usize).min(layer.offset.len());
            for plane in 0..plane_count {
                println!(
                    "    plane {plane}: object={} offset={} pitch={}",
                    layer.object_index[plane], layer.offset[plane], layer.pitch[plane]
                );
            }
        }
    }

    close_fds(&descriptor_fds(&descriptor));
    Ok(())
}

/// Export the surface of a decoded frame as a DRM PRIME descriptor.
fn export_surface(
    decoder: &Decoder,
    decoded: &DecodedFrame,
    index: u64,
) -> Result<VaDrmPrimeSurfaceDescriptor> {
    let display = va_display(decoder)?;
    if decoded.surface == 0 {
        bail!("frame {index}: VA-API surface id is zero");
    }

    let mut descriptor: VaDrmPrimeSurfaceDescriptor = unsafe { std::mem::zeroed() };
    let status = unsafe {
        vaExportSurfaceHandle(
            display,
            decoded.surface,
            VA_SURFACE_ATTRIB_MEM_TYPE_DRM_PRIME_2,
            0,
            &mut descriptor,
        )
    };
    if status != VA_STATUS_SUCCESS {
        bail!(
            "frame {index}: vaExportSurfaceHandle failed: {}",
            va_error(status)
        );
    }
    if descriptor.num_objects == 0 {
        bail!("frame {index}: the exported surface has no objects");
    }
    Ok(descriptor)
}

/// The VA-API display of the decoder's hardware device.
fn va_display(decoder: &Decoder) -> Result<ffi::VADisplay> {
    let hw_device = unsafe { (*decoder.codec).hw_device_ctx };
    if hw_device.is_null() {
        bail!("decoder has no hardware device context");
    }
    let device = unsafe { (*hw_device).data as *mut ffi::AVHWDeviceContext };
    if device.is_null() {
        bail!("hardware device context is empty");
    }
    let vaapi = unsafe { (*device).hwctx as *mut ffi::AVVAAPIDeviceContext };
    if vaapi.is_null() {
        bail!("VA-API device context is empty");
    }
    let display = unsafe { (*vaapi).display };
    if display.is_null() {
        bail!("VA-API display is empty");
    }
    Ok(display)
}

/// The dmabuf descriptors of an exported surface, in object order.
fn descriptor_fds(descriptor: &VaDrmPrimeSurfaceDescriptor) -> Vec<RawFd> {
    let count = (descriptor.num_objects as usize).min(descriptor.objects.len());
    descriptor.objects[..count]
        .iter()
        .filter(|object| object.fd >= 0)
        .map(|object| object.fd)
        .collect()
}

/// Close exported descriptors. The receiver keeps its own copies.
fn close_fds(fds: &[RawFd]) {
    for fd in fds {
        unsafe { libc::close(*fd) };
    }
}

/// Describe an exported surface for the wire protocol.
fn descriptor_meta(
    descriptor: &VaDrmPrimeSurfaceDescriptor,
    decoded: &DecodedFrame,
    id: u64,
) -> protocol::FrameMeta {
    let object_count = (descriptor.num_objects as usize).min(descriptor.objects.len());
    let layer_count = (descriptor.num_layers as usize).min(descriptor.layers.len());

    let objects = descriptor.objects[..object_count]
        .iter()
        .map(|object| protocol::ObjectMeta {
            size: object.size,
            modifier: object.drm_format_modifier,
        })
        .collect();

    let layers = descriptor.layers[..layer_count]
        .iter()
        .map(|layer| {
            let plane_count = (layer.num_planes as usize).min(layer.offset.len());
            protocol::LayerMeta {
                format: layer.drm_format,
                planes: (0..plane_count)
                    .map(|plane| protocol::PlaneMeta {
                        object: layer.object_index[plane],
                        offset: layer.offset[plane],
                        pitch: layer.pitch[plane],
                    })
                    .collect(),
            }
        })
        .collect();

    protocol::FrameMeta {
        id,
        surface: decoded.surface,
        width: decoded.width,
        height: decoded.height,
        surface_width: descriptor.width,
        surface_height: descriptor.height,
        objects,
        layers,
    }
}

struct Decoder {
    format: *mut ffi::AVFormatContext,
    codec: *mut ffi::AVCodecContext,
    hw_device: *mut ffi::AVBufferRef,
    packet: *mut ffi::AVPacket,
    frame: *mut ffi::AVFrame,
    stream_index: c_int,
    width: u32,
    height: u32,
    /// Frames that were decoded but not handed out yet.
    decoded: VecDeque<DecodedFrame>,
    /// The pending packet was read but not accepted by the decoder yet.
    packet_ready: bool,
    /// The demuxer reached the end of the stream.
    eof: bool,
    /// The decoder was flushed with a null packet.
    flushed: bool,
}

impl Decoder {
    fn open(path: &Path, device: Option<&str>, pool: u32) -> Result<Self> {
        let path = CString::new(path.as_os_str().as_encoded_bytes())
            .with_context(|| format!("video path contains a NUL byte: {}", path.display()))?;
        let device = device
            .map(|device| CString::new(device).context("device path contains a NUL byte"))
            .transpose()?;

        let mut format = std::ptr::null_mut();
        let ret = unsafe {
            ffi::avformat_open_input(
                &mut format,
                path.as_ptr(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        if ret < 0 {
            bail!("cannot open input: {}", ffmpeg_error(ret));
        }
        let mut decoder = Self {
            format,
            codec: std::ptr::null_mut(),
            hw_device: std::ptr::null_mut(),
            packet: std::ptr::null_mut(),
            frame: std::ptr::null_mut(),
            stream_index: -1,
            width: 0,
            height: 0,
            decoded: VecDeque::new(),
            packet_ready: false,
            eof: false,
            flushed: false,
        };

        let ret = unsafe { ffi::avformat_find_stream_info(decoder.format, std::ptr::null_mut()) };
        check(ret, "cannot read stream information")?;

        let stream_index = unsafe {
            ffi::av_find_best_stream(
                decoder.format,
                ffi::AVMediaType::AVMEDIA_TYPE_VIDEO,
                -1,
                -1,
                std::ptr::null_mut(),
                0,
            )
        };
        if stream_index < 0 {
            bail!("no video stream: {}", ffmpeg_error(stream_index));
        }
        decoder.stream_index = stream_index;

        let stream = unsafe { *(*decoder.format).streams.add(stream_index as usize) };
        if stream.is_null() {
            bail!("video stream is missing");
        }
        let parameters = unsafe { (*stream).codecpar };
        if parameters.is_null() {
            bail!("video stream has no codec parameters");
        }
        let codec = unsafe { ffi::avcodec_find_decoder((*parameters).codec_id) };
        if codec.is_null() {
            bail!("no decoder for the video codec");
        }

        let codec_context = unsafe { ffi::avcodec_alloc_context3(codec) };
        if codec_context.is_null() {
            bail!("cannot allocate a decoder context");
        }
        decoder.codec = codec_context;

        let ret = unsafe { ffi::avcodec_parameters_to_context(codec_context, parameters) };
        check(ret, "cannot copy codec parameters")?;

        let mut hw_device = std::ptr::null_mut();
        let ret = unsafe {
            ffi::av_hwdevice_ctx_create(
                &mut hw_device,
                ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI,
                device
                    .as_ref()
                    .map_or(std::ptr::null(), |device| device.as_ptr()),
                std::ptr::null_mut(),
                0,
            )
        };
        check(ret, "cannot create the VA-API device")?;
        if hw_device.is_null() {
            bail!("VA-API device creation returned an empty context");
        }
        decoder.hw_device = hw_device;

        // An explicit initial pool bounds how many surfaces the decoder starts
        // with. The decoder still needs its reference frames, so a value below
        // the decoded picture buffer may only move allocations between VRAM
        // and GTT or stall the decoder. Zero keeps the decoder default.
        if pool > 0 {
            let mut frames_ref = unsafe { ffi::av_hwframe_ctx_alloc(hw_device) };
            if frames_ref.is_null() {
                bail!("cannot allocate the VA-API frame pool");
            }
            let frames = unsafe { (*frames_ref).data as *mut ffi::AVHWFramesContext };
            if frames.is_null() {
                unsafe { ffi::av_buffer_unref(&mut frames_ref) };
                bail!("the VA-API frame pool has no context");
            }
            let width = unsafe { (*codec_context).width };
            let height = unsafe { (*codec_context).height };
            unsafe {
                (*frames).format = ffi::AVPixelFormat::AV_PIX_FMT_VAAPI;
                (*frames).sw_format = ffi::AVPixelFormat::AV_PIX_FMT_NV12;
                (*frames).width = width;
                (*frames).height = height;
                (*frames).initial_pool_size = pool as i32;
            }
            let ret = unsafe { ffi::av_hwframe_ctx_init(frames_ref) };
            if ret < 0 {
                unsafe { ffi::av_buffer_unref(&mut frames_ref) };
                bail!(
                    "cannot initialize the VA-API frame pool: {}",
                    ffmpeg_error(ret)
                );
            }
            let actual = unsafe { (*frames).initial_pool_size };
            eprintln!("VA-API frame pool: {actual} surfaces");
            let frames_ref_for_codec = unsafe { ffi::av_buffer_ref(frames_ref) };
            unsafe { ffi::av_buffer_unref(&mut frames_ref) };
            if frames_ref_for_codec.is_null() {
                bail!("cannot reference the VA-API frame pool");
            }
            unsafe { (*codec_context).hw_frames_ctx = frames_ref_for_codec };
        }

        let hw_ref = unsafe { ffi::av_buffer_ref(hw_device) };
        if hw_ref.is_null() {
            bail!("cannot reference the VA-API device context");
        }
        unsafe { (*codec_context).hw_device_ctx = hw_ref };
        unsafe { (*codec_context).get_format = Some(get_format) };

        let ret = unsafe { ffi::avcodec_open2(codec_context, codec, std::ptr::null_mut()) };
        check(ret, "cannot open the VA-API decoder")?;

        decoder.width = unsafe { (*codec_context).width }.max(0) as u32;
        decoder.height = unsafe { (*codec_context).height }.max(0) as u32;
        if decoder.width == 0 || decoder.height == 0 {
            bail!("decoder reported an empty frame size");
        }

        decoder.packet = unsafe { ffi::av_packet_alloc() };
        decoder.frame = unsafe { ffi::av_frame_alloc() };
        if decoder.packet.is_null() || decoder.frame.is_null() {
            bail!("cannot allocate decoder packets or frames");
        }

        Ok(decoder)
    }

    /// Decode the next frame.
    ///
    /// Returns `None` at the end of the stream when `once` is set. Otherwise
    /// the decoder seeks back to the start and continues, so the daemon can
    /// keep a wallpaper looping without restarting the helper.
    fn next_frame(&mut self, once: bool) -> Result<Option<DecodedFrame>> {
        loop {
            if let Some(frame) = self.decoded.pop_front() {
                return Ok(Some(frame));
            }

            if self.eof {
                if once {
                    return Ok(None);
                }
                self.rewind()?;
                continue;
            }

            if !self.packet_ready {
                let ret = unsafe { ffi::av_read_frame(self.format, self.packet) };
                if ret == ffi::AVERROR_EOF {
                    self.eof = true;
                    if !self.flushed {
                        self.flushed = true;
                        let send =
                            unsafe { ffi::avcodec_send_packet(self.codec, std::ptr::null()) };
                        if send != ffi::AVERROR_EOF {
                            check(send, "cannot flush decoder")?;
                        }
                    }
                    self.drain()?;
                    continue;
                }
                check(ret, "cannot read packet")?;

                if unsafe { (*self.packet).stream_index } != self.stream_index {
                    unsafe { ffi::av_packet_unref(self.packet) };
                    continue;
                }
                self.packet_ready = true;
            }

            let send = unsafe { ffi::avcodec_send_packet(self.codec, self.packet) };
            if send == ffi::AVERROR(libc::EAGAIN) {
                // The decoder wants its output drained before it accepts
                // another packet. The packet is retried after the drain.
                self.drain()?;
                if self.decoded.is_empty() {
                    bail!("the decoder is stuck");
                }
                continue;
            }
            unsafe { ffi::av_packet_unref(self.packet) };
            self.packet_ready = false;
            check(send, "cannot send packet")?;

            self.drain()?;
        }
    }

    /// Take every frame the decoder has ready.
    fn drain(&mut self) -> Result<()> {
        while self.decoded.len() < MAX_DRAIN {
            let ret = unsafe { ffi::avcodec_receive_frame(self.codec, self.frame) };
            if ret == ffi::AVERROR(libc::EAGAIN) || ret == ffi::AVERROR_EOF {
                return Ok(());
            }
            check(ret, "cannot receive frame")?;

            let format = unsafe { (*self.frame).format };
            if format != ffi::AVPixelFormat::AV_PIX_FMT_VAAPI as c_int {
                bail!("decoder returned pixel format {format}, expected VA-API");
            }
            let surface = unsafe { (*self.frame).data[3] as usize as ffi::VASurfaceID };
            let width = unsafe { (*self.frame).width }.max(0) as u32;
            let height = unsafe { (*self.frame).height }.max(0) as u32;

            let clone = unsafe { ffi::av_frame_clone(self.frame) };
            if clone.is_null() {
                bail!("cannot clone the decoded frame");
            }
            unsafe { ffi::av_frame_unref(self.frame) };

            self.decoded.push_back(DecodedFrame {
                frame: clone,
                surface,
                width,
                height,
            });
        }
        Ok(())
    }

    /// Seek back to the start of the stream and reset the decoder.
    fn rewind(&mut self) -> Result<()> {
        self.decoded.clear();
        if self.packet_ready {
            unsafe { ffi::av_packet_unref(self.packet) };
            self.packet_ready = false;
        }

        let stream = unsafe { *(*self.format).streams.add(self.stream_index as usize) };
        let start = unsafe { (*stream).start_time };
        let target = if start == i64::MIN { 0 } else { start.max(0) };

        let ret = unsafe {
            ffi::avformat_seek_file(
                self.format,
                self.stream_index,
                i64::MIN,
                target,
                i64::MAX,
                0,
            )
        };
        if ret < 0 {
            let ret = unsafe {
                ffi::av_seek_frame(
                    self.format,
                    self.stream_index,
                    target,
                    ffi::AVSEEK_FLAG_BACKWARD,
                )
            };
            check(ret, "cannot seek back to the start")?;
        }

        unsafe { ffi::avcodec_flush_buffers(self.codec) };
        self.eof = false;
        self.flushed = false;
        Ok(())
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        // The queued frames reference the decoder's hardware frame pool, so
        // they go first.
        self.decoded.clear();
        unsafe {
            if !self.frame.is_null() {
                ffi::av_frame_free(&mut self.frame);
            }
            if !self.packet.is_null() {
                ffi::av_packet_free(&mut self.packet);
            }
            if !self.codec.is_null() {
                ffi::avcodec_free_context(&mut self.codec);
            }
            if !self.hw_device.is_null() {
                ffi::av_buffer_unref(&mut self.hw_device);
            }
            if !self.format.is_null() {
                ffi::avformat_close_input(&mut self.format);
            }
        }
    }
}

/// Ask the decoder for a VA-API surface instead of a software frame.
unsafe extern "C" fn get_format(
    _codec: *mut ffi::AVCodecContext,
    formats: *const ffi::AVPixelFormat,
) -> ffi::AVPixelFormat {
    let mut current = formats;
    unsafe {
        while !current.is_null() && *current != ffi::AVPixelFormat::AV_PIX_FMT_NONE {
            if *current == ffi::AVPixelFormat::AV_PIX_FMT_VAAPI {
                return *current;
            }
            current = current.add(1);
        }
    }
    ffi::AVPixelFormat::AV_PIX_FMT_NONE
}

fn check(ret: c_int, what: &str) -> Result<()> {
    if ret < 0 {
        bail!("{what}: {}", ffmpeg_error(ret));
    }
    Ok(())
}

fn ffmpeg_error(ret: c_int) -> String {
    let mut buffer = [0 as c_char; 256];
    let result = unsafe { ffi::av_strerror(ret, buffer.as_mut_ptr(), buffer.len()) };
    if result < 0 {
        return format!("ffmpeg error {ret}");
    }
    unsafe { CStr::from_ptr(buffer.as_ptr()) }
        .to_string_lossy()
        .into_owned()
}

fn va_error(status: c_int) -> String {
    let message = unsafe { vaErrorStr(status) };
    if message.is_null() {
        format!("VA-API status {status}")
    } else {
        unsafe { CStr::from_ptr(message) }
            .to_string_lossy()
            .into_owned()
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
struct VaDrmPrimeObject {
    fd: c_int,
    size: u32,
    drm_format_modifier: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct VaDrmPrimeLayer {
    drm_format: u32,
    num_planes: u32,
    object_index: [u32; 4],
    offset: [u32; 4],
    pitch: [u32; 4],
}

#[repr(C)]
struct VaDrmPrimeSurfaceDescriptor {
    fourcc: u32,
    width: u32,
    height: u32,
    num_objects: u32,
    objects: [VaDrmPrimeObject; 4],
    num_layers: u32,
    layers: [VaDrmPrimeLayer; 4],
}

#[link(name = "va")]
unsafe extern "C" {
    fn vaExportSurfaceHandle(
        display: ffi::VADisplay,
        surface: ffi::VASurfaceID,
        mem_type: u32,
        flags: u32,
        descriptor: *mut VaDrmPrimeSurfaceDescriptor,
    ) -> c_int;
    fn vaErrorStr(status: c_int) -> *const c_char;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn libva_descriptor_matches_the_c_layout() {
        assert_eq!(std::mem::size_of::<VaDrmPrimeObject>(), 16);
        assert_eq!(std::mem::align_of::<VaDrmPrimeObject>(), 8);
        assert_eq!(std::mem::size_of::<VaDrmPrimeLayer>(), 56);
        assert_eq!(std::mem::align_of::<VaDrmPrimeLayer>(), 4);
        assert_eq!(std::mem::size_of::<VaDrmPrimeSurfaceDescriptor>(), 312);
        assert_eq!(std::mem::align_of::<VaDrmPrimeSurfaceDescriptor>(), 8);
    }
}
