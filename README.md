# lwp

GPU-accelerated static and live wallpapers for Wayland, controlled from the CLI.

> Status: M3 in progress. Static images, animated images, and video wallpapers
> render on layer-shell compositors. Video decode uses VA-API when the driver
> provides it and falls back to software automatically; NV12 frames are
> converted to RGB on the GPU. Variable frame rate sources are resampled to a
> constant rate from their timestamps, so playback duration stays correct.
> Video requires `ffmpeg` and `ffprobe` in `PATH`; images do not.

## Why

- **Light by construction**: event-driven, zero wakeups while a static wallpaper
  is idle, no per-frame allocations, one surface per output.
- **GPU-first**: Vulkan via `wgpu` (GLES fallback), WGSL shaders for scaling,
  transitions, and YUV conversion.
- **Compositor-native**: `zwlr_layer_shell_v1` background layer, the same
  mechanism used by `swaybg` and `hyprpaper`.
- **Scriptable**: every command has a stable `--json` envelope.

Targets: wlroots-based compositors (mango, sway, labwc, river, Wayfire),
Hyprland, and niri. GNOME/Mutter has no layer-shell and is out of scope.

## Build

```bash
nix develop
cargo build --release
```

or with a system toolchain:

```bash
cargo build --release
```

Runtime needs a Vulkan (or GLES) driver and `libwayland-client`. The build does
not need development headers: `wayland-client` is linked dynamically at runtime.
Video wallpapers also need `ffmpeg` and `ffprobe` at runtime; the daemon decodes
them out of process and never opens an audio device. Hardware decode uses
VA-API when the ffmpeg build and the GPU driver support it (AMD and Intel on
Mesa), and falls back to software otherwise.

## Usage

```bash
lwp doctor            # session, protocols, GPU, video tools, daemon socket
lwp doctor --json

lwp set ~/Pictures/forest.jpg --fit cover
lwp set ~/Videos/loop.webm --output DP-1 --fps 30
lwp set ~/Videos/Wallpapers/makima.3840x2160.mp4
lwp list
lwp pause
lwp resume
lwp outputs --json
```

Video is decoded at up to 1920x1080 by default and scaled on the GPU. Both
backends send NV12 frames over the pipe, so the daemon uploads 1.5 bytes per
pixel and the shader does the YUV to RGB conversion. Raise the decode budget in
the config when the output is 4K and the CPU or GPU can afford it:

```toml
[daemon]
video_max_width = 1920
video_max_height = 1080
video_threads = 2
# auto: try VA-API, fall back to software (default)
# vaapi: require hardware decode
# software: decode on the CPU (aliases: off, none)
video_hwaccel = "auto"
```

`lwp doctor` reports whether the installed ffmpeg advertises VA-API and whether
a `/dev/dri/renderD*` node exists. Hardware decode still depends on the codec
and driver: an unsupported profile falls back to software in `auto` mode.

## Repository rules

- English only.
- No em-dash (U+2014) in paths, content, or commit messages.
- No `Co-authored-by` trailers.
- Scratch files go in `.void/`, which is git-ignored.

Enable the tracked hooks after cloning:

```bash
git config core.hooksPath .githooks
```

See [CONTRIBUTING.md](./CONTRIBUTING.md).

## Layout

```text
src/
  main.rs            CLI dispatch
  cli.rs             clap surface
  doctor.rs          runtime diagnostics
  daemon/            event loop, outputs, config, persisted state
  ipc/               newline-delimited JSON protocol
  render/            wgpu device, surface, fit and fade shader
  source/            still, animated, video, fit math
  util/              paths, logging, exit codes
  wayland/           registry/global probing
flake.nix            dev shell + package
docs/benchmarks.md   measured CPU, RSS, and idle cost
```

## License

MIT OR Apache-2.0
