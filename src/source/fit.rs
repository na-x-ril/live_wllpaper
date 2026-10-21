//! Fit math. All work happens in UV space so the CPU never resamples pixels.

use crate::cli::Fit;

#[derive(Debug, Clone, Copy, Default)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Rect {
    #[allow(dead_code)]
    pub fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w, h }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct UvTransform {
    pub offset: [f32; 2],
    pub scale: [f32; 2],
    /// Draw black outside [0, 1] (contain and center).
    pub clamp_uv: f32,
}

/// Compute the UV transform for one output.
///
/// `image` and `output` are in pixels. `span` is `Some((union, sub))` for the
/// span fit, where both rectangles are in logical layout pixels.
pub fn compute(
    fit: Fit,
    image: (u32, u32),
    output: (u32, u32),
    span: Option<(Rect, Rect)>,
) -> UvTransform {
    let image_w = image.0.max(1) as f32;
    let image_h = image.1.max(1) as f32;
    let out_w = output.0.max(1) as f32;
    let out_h = output.1.max(1) as f32;

    match fit {
        Fit::Fill => UvTransform {
            offset: [0.0, 0.0],
            scale: [1.0, 1.0],
            clamp_uv: 0.0,
        },
        Fit::Cover => cover(image_w, image_h, out_w, out_h),
        Fit::Contain => contain(image_w, image_h, out_w, out_h),
        Fit::Center => center(image_w, image_h, out_w, out_h),
        Fit::Tile => UvTransform {
            offset: [0.0, 0.0],
            scale: [out_w / image_w, out_h / image_h],
            clamp_uv: 0.0,
        },
        Fit::Span => match span {
            Some((union, sub)) => span_transform(image_w, image_h, union, sub),
            // Fall back to cover until the layout is known.
            None => cover(image_w, image_h, out_w, out_h),
        },
    }
}

fn cover(image_w: f32, image_h: f32, out_w: f32, out_h: f32) -> UvTransform {
    let factor = (out_w / image_w).max(out_h / image_h);
    let shown_w = image_w * factor;
    let shown_h = image_h * factor;
    let scale_x = out_w / shown_w;
    let scale_y = out_h / shown_h;
    UvTransform {
        offset: [(1.0 - scale_x) * 0.5, (1.0 - scale_y) * 0.5],
        scale: [scale_x, scale_y],
        clamp_uv: 0.0,
    }
}

fn contain(image_w: f32, image_h: f32, out_w: f32, out_h: f32) -> UvTransform {
    let factor = (out_w / image_w).min(out_h / image_h);
    let shown_w = image_w * factor;
    let shown_h = image_h * factor;
    let scale_x = out_w / shown_w;
    let scale_y = out_h / shown_h;
    UvTransform {
        offset: [(1.0 - scale_x) * 0.5, (1.0 - scale_y) * 0.5],
        scale: [scale_x, scale_y],
        clamp_uv: 1.0,
    }
}

fn center(image_w: f32, image_h: f32, out_w: f32, out_h: f32) -> UvTransform {
    let scale_x = out_w / image_w;
    let scale_y = out_h / image_h;
    UvTransform {
        offset: [(1.0 - scale_x) * 0.5, (1.0 - scale_y) * 0.5],
        scale: [scale_x, scale_y],
        clamp_uv: 1.0,
    }
}

fn span_transform(image_w: f32, image_h: f32, union: Rect, sub: Rect) -> UvTransform {
    let base = cover(image_w, image_h, union.w.max(1.0), union.h.max(1.0));
    let union_w = union.w.max(1.0);
    let union_h = union.h.max(1.0);

    let local_x = (sub.x - union.x) / union_w;
    let local_y = (sub.y - union.y) / union_h;
    let local_w = sub.w / union_w;
    let local_h = sub.h / union_h;

    UvTransform {
        offset: [
            base.offset[0] + local_x * base.scale[0],
            base.offset[1] + local_y * base.scale[1],
        ],
        scale: [base.scale[0] * local_w, base.scale[1] * local_h],
        clamp_uv: 0.0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cover_crops_the_long_axis() {
        let uv = compute(Fit::Cover, (100, 100), (200, 100), None);
        assert!((uv.scale[0] - 1.0).abs() < 1e-6);
        assert!((uv.scale[1] - 0.5).abs() < 1e-6);
        assert!((uv.offset[1] - 0.25).abs() < 1e-6);
    }

    #[test]
    fn contain_letterboxes() {
        let uv = compute(Fit::Contain, (100, 100), (200, 100), None);
        assert!((uv.scale[0] - 2.0).abs() < 1e-6);
        assert!((uv.scale[1] - 1.0).abs() < 1e-6);
        assert!((uv.offset[0] + 0.5).abs() < 1e-6);
        assert!(uv.clamp_uv > 0.5);
    }

    #[test]
    fn fill_is_identity() {
        let uv = compute(Fit::Fill, (10, 20), (300, 400), None);
        assert_eq!(uv.offset, [0.0, 0.0]);
        assert_eq!(uv.scale, [1.0, 1.0]);
    }
}
