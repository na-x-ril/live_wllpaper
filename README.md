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

The release profile links without LTO, because the fat link of the wgpu
dependency tree takes minutes and buys no measurable runtime. A link takes
about half a minute. `cargo build --profile releasefat` produces the smallest
binary, about 1.2 MB less, at the cost of three minutes.

### Zero-copy video (optional)

The `video-dmabuf` feature adds a zero-copy path. A separate helper process
decodes through VA-API, exports each surface as a DRM PRIME dmabuf, and sends it
over a Unix socket. The daemon imports the surface into a Vulkan texture, so
the pixels never reach the CPU. It cuts the CPU cost of a 4K video from about
44% of one core to about 7%.

```bash
cargo build --release --features video-dmabuf
```

The feature needs FFmpeg and libva development files at build time, so the
default build stays free of both. The daemon looks for the helper next to its
own executable, on `PATH`, or at `LWP_VIDEO_HELPER`. If the helper is missing
or fails, the daemon logs the reason and falls back to the `ffmpeg` command
line, so video keeps working either way. `lwp doctor` reports which path the
build can use, and the daemon logs it at startup. The zero-copy path handles
constant rate, unrotated sources; everything else uses the `ffmpeg` path,
which can resample and rotate.

### Nix packages

The flake ships two packages:

| Package | Video path | Dependencies |
|---|---|---|
| `nix build .#default` | `ffmpeg` command line | no FFmpeg or libva |
| `nix build .#lwp-dmabuf` | zero-copy dmabuf | FFmpeg and libva |

Both install `lwp` into `bin`. The zero-copy package also installs
`lwp-video-helper` next to it, which is where the daemon looks first.

```bash
nix build .#lwp-dmabuf
./result/bin/lwp doctor
```

The zero-copy path needs a VA-API driver at runtime. On Mesa that is the
`radeonsi`, `i965` or `iris` driver, and the `LIBVA_DRIVER_NAME` environment
variable can select it.

### NixOS and Home Manager modules

The flake ships modules for both. They set up the systemd user service and
generate the configuration file.

```nix
{
  inputs.lwp.url = "github:you/lwp";

  # NixOS
  imports = [ inputs.lwp.nixosModules.default ];
  programs.lwp = {
    enable = true;
    config = {
      daemon.default_fps = 30;
      rule = [ { source = "/home/user/pictures/forest.png"; fit = "cover"; } ];
    };
  };
}
```

```nix
# Home Manager
imports = [ inputs.lwp.homeManagerModules.default ];
programs.lwp = {
  enable = true;
  config.daemon.default_fps = 30;
};
```

Use `nixosModules.lwp-dmabuf` or `homeManagerModules.lwp-dmabuf` for the
zero-copy package. The module writes the configuration to
`~/.config/lwp/config.toml` under Home Manager, and to
`/etc/lwp/config.toml` under NixOS. The daemon reads the second one through
the `LWP_CONFIG` environment variable, which the module sets.

The `waylandDisplay` option names the Wayland display when the session
environment does not carry it.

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

Video is decoded at up to 1920x1080 by default on the `ffmpeg` backend and
scaled on the GPU. That budget does not apply to the zero-copy dmabuf helper,
which always decodes at the source resolution. The `ffmpeg` backend sends NV12
frames over a pipe, so the daemon uploads 1.5 bytes per pixel and the shader
does the YUV to RGB conversion. Raise the decode budget in the config when the
output is 4K and the CPU or GPU can afford it:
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

The zero-copy path has its own resource controls:
```toml
[daemon]
# Stop decoding while the compositor reports the layer as hidden. The last
# frame stays on screen and the timer retries once per second.
pause_on_occlusion = true
occlusion_retry_ms = 1000

# Reuse the Vulkan texture for a VAAPI surface that the decoder recycles.
# Saves a little CPU per frame and costs one texture per cached surface,
# about 3 MiB per entry at 1080p and 12 MiB at 4K. Default is off.
video_texture_cache = false
video_texture_cache_size = 6

# Attempt to cap the VAAPI surface pool. Zero keeps the decoder default.
# A codec needs its reference frames, so a value below the decoded picture
# buffer does not reduce total GPU memory; it can move allocations between
# VRAM and GTT instead. Leave this at zero unless you are measuring.
video_pool_size = 0
```

The daemon uses `wgpu::MemoryHints::MemoryUsage`, which keeps the Vulkan
allocator footprint small. On the reference laptop this cut the daemon's VRAM
from 234 MiB to 54 MiB for a 1080p source.

Two larger changes were considered and are not implemented:

- **Decoder in process.** It would remove the helper, the socket, and the
  descriptor passing, but the helper only costs about 2.3% of a core and links
  FFmpeg and libva into a separate process that can crash without taking the
  daemon down. The default package also stays free of those libraries. The
  saving does not justify the coupling and the larger failure surface.
- **Direct scanout.** Attaching the decoded NV12 dmabuf to the layer surface
  through `zwp_linux_dmabuf_v1` could let the compositor scan it out without
  the Vulkan pass. It only works when the compositor supports the format and
  modifier on a plane, and it needs a fallback for fit, scale, and fade. The
  measured graphics cost is only 3.7% of the engine, so the feature is a larger
  risk than the saving it targets.


`lwp doctor` reports whether the installed ffmpeg advertises VA-API and whether
a `/dev/dri/renderD*` node exists. Hardware decode still depends on the codec
and driver: an unsupported profile falls back to software in `auto` mode.

The daemon watches the session lock through logind. A locked session stops the
decoding, drops the timer, and leaves the last frame on screen, so a locked
laptop burns no CPU. Unlocking resumes the playback where it stopped. The
machine going to sleep does the same. A hidden layer, for example under a
fullscreen game, is handled the same way when `pause_on_occlusion` is enabled:
the timer retries once per second instead of decoding every frame.

If the GPU device is lost, the daemon rebuilds it, the surfaces, and the
wallpaper, and the playback continues.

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
  util/              dimension rules, paths, logging, exit codes
  wayland/           registry/global probing
  video_helper.rs    VA-API helper, only with the video-dmabuf feature
  video_protocol.rs  wire format shared with the helper
flake.nix            dev shell + packages
docs/benchmarks.md   measured CPU, RSS, and idle cost
```

## License

MIT OR Apache-2.0
