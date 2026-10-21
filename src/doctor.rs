//! `lwp doctor`: prove the runtime can actually work before writing pixels.
//!
//! Checks are intentionally independent: a broken GPU must not hide a missing
//! protocol, and vice versa. Exit codes follow the CLI contract in `PLAN.md`.

use std::panic::AssertUnwindSafe;
use std::process::ExitCode;

use serde::Serialize;

use crate::util::{exit, paths};
use crate::wayland::globals::{self, GlobalInfo};

/// Protocols without which M1 cannot work on wlroots-family compositors.
const REQUIRED: &[&str] = &["wl_compositor", "wl_output", "zwlr_layer_shell_v1"];

/// Nice to have; missing ones degrade quality or features, not correctness.
const OPTIONAL: &[&str] = &[
    "wp_viewporter",
    "wp_fractional_scale_v1",
    "zxdg_output_manager_v1",
    "wp_presentation",
    "zwp_linux_dmabuf_v1",
];

#[derive(Debug, Serialize)]
struct Report {
    ok: bool,
    problems: Vec<String>,
    session: Session,
    wayland: WaylandSection,
    checks: Vec<Check>,
    gpu: GpuSection,
    video: VideoSection,
    daemon: DaemonSection,
}

#[derive(Debug, Serialize)]
struct Session {
    session_type: Option<String>,
    desktop: Option<String>,
    wayland_display: Option<String>,
    xdg_runtime_dir: Option<String>,
}

#[derive(Debug, Serialize)]
struct WaylandSection {
    connected: bool,
    error: Option<String>,
    globals: Vec<GlobalInfo>,
}

#[derive(Debug, Serialize)]
struct Check {
    interface: String,
    required: bool,
    present: bool,
    version: Option<u32>,
}

#[derive(Debug, Serialize)]
struct GpuSection {
    adapters: Vec<AdapterRow>,
    hardware: bool,
    error: Option<String>,
}

#[derive(Debug, Serialize)]
struct AdapterRow {
    name: String,
    backend: String,
    device_type: String,
    driver: String,
    software: bool,
}

#[derive(Debug, Serialize)]
struct VideoSection {
    ffmpeg: Option<String>,
    ffprobe: Option<String>,
    available: bool,
    vaapi: bool,
    render_node: bool,
    /// Path of the zero-copy helper, when the build has it and it was found.
    dmabuf_helper: Option<String>,
}

#[derive(Debug, Serialize)]
struct DaemonSection {
    socket: String,
    running: bool,
}

pub fn run(json: bool) -> ExitCode {
    let report = collect();

    if json {
        match serde_json::to_string_pretty(&report) {
            Ok(payload) => println!("{payload}"),
            Err(err) => {
                eprintln!("lwp: cannot serialise report: {err}");
                return ExitCode::from(exit::GENERAL);
            }
        }
    } else {
        print_human(&report);
    }

    if report.ok {
        return ExitCode::from(exit::OK);
    }

    if !report.wayland.connected || report.checks.iter().any(|c| c.required && !c.present) {
        return ExitCode::from(exit::UNSUPPORTED);
    }

    ExitCode::from(exit::GPU)
}

fn collect() -> Report {
    let session = Session {
        session_type: env("XDG_SESSION_TYPE"),
        desktop: env("XDG_CURRENT_DESKTOP"),
        wayland_display: env("WAYLAND_DISPLAY"),
        xdg_runtime_dir: env("XDG_RUNTIME_DIR"),
    };

    let probe = globals::probe();
    let checks = REQUIRED
        .iter()
        .map(|iface| make_check(&probe.globals, iface, true))
        .chain(
            OPTIONAL
                .iter()
                .map(|iface| make_check(&probe.globals, iface, false)),
        )
        .collect::<Vec<_>>();

    let gpu = probe_gpu();
    let video = probe_video();
    let socket = paths::socket_path();

    let mut problems = Vec::new();
    if !probe.connected {
        problems.push(format!(
            "Wayland unavailable: {}",
            probe.error.as_deref().unwrap_or("unknown error")
        ));
    }
    for check in checks.iter().filter(|c| c.required && !c.present) {
        problems.push(format!("missing required protocol: {}", check.interface));
    }
    if gpu.adapters.is_empty() {
        problems.push(format!(
            "no GPU adapter found: {}",
            gpu.error
                .as_deref()
                .unwrap_or("Vulkan and GLES both returned nothing")
        ));
    } else if !gpu.hardware {
        problems
            .push("only software rasterizers found (llvmpipe/lavapipe); refusing to run".into());
    }

    Report {
        ok: problems.is_empty(),
        problems,
        session,
        wayland: WaylandSection {
            connected: probe.connected,
            error: probe.error,
            globals: probe.globals,
        },
        checks,
        gpu,
        video,
        daemon: DaemonSection {
            running: socket.exists(),
            socket: socket.display().to_string(),
        },
    }
}

