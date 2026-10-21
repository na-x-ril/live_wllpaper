//! VA-API decode helper for the zero-copy dmabuf path.
//!
//! This binary is built only with the `video-dmabuf` feature. It decodes a
//! video through VA-API and exports each surface as a DRM PRIME dmabuf. The
//! current probe prints the exported layout; the daemon will later receive the
//! fds over a Unix socket.
//!
//! The helper is intentionally separate from the daemon so a decoder bug or a
//! driver crash cannot take the compositor down. The fallback path in
//! `src/source/video.rs` keeps using the `ffmpeg` command line.

use std::ffi::{CStr, CString, c_char, c_int};
use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{Context, Result, bail};
use clap::Parser;
use ffmpeg_sys_next as ffi;

const VA_SURFACE_ATTRIB_MEM_TYPE_DRM_PRIME_2: u32 = 0x4000_0000;
const VA_STATUS_SUCCESS: c_int = 0;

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
}

fn main() -> Result<()> {
    let args = Args::parse();
    // Keep FFmpeg's own probe output out of the helper's stdout contract.
    unsafe { ffi::av_log_set_level(ffi::AV_LOG_ERROR) };
    probe(&args)
}

fn probe(args: &Args) -> Result<()> {
    let started = Instant::now();
    let mut decoder = Decoder::open(&args.path, args.device.as_deref())?;
    println!(
        "decoder: {}x{} stream={}",
        decoder.width, decoder.height, decoder.stream_index
    );

    let mut seen = 0u32;
    let mut exported = 0u32;
    let mut limit_reached = false;

    'read: loop {
        let ret = unsafe { ffi::av_read_frame(decoder.format, decoder.packet) };
        if ret == ffi::AVERROR_EOF {
            break;
        }
        if ret < 0 {
            bail!("cannot read packet: {}", ffmpeg_error(ret));
        }

        if unsafe { (*decoder.packet).stream_index } != decoder.stream_index {
            unsafe { ffi::av_packet_unref(decoder.packet) };
            continue;
        }

        let mut send = unsafe { ffi::avcodec_send_packet(decoder.codec, decoder.packet) };
        if send == ffi::AVERROR(libc::EAGAIN) {
            // The decoder wants its pending output drained before accepting
            // another packet. The packet is retried after the drain.
            if receive_frames(
                &mut decoder,
                &mut seen,
                &mut exported,
                args.frames,
                args.quiet,
            )? {
                limit_reached = true;
                break 'read;
            }
            send = unsafe { ffi::avcodec_send_packet(decoder.codec, decoder.packet) };
        }
        unsafe { ffi::av_packet_unref(decoder.packet) };
        check(send, "cannot send packet")?;

        if receive_frames(
            &mut decoder,
            &mut seen,
            &mut exported,
            args.frames,
            args.quiet,
        )? {
            limit_reached = true;
            break 'read;
        }
    }

    if !limit_reached {
        let send = unsafe { ffi::avcodec_send_packet(decoder.codec, std::ptr::null()) };
        if send != ffi::AVERROR_EOF {
            check(send, "cannot flush decoder")?;
            receive_frames(
                &mut decoder,
                &mut seen,
                &mut exported,
                args.frames,
                args.quiet,
            )?;
        }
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

/// Receive all currently available frames. Returns true when the export limit
/// was reached.
fn receive_frames(
    decoder: &mut Decoder,
    seen: &mut u32,
    exported: &mut u32,
    limit: u32,
    quiet: bool,
) -> Result<bool> {
    loop {
        let ret = unsafe { ffi::avcodec_receive_frame(decoder.codec, decoder.frame) };
        if ret == ffi::AVERROR(libc::EAGAIN) || ret == ffi::AVERROR_EOF {
            return Ok(false);
        }
        check(ret, "cannot receive frame")?;

        export_frame(decoder, *seen, quiet)?;
        *seen += 1;
        *exported += 1;
        unsafe { ffi::av_frame_unref(decoder.frame) };

        if limit != 0 && *exported >= limit {
            return Ok(true);
        }
    }
}

/// Export the VA-API surface behind `frame` and print its DRM layout.
fn export_frame(decoder: &Decoder, index: u32, quiet: bool) -> Result<()> {
    let format = unsafe { (*decoder.frame).format };
    if format != ffi::AVPixelFormat::AV_PIX_FMT_VAAPI as c_int {
        bail!("frame {index}: decoder returned pixel format {format}, expected VA-API");
    }

    let hw_device = unsafe { (*decoder.codec).hw_device_ctx };
    if hw_device.is_null() {
        bail!("frame {index}: decoder has no hardware device context");
    }
    let device = unsafe { (*hw_device).data as *mut ffi::AVHWDeviceContext };
    if device.is_null() {
        bail!("frame {index}: hardware device context is empty");
    }
    let vaapi = unsafe { (*device).hwctx as *mut ffi::AVVAAPIDeviceContext };
    if vaapi.is_null() {
        bail!("frame {index}: VA-API device context is empty");
    }
    let display = unsafe { (*vaapi).display };
    let surface = unsafe { (*decoder.frame).data[3] as usize as ffi::VASurfaceID };
    if surface == 0 {
        bail!("frame {index}: VA-API surface id is zero");
    }

    let mut descriptor: VaDrmPrimeSurfaceDescriptor = unsafe { std::mem::zeroed() };
    let status = unsafe {
        vaExportSurfaceHandle(
            display,
            surface,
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

    // The daemon path will send these fds over SCM_RIGHTS. The probe closes
    // them after printing the layout.
    for object in descriptor.objects[..object_count].iter() {
        if object.fd >= 0 {
            unsafe { libc::close(object.fd) };
        }
    }

    Ok(())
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
}

impl Decoder {
    fn open(path: &Path, device: Option<&str>) -> Result<Self> {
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
}

impl Drop for Decoder {
    fn drop(&mut self) {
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
