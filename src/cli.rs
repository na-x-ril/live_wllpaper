//! Command-line surface. Intentionally thin: the CLI is only an IPC client.
//! The daemon owns all state; every command maps to one request.

use std::path::PathBuf;

use clap::{Args, Parser, Subcommand, ValueEnum};

#[derive(Debug, Parser)]
#[command(
    name = "lwp",
    version,
    about = "GPU-accelerated static and live wallpapers for Wayland",
    long_about = None
)]
pub struct Cli {
    /// Machine-readable JSON output (stable envelope for scripting)
    #[arg(long, global = true)]
    pub json: bool,

    /// Log filter, e.g. "warn", "lwp=debug", "trace"
    #[arg(long, global = true, env = "LWP_LOG", value_name = "FILTER")]
    pub log: Option<String>,

    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Diagnose session, Wayland protocols, GPU, and daemon state
    Doctor,

    /// Run the wallpaper daemon
    Daemon(DaemonArgs),

    /// Set the wallpaper for one or all outputs
    Set(SetArgs),

    /// Remove the wallpaper from one or all outputs
    Unset(OutputArgs),

    /// List the active wallpaper per output
    List,

    /// List outputs with mode, scale, and layout position
    Outputs,

    /// Show daemon status
    Status,

    /// Pause playback (video/animation) for one or all outputs
    Pause(OutputArgs),

    /// Resume playback for one or all outputs
    Resume(OutputArgs),

    /// Advance to the next playlist item
    Next(PlaylistArgs),

    /// Go back to the previous playlist item
    Prev(PlaylistArgs),

    /// Reload configuration without restarting
    Reload,
}

#[derive(Debug, Args)]
pub struct DaemonArgs {
    /// Stay in the foreground instead of expecting systemd supervision
    #[arg(long)]
    pub foreground: bool,
}

#[derive(Debug, Args)]
pub struct SetArgs {
    /// Image, animation, or video path
    pub source: PathBuf,

    /// Output name, e.g. DP-1 (repeatable; default: all outputs)
    #[arg(long, short = 'o', value_name = "NAME")]
    pub output: Vec<String>,

    /// How the source is fitted to the output
    #[arg(long, value_enum, default_value_t = Fit::Cover)]
    pub fit: Fit,

    /// Frame rate cap for animations and video
    #[arg(long, value_name = "N")]
    pub fps: Option<u32>,

    /// Play once instead of looping
    #[arg(long)]
    pub once: bool,

    /// Transition when replacing the current wallpaper
    #[arg(long, value_enum, default_value_t = Transition::Fade)]
    pub transition: Transition,
}

#[derive(Debug, Args)]
pub struct OutputArgs {
    /// Output name (repeatable; default: all outputs)
    #[arg(long, short = 'o', value_name = "NAME")]
    pub output: Vec<String>,
}

#[derive(Debug, Args)]
pub struct PlaylistArgs {
    /// Playlist name
    #[arg(long, default_value = "default")]
    pub playlist: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Fit {
    Cover,
    Contain,
    Fill,
    Center,
    Tile,
    Span,
}

#[allow(dead_code)] // used by the daemon from M1 onward
impl Fit {
    pub fn as_str(self) -> &'static str {
        match self {
            Fit::Cover => "cover",
            Fit::Contain => "contain",
            Fit::Fill => "fill",
            Fit::Center => "center",
            Fit::Tile => "tile",
            Fit::Span => "span",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Transition {
    Fade,
    None,
}

#[allow(dead_code)] // used by the daemon from M1 onward
impl Transition {
    pub fn as_str(self) -> &'static str {
        match self {
            Transition::Fade => "fade",
            Transition::None => "none",
        }
    }
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory;

    use super::*;

    #[test]
    fn cli_is_well_formed() {
        Cli::command().debug_assert();
    }

    #[test]
    fn fit_names_are_stable() {
        assert_eq!(Fit::Cover.as_str(), "cover");
        assert_eq!(Fit::Span.as_str(), "span");
    }
}