fn make_check(globals: &[GlobalInfo], interface: &str, required: bool) -> Check {
    Check {
        interface: interface.to_string(),
        required,
        present: globals::version_of(globals, interface).is_some(),
        version: globals::version_of(globals, interface),
    }
}

fn probe_gpu() -> GpuSection {
    let result = std::panic::catch_unwind(AssertUnwindSafe(|| {
        let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
        descriptor.backends = wgpu::Backends::VULKAN | wgpu::Backends::GL;
        let backends = descriptor.backends;

        let instance = wgpu::Instance::new(descriptor);
        pollster::block_on(instance.enumerate_adapters(backends))
    }));

    match result {
        Ok(adapters) => {
            let rows: Vec<AdapterRow> = adapters
                .iter()
                .map(|adapter| {
                    let info = adapter.get_info();
                    AdapterRow {
                        software: is_software(&info),
                        name: info.name,
                        backend: format!("{:?}", info.backend),
                        device_type: format!("{:?}", info.device_type),
                        driver: info.driver,
                    }
                })
                .collect();

            let hardware = rows.iter().any(|row| !row.software);
            GpuSection {
                adapters: rows,
                hardware,
                error: None,
            }
        }
        Err(panic) => GpuSection {
            adapters: Vec::new(),
            hardware: false,
            error: Some(format!("GPU probe panicked: {}", panic_message(&panic))),
        },
    }
}

fn probe_video() -> VideoSection {
    let ffmpeg = command_version("ffmpeg");
    let ffprobe = command_version("ffprobe");
    VideoSection {
        available: ffmpeg.is_some() && ffprobe.is_some(),
        vaapi: ffmpeg_advertises_vaapi(),
        render_node: has_render_node(),
        ffmpeg,
        ffprobe,
        dmabuf_helper: dmabuf_helper(),
    }
}

/// The zero-copy helper, when this build has the feature and the binary was
/// found. Its absence only means the `ffmpeg` command line is used.
fn dmabuf_helper() -> Option<String> {
    #[cfg(feature = "video-dmabuf")]
    {
        crate::source::video_dmabuf::find_helper()
            .ok()
            .map(|path| path.display().to_string())
    }
    #[cfg(not(feature = "video-dmabuf"))]
    {
        None
    }
}

/// True when the ffmpeg build has the VA-API hwaccel compiled in. This does
/// not prove a device works; the daemon still probes by decoding one frame.
fn ffmpeg_advertises_vaapi() -> bool {
    let output = std::process::Command::new("ffmpeg")
        .args(["-hide_banner", "-hwaccels"])
        .output();
    let Ok(output) = output else {
        return false;
    };
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .any(|line| line.trim() == "vaapi")
}

fn has_render_node() -> bool {
    let Ok(entries) = std::fs::read_dir("/dev/dri") else {
        return false;
    };
    entries
        .flatten()
        .any(|entry| entry.file_name().to_string_lossy().starts_with("renderD"))
}

fn command_version(command: &str) -> Option<String> {
    let output = std::process::Command::new(command)
        .arg("-version")
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    text.lines().next().map(|line| line.trim().to_string())
}

fn is_software(info: &wgpu::AdapterInfo) -> bool {
    if matches!(info.device_type, wgpu::DeviceType::Cpu) {
        return true;
    }

    let name = info.name.to_ascii_lowercase();
    [
        "llvmpipe",
        "lavapipe",
        "swiftshader",
        "softpipe",
        "software",
    ]
    .iter()
    .any(|needle| name.contains(needle))
}

