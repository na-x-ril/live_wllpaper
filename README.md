# lwp

GPU-accelerated static and live wallpapers for Wayland, controlled from the CLI.

> Status: M0 scaffold. `lwp doctor` works; wallpaper rendering lands in M1.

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

## Usage

```bash
lwp doctor            # session, protocols, GPU, daemon socket
lwp doctor --json
```

Planned:

```bash
lwp set ~/Pictures/forest.jpg --fit cover
lwp set ~/Videos/loop.webm --output DP-1 --fps 30
lwp outputs --json
```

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
  util/              paths, logging, exit codes
  wayland/           registry/global probing
flake.nix            dev shell + package
```

## License

MIT OR Apache-2.0
