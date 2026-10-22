//! Video decoding through the `ffmpeg` command line.
//!
//! Video is decoded out of process, scaled to a bounded size, and delivered as
//! raw NV12 frames over a pipe. Keeping the decoder outside the daemon has three
//! benefits: no C toolchain at build time, a decoder crash cannot take the
//! daemon down, and every codec `ffmpeg` supports works without extra crates.
//!
//! The source reads exactly one frame per `advance`, so memory stays at one
//! decoded frame regardless of clip length.

use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{FrameData, MIN_FRAME_DELAY};
use crate::util::dims;

/// Extensions routed to the video decoder before the image decoder is tried.
const VIDEO_EXTENSIONS: &[&str] = &[
    "mp4", "m4v", "mkv", "webm", "mov", "avi", "ogv", "ts", "m2ts", "mpg", "mpeg",
];

/// Hardware decode policy. `Auto` tries VA-API and falls back to software.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum HwAccel {
    #[default]
    Auto,
    Vaapi,
    #[serde(alias = "off", alias = "none")]
    Software,
}

#[derive(Debug, Clone, Copy)]
pub struct VideoOptions {
    pub max_width: u32,
    pub max_height: u32,
    /// Upper bound for the output frame rate.
    pub fps: u32,
    /// Play once instead of looping forever.
    pub once: bool,
    /// Decoder thread count. More threads decode faster but use more memory.
    pub threads: u32,
    pub hwaccel: HwAccel,
    /// Try the zero-copy dmabuf helper before the `ffmpeg` command line.
    /// Ignored unless the `video-dmabuf` feature is compiled in.
    #[cfg_attr(not(feature = "video-dmabuf"), allow(dead_code))]
    pub dmabuf: bool,
    /// VAAPI surface pool size for the dmabuf helper. Zero keeps the decoder
    /// default.
    #[cfg_attr(not(feature = "video-dmabuf"), allow(dead_code))]
    pub pool: u32,
}

