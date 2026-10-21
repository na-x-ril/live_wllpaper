//! Dimension helpers for the video paths.
//!
//! NV12 stores one interleaved chroma pair per 2x2 luma block, so every
//! buffer, texture, and plane size must be even. The video sources, the
//! renderer, and the helper protocol all need the same rule, so it lives
//! here instead of being spelled out three times.

/// True when `value` is even.
pub const fn is_even(value: u32) -> bool {
    (value & 1) == 0
}

/// Round `value` down to the nearest even number, with a floor of two.
///
/// A size below two has no chroma block at all, so the smallest usable size
/// is two.
pub const fn round_down_even(value: u32) -> u32 {
    if value < 2 { 2 } else { value & !1 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_even_values() {
        assert!(is_even(0));
        assert!(is_even(2));
        assert!(is_even(1920));
        assert!(is_even(1080));
        assert!(!is_even(1));
        assert!(!is_even(1919));
    }

    #[test]
    fn rounds_down_to_even() {
        assert_eq!(round_down_even(1920), 1920);
        assert_eq!(round_down_even(1921), 1920);
        assert_eq!(round_down_even(1919), 1918);
        assert_eq!(round_down_even(3), 2);
        assert_eq!(round_down_even(0), 2);
        assert_eq!(round_down_even(1), 2);
    }
}
