//! TOML configuration: per-output rules and playlists.
//!
//! Everything is optional. A missing or empty file means "no wallpaper until
//! a client asks for one".

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::cli::{Fit, Transition};
use crate::source::video::HwAccel;
use crate::util::paths;

fn default_fade_ms() -> u64 {
    350
}

fn default_fps() -> u32 {
    30
}

fn default_video_max_width() -> u32 {
    1920
}

fn default_video_max_height() -> u32 {
    1080
}

fn default_video_threads() -> u32 {
    2
}

fn default_video_hwaccel() -> HwAccel {
    HwAccel::Auto
}

fn default_pause_on_occlusion() -> bool {
    true
}

fn default_occlusion_retry_ms() -> u64 {
    1000
}

fn default_video_pool_size() -> u32 {
    0
}

fn default_video_texture_cache() -> bool {
    false
}

fn default_video_texture_cache_size() -> usize {
    6
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct Config {
    #[serde(default)]
    pub daemon: DaemonSettings,
    #[serde(default, rename = "rule")]
    pub rules: Vec<Rule>,
    #[serde(default, rename = "playlist")]
    pub playlists: HashMap<String, PlaylistConfig>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct DaemonSettings {
    #[serde(default = "default_fade_ms")]
    pub fade_ms: u64,
    #[serde(default = "default_fps")]
    pub default_fps: u32,
    #[serde(default = "default_fit")]
    pub default_fit: Fit,
    #[serde(default = "default_transition")]
    pub default_transition: Transition,
    /// Upper bound for the video decode width. Larger values cost CPU and
    /// memory bandwidth; the GPU scales the frame to the output.
    #[serde(default = "default_video_max_width")]
    pub video_max_width: u32,
    #[serde(default = "default_video_max_height")]
    pub video_max_height: u32,
    /// Decoder threads. Two threads keep a 4K H.264 source running on a
    /// low-power CPU with a far smaller memory footprint than auto threading.
    #[serde(default = "default_video_threads")]
    pub video_threads: u32,
    /// Decode policy: `auto` tries VA-API and falls back to software, `vaapi`
    /// requires hardware decode, and `software` skips hardware decode.
    #[serde(default = "default_video_hwaccel")]
    pub video_hwaccel: HwAccel,
    /// Pause decoding while the compositor reports the wallpaper as hidden.
    /// The last frame stays on screen and the timer retries slowly.
    #[serde(default = "default_pause_on_occlusion")]
    pub pause_on_occlusion: bool,
    /// How long to wait before retrying a hidden output, in milliseconds.
    #[serde(default = "default_occlusion_retry_ms")]
    pub occlusion_retry_ms: u64,
    /// VAAPI surface pool size for the zero-copy helper. Zero keeps the
    /// decoder default. A small pool saves GPU memory at the cost of decode
    /// stalls if it is smaller than the frames in flight.
    #[serde(default = "default_video_pool_size")]
    pub video_pool_size: u32,
    /// Reuse imported dmabuf textures when the helper recycles a VAAPI
    /// surface. This avoids a Vulkan import and a texture allocation for
    /// every frame.
    #[serde(default = "default_video_texture_cache")]
    pub video_texture_cache: bool,
    /// How many imported VAAPI surfaces to keep when the cache is enabled.
    /// Each entry costs one luma and one chroma texture.
    #[serde(default = "default_video_texture_cache_size")]
    pub video_texture_cache_size: usize,
}

fn default_fit() -> Fit {
    Fit::Cover
}

fn default_transition() -> Transition {
    Transition::Fade
}

impl Default for DaemonSettings {
    fn default() -> Self {
        Self {
            fade_ms: default_fade_ms(),
            default_fps: default_fps(),
            default_fit: default_fit(),
            default_transition: default_transition(),
            video_max_width: default_video_max_width(),
            video_max_height: default_video_max_height(),
            video_threads: default_video_threads(),
            video_hwaccel: default_video_hwaccel(),
            pause_on_occlusion: default_pause_on_occlusion(),
            occlusion_retry_ms: default_occlusion_retry_ms(),
            video_pool_size: default_video_pool_size(),
            video_texture_cache: default_video_texture_cache(),
            video_texture_cache_size: default_video_texture_cache_size(),
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Rule {
    pub source: PathBuf,
    /// Exact output name, e.g. `DP-1`. Missing means every output.
    #[serde(default)]
    pub output: Option<String>,
    #[serde(default)]
    pub fit: Option<Fit>,
    #[serde(default)]
    pub fps: Option<u32>,
    #[serde(default)]
    pub once: bool,
    #[serde(default)]
    pub transition: Option<Transition>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct PlaylistConfig {
    pub items: Vec<PathBuf>,
    /// Rotation interval, e.g. `30s`, `10m`, `1h`. Missing disables rotation.
    #[serde(default)]
    pub interval: Option<String>,
    #[serde(default)]
    pub fit: Option<Fit>,
    #[serde(default)]
    pub fps: Option<u32>,
    #[serde(default)]
    pub shuffle: bool,
}

impl PlaylistConfig {
    pub fn interval(&self) -> Option<Duration> {
        self.interval.as_deref().and_then(parse_duration)
    }
}

impl Config {
    pub fn path() -> PathBuf {
        Self::path_from(std::env::var_os("LWP_CONFIG").map(PathBuf::from))
    }

    fn path_from(override_path: Option<PathBuf>) -> PathBuf {
        override_path.unwrap_or_else(|| paths::config_dir().join("config.toml"))
    }

    /// A cheap hash of the configuration file.
    ///
    /// The store remembers the last applied wallpaper, but only while the
    /// configuration has not changed. A changed configuration wins, so a
    /// declarative setup, such as a NixOS module, takes effect on the next
    /// start instead of being hidden by an old assignment.
    pub fn generation(path: &Path) -> u64 {
        let Ok(text) = std::fs::read(path) else {
            return 0;
        };
        // FNV-1a, only used to notice that the file changed.
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        for byte in text {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        hash
    }

    pub fn load(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("cannot read config {}", path.display()))?;
        if text.trim().is_empty() {
            return Ok(Self::default());
        }
        toml::from_str(&text).with_context(|| format!("cannot parse config {}", path.display()))
    }

    pub fn matching_rule(&self, output: &str) -> Option<&Rule> {
        self.rules
            .iter()
            .find(|rule| rule.output.as_deref().is_none_or(|name| name == output))
    }
}

fn parse_duration(text: &str) -> Option<Duration> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }

    let (number, unit) = match text.char_indices().last() {
        Some((index, 's')) => (&text[..index], 1),
        Some((index, 'm')) => (&text[..index], 60),
        Some((index, 'h')) => (&text[..index], 3600),
        _ => (text, 1),
    };

    let value: u64 = number.trim().parse().ok()?;
    Some(Duration::from_secs(value.saturating_mul(unit)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_intervals() {
        assert_eq!(parse_duration("30s"), Some(Duration::from_secs(30)));
        assert_eq!(parse_duration("10m"), Some(Duration::from_secs(600)));
        assert_eq!(parse_duration("1h"), Some(Duration::from_secs(3600)));
        assert_eq!(parse_duration("45"), Some(Duration::from_secs(45)));
        assert_eq!(parse_duration("nope"), None);
    }

    #[test]
    fn the_config_path_can_be_overridden() {
        assert_eq!(
            Config::path_from(Some(PathBuf::from("/etc/lwp/config.toml"))),
            PathBuf::from("/etc/lwp/config.toml")
        );
        assert_eq!(
            Config::path_from(None),
            paths::config_dir().join("config.toml")
        );
    }

    #[test]
    fn parses_a_minimal_config() {
        let config: Config = toml::from_str(
            r#"
            [[rule]]
            source = "/tmp/a.png"
            output = "DP-1"
            fit = "contain"

            [playlist.default]
            items = ["/tmp/a.png", "/tmp/b.png"]
            interval = "5m"
            "#,
        )
        .unwrap();

        assert_eq!(config.rules.len(), 1);
        assert_eq!(config.rules[0].fit, Some(Fit::Contain));
        assert_eq!(
            config.playlists["default"].interval(),
            Some(Duration::from_secs(300))
        );
    }

    #[test]
    fn video_defaults_are_conservative() {
        let settings = DaemonSettings::default();
        assert_eq!(settings.video_max_width, 1920);
        assert_eq!(settings.video_max_height, 1080);
        assert_eq!(settings.video_threads, 2);
        assert_eq!(settings.video_hwaccel, HwAccel::Auto);
        assert!(settings.pause_on_occlusion);
        assert_eq!(settings.occlusion_retry_ms, 1000);
        assert_eq!(settings.video_pool_size, 0);
        assert!(!settings.video_texture_cache);
        assert_eq!(settings.video_texture_cache_size, 6);
    }

    #[test]
    fn parses_the_resource_settings() {
        let config: Config = toml::from_str(
            r#"
            [daemon]
            pause_on_occlusion = false
            occlusion_retry_ms = 250
            video_pool_size = 0
            video_texture_cache = false
            video_texture_cache_size = 3
            "#,
        )
        .unwrap();

        assert!(!config.daemon.pause_on_occlusion);
        assert_eq!(config.daemon.occlusion_retry_ms, 250);
        assert_eq!(config.daemon.video_pool_size, 0);
        assert!(!config.daemon.video_texture_cache);
        assert_eq!(config.daemon.video_texture_cache_size, 3);
    }

    #[test]
    fn unnamed_rules_match_every_output() {
        let config: Config = toml::from_str(
            r#"
            [[rule]]
            source = "/tmp/a.png"
            "#,
        )
        .unwrap();
        assert!(config.matching_rule("DP-1").is_some());
        assert!(config.matching_rule("HDMI-A-1").is_some());
    }
}