impl Default for VideoOptions {
    fn default() -> Self {
        Self {
            max_width: 1920,
            max_height: 1080,
            fps: 30,
            once: false,
            threads: 2,
            hwaccel: HwAccel::Auto,
            dmabuf: false,
            pool: 0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Backend {
    Vaapi,
    Software,
}

impl Backend {
    fn name(self) -> &'static str {
        match self {
            Self::Vaapi => "vaapi",
            Self::Software => "software",
        }
    }
}

pub fn is_video_path(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .map(|extension| extension.to_ascii_lowercase())
        .is_some_and(|extension| VIDEO_EXTENSIONS.contains(&extension.as_str()))
}

pub struct Video {
    path: PathBuf,
    child: Option<Child>,
    stdout: Option<ChildStdout>,
    frame: FrameData,
    decode_fps: u32,
    delay: Duration,
    once: bool,
    threads: u32,
    backend: Backend,
}

impl Video {
    pub fn open(path: &Path, options: VideoOptions) -> Result<Self> {
        let probe = probe(path)?;
        let (width, height) = decode_size(
            probe.width,
            probe.height,
            options.max_width,
            options.max_height,
        );
        let (decode_fps, delay) = decode_rate(probe.fps, options.fps);

        let backends: &[Backend] = match options.hwaccel {
            HwAccel::Auto => &[Backend::Vaapi, Backend::Software],
            HwAccel::Vaapi => &[Backend::Vaapi],
            HwAccel::Software => &[Backend::Software],
        };

        let mut last_error = None;
        for &backend in backends {
            let mut video = Self {
                path: path.to_path_buf(),
                child: None,
                stdout: None,
                frame: FrameData::nv12(width, height, vec![0; FrameData::nv12_len(width, height)]),
                decode_fps,
                delay,
                once: options.once,
                threads: options.threads.max(1),
                backend,
            };
            match video.start() {
                Ok(()) => {
                    tracing::info!(
                        "video {}: {} decode, {}x{} at {} fps (CFR)",
                        path.display(),
                        backend.name(),
                        width,
                        height,
                        decode_fps
                    );
                    return Ok(video);
                }
                Err(err) => {
                    video.stop();
                    tracing::debug!(
                        "video {}: {} decode unavailable: {err:#}",
                        path.display(),
                        backend.name()
                    );
                    last_error = Some(err);
                }
            }
        }

        Err(last_error.unwrap_or_else(|| anyhow!("no usable video decoder backend")))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn current(&self) -> &FrameData {
        &self.frame
    }

    pub fn delay(&self) -> Duration {
        self.delay
    }

    /// Read the next frame. Returns false at the end of the stream.
    pub fn advance(&mut self) -> Result<bool> {
        let result = match self.stdout.as_mut() {
            Some(stdout) => stdout.read_exact(&mut self.frame.data),
            None => return Ok(false),
        };
        match result {
            Ok(()) => Ok(true),
            Err(err) if err.kind() == ErrorKind::UnexpectedEof => {
                // Reap the decoder instead of leaving a zombie behind when a
                // clip is played once and the wallpaper stays on its last frame.
                self.stop();
                Ok(false)
            }
            Err(err) => {
                Err(err).with_context(|| format!("cannot read video {}", self.path.display()))
            }
        }
    }

    /// Restart the stream from the first frame.
    pub fn rewind(&mut self) -> Result<()> {
        self.stop();
        self.start()
    }

    fn start(&mut self) -> Result<()> {
        let (width, height) = (self.frame.width, self.frame.height);
        let filters = filter_chain(self.backend, width, height, self.decode_fps);

        let mut command = Command::new("ffmpeg");
        command.args(["-nostdin", "-v", "error"]);
        if self.backend == Backend::Vaapi {
            command.args(["-hwaccel", "vaapi", "-hwaccel_output_format", "vaapi"]);
        }
        command
            .args(["-threads"])
            .arg(self.threads.to_string())
            .args(["-filter_threads", "1"]);
        if !self.once {
            // Loop inside one decoder process: no restart, no gap at the end.
            command.args(["-stream_loop", "-1"]);
        }
        // A failed VA-API probe is expected on machines without a usable
        // device; keep ffmpeg's error text out of the journal and report the
        // fallback through our own log instead.
        let stderr = match self.backend {
            Backend::Vaapi => Stdio::null(),
            Backend::Software => Stdio::inherit(),
        };
        let mut child = command
            .arg("-i")
            .arg(&self.path)
            .args(["-an", "-sn", "-dn", "-vf", &filters])
            .args(["-f", "rawvideo", "-pix_fmt", "nv12", "pipe:1"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(stderr)
            .spawn()
            .with_context(|| {
                format!(
                    "cannot start ffmpeg (video wallpapers need ffmpeg in PATH): {}",
                    self.path.display()
                )
            })?;

        let stdout = child
            .stdout
            .take()
            .context("ffmpeg did not expose its output pipe")?;
        self.child = Some(child);
        self.stdout = Some(stdout);

        if !self.advance()? {
            self.stop();
            bail!(
                "ffmpeg ({}) produced no frames for {} (unsupported codec, corrupt file, or unusable decoder)",
                self.backend.name(),
                self.path.display()
            );
        }
        Ok(())
    }

    fn stop(&mut self) {
        self.stdout = None;
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for Video {
    fn drop(&mut self) {
        self.stop();
    }
}

pub(super) struct Probe {
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) fps: f32,
    /// The stream reports one rate for both `avg_frame_rate` and
    /// `r_frame_rate`. The dmabuf helper decodes frames in order without
    /// resampling timestamps, so variable rate sources stay on the CLI path.
    #[cfg_attr(not(feature = "video-dmabuf"), allow(dead_code))]
    pub(super) constant_rate: bool,
    /// Container rotation in degrees. The helper does not rotate pixels.
    #[cfg_attr(not(feature = "video-dmabuf"), allow(dead_code))]
    pub(super) rotation: i64,
}

pub(super) fn probe(path: &Path) -> Result<Probe> {
    let output = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=width,height,avg_frame_rate,r_frame_rate:stream_tags=rotate:stream_side_data=rotation",
            "-of",
            "json",
        ])
        .arg(path)
        .output()
        .with_context(|| "cannot run ffprobe (video wallpapers need ffmpeg/ffprobe in PATH)")?;

    if !output.status.success() {
        let message = String::from_utf8_lossy(&output.stderr);
        bail!("ffprobe cannot read {}: {}", path.display(), message.trim());
    }

    parse_probe(&String::from_utf8_lossy(&output.stdout))
        .with_context(|| format!("cannot inspect video {}", path.display()))
}

fn parse_probe(json: &str) -> Result<Probe> {
    let value: Value = serde_json::from_str(json).context("ffprobe returned invalid JSON")?;
    let stream = value
        .get("streams")
        .and_then(Value::as_array)
        .and_then(|streams| streams.first())
        .context("no video stream found")?;

    let width = stream.get("width").and_then(Value::as_u64).unwrap_or(0) as u32;
    let height = stream.get("height").and_then(Value::as_u64).unwrap_or(0) as u32;
    if width == 0 || height == 0 {
        bail!("video has no usable dimensions");
    }

    let average = stream
        .get("avg_frame_rate")
        .and_then(Value::as_str)
        .filter(|rate| *rate != "0/0")
        .and_then(parse_rate);
    let real = stream
        .get("r_frame_rate")
        .and_then(Value::as_str)
        .filter(|rate| *rate != "0/0")
        .and_then(parse_rate);
    let fps = average.or(real).unwrap_or(30.0).clamp(1.0, 240.0);
    // A 23.976 stream is often reported as 24000/1001 average and 24/1 real.
    // Treat a one percent difference as the same constant rate; a genuinely
    // variable stream reports a much larger gap between its average and peak.
    let constant_rate = match (average, real) {
        (Some(average), Some(real)) => (average - real).abs() <= (real * 0.01).max(0.05),
        _ => true,
    };

    let rotation = stream_rotation(stream).unwrap_or(0);
    let (width, height) = if rotation.rem_euclid(180) == 90 {
        (height, width)
    } else {
        (width, height)
    };

    Ok(Probe {
        width,
        height,
        fps,
        constant_rate,
        rotation,
    })
}

fn stream_rotation(stream: &Value) -> Option<i64> {
    if let Some(rotation) = stream
        .get("tags")
        .and_then(|tags| tags.get("rotate"))
        .and_then(Value::as_str)
        .and_then(|value| value.trim().parse::<i64>().ok())
    {
        return Some(rotation);
    }

    stream
        .get("side_data_list")
        .and_then(Value::as_array)?
        .iter()
        .find_map(|entry| entry.get("rotation").and_then(Value::as_i64))
}

fn parse_rate(rate: &str) -> Option<f32> {
    let (numerator, denominator) = rate.split_once('/')?;
    let numerator: f32 = numerator.parse().ok()?;
    let denominator: f32 = denominator.parse().ok()?;
    if denominator == 0.0 || numerator <= 0.0 {
        return None;
    }
    Some(numerator / denominator)
}

/// Scale a source size down into the configured decode budget, preserving the
/// aspect ratio. Dimensions are rounded to even numbers for chroma comfort.
fn decode_size(width: u32, height: u32, max_width: u32, max_height: u32) -> (u32, u32) {
    let width = width.max(2);
    let height = height.max(2);
    let max_width = max_width.max(2);
    let max_height = max_height.max(2);

    if width <= max_width && height <= max_height {
        return (even(width), even(height));
    }

    let factor = (max_width as f32 / width as f32).min(max_height as f32 / height as f32);
    let scaled_width = round_even(width as f32 * factor);
    let scaled_height = round_even(height as f32 * factor);
    (even(scaled_width), even(scaled_height))
}

/// NV12 needs even dimensions: one chroma pair covers a 2x2 luma block.
fn even(value: u32) -> u32 {
    dims::round_down_even(value)
}

fn round_even(value: f32) -> u32 {
    let rounded = (value / 2.0).round() as u32 * 2;
    rounded.max(2)
}

/// Build the decoder filter chain.
///
/// The pipe carries raw frames without timestamps, so the daemon can only hold
/// each frame for one fixed interval. The `fps` filter resamples the decoded
/// timestamps to that constant rate, duplicating or dropping frames according
/// to the source presentation times. That keeps the duration of variable frame
/// rate clips exact and makes the frame-rate cap the same operation as
/// normalization.
fn filter_chain(backend: Backend, width: u32, height: u32, fps: u32) -> String {
    let fps = fps.clamp(1, 240);
    match backend {
        Backend::Vaapi => {
            // Hardware frames must be downloaded before the generic filter can
            // resample them.
            format!("scale_vaapi=w={width}:h={height},hwdownload,format=nv12,fps={fps}")
        }
        Backend::Software => format!("fps={fps},scale={width}:{height}:flags=bicubic"),
    }
}

/// Highest frame rate the fixed-step deadline can express. Below this the
/// delay would fall under `MIN_FRAME_DELAY` and playback would run slow.
const MAX_DECODE_FPS: u32 = 100;

/// Return the frame rate to decode at plus the matching delay.
pub(super) fn decode_rate(source: f32, cap: u32) -> (u32, Duration) {
    let source = source.clamp(1.0, MAX_DECODE_FPS as f32);
    let cap = cap.clamp(1, MAX_DECODE_FPS);
    let fps = if (cap as f32) < source {
        cap
    } else {
        (source.round() as u32).max(1)
    };
    let delay = Duration::from_secs_f32(1.0 / fps as f32).max(MIN_FRAME_DELAY);
    (fps, delay)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_video_extensions() {
        assert!(is_video_path(Path::new("/tmp/a.mp4")));
        assert!(is_video_path(Path::new("/tmp/a.MKV")));
        assert!(!is_video_path(Path::new("/tmp/a.png")));
        assert!(!is_video_path(Path::new("/tmp/a")));
    }

    #[test]
    fn parses_a_probe_result() {
        let probe = parse_probe(
            r#"{"streams":[{"width":3840,"height":2160,"avg_frame_rate":"30000/1001"}]}"#,
        )
        .unwrap();
        assert_eq!((probe.width, probe.height), (3840, 2160));
        assert!((probe.fps - 29.97).abs() < 0.01);
        assert!(probe.constant_rate);
        assert_eq!(probe.rotation, 0);
    }

    #[test]
    fn detects_a_variable_frame_rate() {
        let probe = parse_probe(
            r#"{"streams":[{"width":1920,"height":1080,"avg_frame_rate":"24/1","r_frame_rate":"30/1"}]}"#,
        )
        .unwrap();
        assert!(!probe.constant_rate);
    }

    #[test]
    fn treats_a_rounding_difference_as_constant() {
        let probe = parse_probe(
            r#"{"streams":[{"width":1920,"height":1080,"avg_frame_rate":"24000/1001","r_frame_rate":"24/1"}]}"#,
        )
        .unwrap();
        assert!(probe.constant_rate);
    }

    #[test]
    fn honours_rotation() {
        let probe =
            parse_probe(r#"{"streams":[{"width":1920,"height":1080,"tags":{"rotate":"90"}}]}"#)
                .unwrap();
        assert_eq!((probe.width, probe.height), (1080, 1920));
        assert_eq!(probe.rotation, 90);
    }

    #[test]
    fn scales_into_the_budget() {
        assert_eq!(decode_size(3840, 2160, 1920, 1080), (1920, 1080));
        assert_eq!(decode_size(1920, 1080, 1920, 1080), (1920, 1080));
        assert_eq!(decode_size(1080, 1920, 1920, 1080), (608, 1080));
        assert_eq!(decode_size(3840, 2160, 1280, 720), (1280, 720));
        // NV12 requires even dimensions, including sources that fit the budget.
        assert_eq!(decode_size(1919, 1079, 1920, 1080), (1918, 1078));
        assert_eq!(decode_size(1, 1, 1920, 1080), (2, 2));
    }

    #[test]
    fn parses_the_hwaccel_policy() {
        assert_eq!(
            serde_json::from_str::<HwAccel>("\"auto\"").unwrap(),
            HwAccel::Auto
        );
        assert_eq!(
            serde_json::from_str::<HwAccel>("\"vaapi\"").unwrap(),
            HwAccel::Vaapi
        );
        assert_eq!(
            serde_json::from_str::<HwAccel>("\"off\"").unwrap(),
            HwAccel::Software
        );
        assert_eq!(
            serde_json::from_str::<HwAccel>("\"none\"").unwrap(),
            HwAccel::Software
        );
    }

    #[test]
    fn caps_the_frame_rate() {
        let (fps, delay) = decode_rate(60.0, 30);
        assert_eq!(fps, 30);
        assert_eq!(delay.as_millis(), 33);
        let (fps, _) = decode_rate(24.0, 60);
        assert_eq!(fps, 24);
        // The timer floor must not make high rates play below their deadline.
        let (fps, delay) = decode_rate(240.0, 240);
        assert_eq!(fps, MAX_DECODE_FPS);
        assert_eq!(delay, MIN_FRAME_DELAY);
    }

    #[test]
    fn always_normalizes_to_a_constant_rate() {
        // Both backends must resample timestamps, even when the source rate is
        // below the cap, because the daemon paces every frame with one delay.
        let software = filter_chain(Backend::Software, 1920, 1080, 30);
        assert!(software.starts_with("fps=30,"));
        assert!(software.contains("scale=1920:1080"));

        let vaapi = filter_chain(Backend::Vaapi, 1280, 720, 24);
        assert!(vaapi.contains("hwdownload"));
        assert!(vaapi.contains("format=nv12"));
        assert!(vaapi.ends_with(",fps=24"));
    }
}
