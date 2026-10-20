//! XDG paths. Some helpers are used from M1 onward.

#![allow(dead_code)]

use std::path::PathBuf;

/// `$XDG_RUNTIME_DIR/lwp`, falling back to the system temp directory.
pub fn runtime_dir() -> PathBuf {
    let base = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    base.join("lwp")
}

pub fn config_dir() -> PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home().join(".config"));
    base.join("lwp")
}

pub fn cache_dir() -> PathBuf {
    let base = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home().join(".cache"));
    base.join("lwp")
}

pub fn state_dir() -> PathBuf {
    let base = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home().join(".local/state"));
    base.join("lwp")
}

/// One daemon socket per Wayland display.
pub fn socket_path() -> PathBuf {
    let display = std::env::var("WAYLAND_DISPLAY").unwrap_or_else(|_| "wayland-0".to_string());
    runtime_dir().join(format!("lwp-{}.sock", sanitize_display_name(&display)))
}

pub fn lock_path() -> PathBuf {
    runtime_dir().join("lwp.lock")
}

fn home() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"))
}

/// Keep display names filesystem-safe: `wayland-0` stays as-is, absolute
/// paths become a single path component.
pub fn sanitize_display_name(display: &str) -> String {
    display
        .chars()
        .map(|c| match c {
            'a'..='z' | 'A'..='Z' | '0'..='9' | '-' | '_' | '.' => c,
            _ => '_',
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_names_are_filesystem_safe() {
        assert_eq!(sanitize_display_name("wayland-0"), "wayland-0");
        assert_eq!(
            sanitize_display_name("/run/user/1000/wayland-1"),
            "_run_user_1000_wayland-1"
        );
        assert!(!sanitize_display_name("../x").contains('/'));
    }
}
