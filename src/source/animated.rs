//! Animated image decoding (GIF, APNG, animated WebP).
//!
//! Frames are decoded on demand and only the current frame is kept in memory.
//! `rewind` reopens the file, which keeps looping cheap and memory flat.

use std::fs::File;
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use image::AnimationDecoder;
use image::codecs::gif::GifDecoder;
use image::codecs::png::PngDecoder;
use image::codecs::webp::WebPDecoder;

use super::{FrameData, MIN_FRAME_DELAY};

type Stream = image::Frames<'static>;

pub struct Animated {
    path: PathBuf,
    stream: Stream,
    current: FrameData,
    delay: Duration,
}

impl Animated {
    pub fn open(path: &Path) -> Result<Option<Self>> {
        let Some(stream) = open_stream(path)? else {
            return Ok(None);
        };

        let mut source = Self {
            path: path.to_path_buf(),
            stream,
            current: FrameData::rgba(0, 0, Vec::new()),
            delay: MIN_FRAME_DELAY,
        };

        // A decoder may hand out an empty stream for a static image (for
        // example a PNG without an `acTL` chunk). Treat that as "not
        // animated" so the caller can fall back to the still-image path.
        if !source.read_next()? {
            return Ok(None);
        }
        Ok(Some(source))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn current(&self) -> &FrameData {
        &self.current
    }

    pub fn delay(&self) -> Duration {
        self.delay
    }

    /// Advance to the next frame. Returns false at the end of the sequence.
    pub fn advance(&mut self) -> Result<bool> {
        self.read_next()
    }

    pub fn rewind(&mut self) -> Result<()> {
        let Some(stream) = open_stream(&self.path)? else {
            bail!("animation is no longer readable: {}", self.path.display());
        };
        self.stream = stream;
        if !self.read_next()? {
            bail!("animation has no frames: {}", self.path.display());
        }
        Ok(())
    }

    fn read_next(&mut self) -> Result<bool> {
        let frame = match self.stream.next() {
            Some(Ok(frame)) => frame,
            Some(Err(err)) => {
                return Err(err).with_context(|| format!("decode failed: {}", self.path.display()));
            }
            None => return Ok(false),
        };

        let (numerator, denominator) = frame.delay().numer_denom_ms();
        let millis = numerator
            .checked_div(denominator)
            .unwrap_or(MIN_FRAME_DELAY.as_millis() as u32)
            .max(MIN_FRAME_DELAY.as_millis() as u32);

        let buffer = frame.into_buffer();
        let (width, height) = buffer.dimensions();
        self.current = FrameData::rgba(width, height, buffer.into_raw());
        self.delay = Duration::from_millis(u64::from(millis));
        Ok(true)
    }
}

fn open_stream(path: &Path) -> Result<Option<Stream>> {
    let format = image::ImageFormat::from_path(path)
        .with_context(|| format!("cannot detect format of {}", path.display()))?;

    match format {
        image::ImageFormat::Gif => {
            let file = BufReader::new(File::open(path)?);
            let decoder = GifDecoder::new(file)
                .with_context(|| format!("cannot read GIF {}", path.display()))?;
            Ok(Some(decoder.into_frames()))
        }
        image::ImageFormat::Png => {
            let file = BufReader::new(File::open(path)?);
            let decoder = PngDecoder::new(file)?;
            match decoder.apng() {
                Ok(apng) => Ok(Some(apng.into_frames())),
                Err(_) => Ok(None),
            }
        }
        image::ImageFormat::WebP => {
            let file = BufReader::new(File::open(path)?);
            let decoder = WebPDecoder::new(file)?;
            if !decoder.has_animation() {
                return Ok(None);
            }
            Ok(Some(decoder.into_frames()))
        }
        _ => Ok(None),
    }
}