fn panic_message(panic: &Box<dyn std::any::Any + Send>) -> String {
    if let Some(message) = panic.downcast_ref::<&str>() {
        (*message).to_string()
    } else if let Some(message) = panic.downcast_ref::<String>() {
        message.clone()
    } else {
        "unknown panic".to_string()
    }
}

fn print_human(report: &Report) {
    println!("lwp doctor");
    println!();

    println!("session");
    field("session", report.session.session_type.as_deref());
    field("desktop", report.session.desktop.as_deref());
    field("display", report.session.wayland_display.as_deref());
    field("runtime", report.session.xdg_runtime_dir.as_deref());
    println!();

    println!("wayland");
    println!(
        "  {:<12}{}",
        "connected",
        if report.wayland.connected {
            "yes"
        } else {
            "no"
        }
    );
    if let Some(err) = &report.wayland.error {
        println!("  {:<12}{}", "error", err);
    }
    println!();

    println!("protocols");
    for check in &report.checks {
        let status = match (check.present, check.required) {
            (true, _) => "ok",
            (false, true) => "MISSING",
            (false, false) => "note",
        };
        let version = check
            .version
            .map(|v| format!("v{v}"))
            .unwrap_or_else(|| "-".to_string());
        let suffix = if check.required { "" } else { " (optional)" };
        println!(
            "  {:<9}{:<32}{}{}",
            status, check.interface, version, suffix
        );
    }
    println!();

    println!("gpu");
    if report.gpu.adapters.is_empty() {
        println!(
            "  {:<9}{}",
            "FAIL",
            report.gpu.error.as_deref().unwrap_or("no adapter")
        );
    } else {
        for adapter in &report.gpu.adapters {
            let status = if adapter.software { "warn" } else { "ok" };
            println!("  {:<9}{:<8}{}", status, adapter.backend, adapter.name);

            let software = if adapter.software { ", software" } else { "" };
            let driver = if adapter.driver.is_empty() {
                String::new()
            } else {
                format!(", driver {}", adapter.driver)
            };
            println!("  {:<9}{}{}{}", "", adapter.device_type, software, driver);
        }
    }
    println!();

    println!("video");
    if report.video.available {
        println!(
            "  {:<9}{}",
            "ok",
            report.video.ffmpeg.as_deref().unwrap_or("ffmpeg")
        );
        println!(
            "  {:<9}{}",
            "ok",
            report.video.ffprobe.as_deref().unwrap_or("ffprobe")
        );
        if report.video.vaapi {
            let suffix = if report.video.render_node {
                ""
            } else {
                " (no /dev/dri render node found)"
            };
            println!(
                "  {:<9}vaapi advertised, hardware decode is tried first{}",
                "ok", suffix
            );
        } else {
            println!(
                "  {:<9}vaapi not advertised, video decodes on the CPU",
                "note"
            );
        }
    } else {
        println!(
            "  {:<9}ffmpeg and ffprobe are required for video wallpapers",
            "note"
        );
    }
    match &report.video.dmabuf_helper {
        Some(path) => println!("  {:<9}zero-copy helper: {path}", "ok"),
        None if crate::daemon::HAS_ZERO_COPY => println!(
            "  {:<9}zero-copy helper not found, video uses the ffmpeg command line",
            "note"
        ),
        None => println!(
            "  {:<9}this build has no zero-copy support, video uses the ffmpeg command line",
            "note"
        ),
    }
    println!();

    println!("daemon");
    println!("  {:<12}{}", "socket", report.daemon.socket);
    println!(
        "  {:<12}{}",
        "running",
        if report.daemon.running { "yes" } else { "no" }
    );
    println!();

    if report.problems.is_empty() {
        println!("verdict: OK");
    } else {
        println!("verdict: FAIL");
        for problem in &report.problems {
            println!("  - {problem}");
        }
    }
}

fn field(label: &str, value: Option<&str>) {
    println!("  {:<12}{}", label, value.unwrap_or("-"));
}

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|value| !value.is_empty())
}
