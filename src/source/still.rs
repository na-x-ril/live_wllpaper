//! Still image decoding with EXIF orientation.

use std::fs::File;
use std::io::BufReader;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use image::DynamicImage;

use super::{FrameData, MAX_PIXELS};

pub struct Still {
    path: PathBuf,
    frame: FrameData,
}

impl Still {
    pub fn open(path: &Path) -> Result<Self> {
        let orientation = exif_orientation(path).unwrap_or(1);
        let reader = image::ImageReader::open(path)
            .with_context(|| format!("cannot open {}", path.display()))?
            .with_guessed_format()
            .with_context(|| format!("cannot read {}", path.display()))?;
        let image = reader
            .decode()
            .with_context(|| format!("cannot decode {}", path.display()))?;

        let image = apply_orientation(image, orientation);
        let image = image.to_rgba8();
        let (width, height) = image.dimensions();

        let pixels = u64::from(width) * u64::from(height);
        if pixels > MAX_PIXELS {
            bail!("image is too large: {width}x{height} ({pixels} pixels, limit {MAX_PIXELS})");
        }

        Ok(Self {
            path: path.to_path_buf(),
            frame: FrameData::rgba(width, height, image.into_raw()),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn current(&self) -> &FrameData {
        &self.frame
    }
}

fn apply_orientation(image: DynamicImage, orientation: u32) -> DynamicImage {
    match orientation {
        2 => image.fliph(),
        3 => image.rotate180(),
        4 => image.flipv(),
        5 => image.rotate90().fliph(),
        6 => image.rotate90(),
        7 => image.rotate270().fliph(),
        8 => image.rotate270(),
        _ => image,
    }
}

fn exif_orientation(path: &Path) -> Option<u32> {
    let file = File::open(path).ok()?;
    let mut reader = BufReader::new(file);
    let exif = exif::Reader::new().read_from_container(&mut reader).ok()?;
    let field = exif.get_field(exif::Tag::Orientation, exif::In::PRIMARY)?;
    field.value.get_uint(0)
}
