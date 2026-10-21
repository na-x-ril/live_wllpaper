//! Wallpaper sources: still images and animated images.
//!
//! A source owns decoded pixels. The renderer uploads them to a GPU texture;
//! playback advances one frame at a time so memory stays bounded.

pub mod animated;
pub mod fit;
pub mod still;
pub mod video;
#[cfg(feature = "video-dmabuf")]
pub mod video_dmabuf;

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};

use crate::cli::Fit;

/// Safety cap for decoded still images.
pub const MAX_PIXELS: u64 = 100_000_000;
/// Minimum animation delay, to avoid callback floods.
pub const MIN_FRAME_DELAY: Duration = Duration::from_millis(10);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PixelFormat {
    /// Four bytes per pixel, sRGB encoded.
    Rgba,
    /// One byte per luma sample plus one interleaved chroma pair per 2x2 block.
    Nv12,
}

#[derive(Debug, Clone)]
pub struct FrameData {
    pub width: u32,
    pub height: u32,
    pub format: PixelFormat,
    pub data: Vec<u8>,
}

impl FrameData {
    pub fn rgba(width: u32, height: u32, data: Vec<u8>) -> Self {
        debug_assert_eq!(data.len(), Self::rgba_len(width, height));
        Self {
            width,
            height,
            format: PixelFormat::Rgba,
            data,
        }
    }

    pub fn nv12(width: u32, height: u32, data: Vec<u8>) -> Self {
        debug_assert_eq!(data.len(), Self::nv12_len(width, height));
        Self {
            width,
            height,
            format: PixelFormat::Nv12,
            data,
        }
    }

    /// Bytes in the tightly packed RGBA representation.
    pub fn rgba_len(width: u32, height: u32) -> usize {
        width as usize * height as usize * 4
    }

    /// Bytes in the tightly packed NV12 representation.
    pub fn nv12_len(width: u32, height: u32) -> usize {
        width as usize * height as usize * 3 / 2
    }
}

pub enum Source {
    Static(still::Still),
    Animated(animated::Animated),
    Video(video::Video),
    #[cfg(feature = "video-dmabuf")]
    DmabufVideo(video_dmabuf::DmabufVideo),
}

impl Source {
    pub fn open(path: &Path, video_options: video::VideoOptions) -> Result<Self> {
        if !path.is_file() {
            bail!("not a regular file: {}", path.display());
        }

        if video::is_video_path(path) {
            #[cfg(feature = "video-dmabuf")]
            if video_options.dmabuf {
                match video_dmabuf::DmabufVideo::open(path, video_options) {
                    Ok(source) => return Ok(Self::DmabufVideo(source)),
                    Err(err) => tracing::debug!(
                        "video {}: dmabuf decode unavailable: {err:#}",
                        path.display()
                    ),
                }
            }
            return Ok(Self::Video(video::Video::open(path, video_options)?));
        }

        let format = image::ImageFormat::from_path(path)
            .with_context(|| format!("cannot detect image format of {}", path.display()))?;

        if matches!(
            format,
            image::ImageFormat::Gif | image::ImageFormat::Png | image::ImageFormat::WebP
        ) {
            if let Some(animated) = animated::Animated::open(path)? {
                return Ok(Self::Animated(animated));
            }
        }

        Ok(Self::Static(still::Still::open(path)?))
    }

    pub fn is_animated(&self) -> bool {
        match self {
            Self::Animated(_) | Self::Video(_) => true,
            #[cfg(feature = "video-dmabuf")]
            Self::DmabufVideo(_) => true,
            _ => false,
        }
    }

    pub fn is_dmabuf(&self) -> bool {
        #[cfg(feature = "video-dmabuf")]
        {
            matches!(self, Self::DmabufVideo(_))
        }
        #[cfg(not(feature = "video-dmabuf"))]
        {
            false
        }
    }

    pub fn kind(&self) -> &'static str {
        match self {
            Self::Static(_) => "still",
            Self::Animated(_) => "animation",
            Self::Video(_) => "video",
            #[cfg(feature = "video-dmabuf")]
            Self::DmabufVideo(_) => "video",
        }
    }

    pub fn path(&self) -> &Path {
        match self {
            Self::Static(source) => source.path(),
            Self::Animated(source) => source.path(),
            Self::Video(source) => source.path(),
            #[cfg(feature = "video-dmabuf")]
            Self::DmabufVideo(source) => source.path(),
        }
    }

    pub fn current(&self) -> &FrameData {
        match self {
            Self::Static(source) => source.current(),
            Self::Animated(source) => source.current(),
            Self::Video(source) => source.current(),
            #[cfg(feature = "video-dmabuf")]
            Self::DmabufVideo(source) => source.current(),
        }
    }

    /// Delay to wait before advancing past the current frame.
    pub fn delay(&self) -> Duration {
        match self {
            Self::Static(_) => Duration::ZERO,
            Self::Animated(source) => source.delay(),
            Self::Video(source) => source.delay(),
            #[cfg(feature = "video-dmabuf")]
            Self::DmabufVideo(source) => source.delay(),
        }
    }

    /// Advance to the next frame. Returns false at the end of the sequence.
    pub fn advance(&mut self) -> Result<bool> {
        match self {
            Self::Static(_) => Ok(false),
            Self::Animated(source) => source.advance(),
            Self::Video(source) => source.advance(),
            #[cfg(feature = "video-dmabuf")]
            Self::DmabufVideo(source) => source.advance(),
        }
    }

    pub fn rewind(&mut self) -> Result<()> {
        match self {
            Self::Static(_) => Ok(()),
            Self::Animated(source) => source.rewind(),
            Self::Video(source) => source.rewind(),
            #[cfg(feature = "video-dmabuf")]
            Self::DmabufVideo(source) => source.rewind(),
        }
    }

    /// Take the dmabuf frame produced by the last `advance`, if any.
    #[cfg(feature = "video-dmabuf")]
    pub fn take_dmabuf_frame(&mut self) -> Option<video_dmabuf::DmabufFrame> {
        match self {
            Self::DmabufVideo(source) => source.take_frame(),
            _ => None,
        }
    }
}

/// Resolved wallpaper assignment for one output.
#[derive(Debug, Clone)]
pub struct WallpaperSpec {
    pub source: PathBuf,
    pub fit: Fit,
    pub fps: u32,
    pub once: bool,
}
