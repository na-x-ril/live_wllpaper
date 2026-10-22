# Benchmarks

Measured values only. Re-run the scripts before quoting a number; do not carry
numbers forward from another machine.

## Environment

| Item | Value |
|---|---|
| Date | 2026-10-21 |
| CPU | AMD Ryzen 5 7520U (4 cores, 8 threads) |
| GPU | AMD Radeon 610M (RADV RAPHAEL_MENDOCINO, Mesa 26.2.5) |
| Output | eDP-1, 3840x2160, scale 1 |
| Compositor | mango 0.18 on wlroots 0.20 (NixOS, kernel 7.2.10) |
| Renderer | Vulkan via `wgpu`, `PresentMode::Fifo` |
| Build | `cargo build --release` (LTO, stripped) |
| ffmpeg | 9.0.2 |
| Decoder settings | 1920x1080 budget, 2 threads, 30 fps cap, `video_hwaccel = auto` |

The zero-copy rows need `cargo build --release --features video-dmabuf`, which
links FFmpeg and libva into the helper binary only. The default build stays free
of both.

The release profile links without LTO, because the fat link of the wgpu
dependency tree takes three minutes and buys no measurable runtime: the same
1080p playback measured 6.6% combined with fat LTO and 6.4% without it. The
rows below therefore hold for both.

Test sources:

| Name | Details |
|---|---|
| 4K source | H.264, 3840x2160, 30 fps, 12.0 Mbps, 14.2 s, 21 MB |
| 1080p source | H.264, 1920x1080, 30 fps, 1.9 Mbps, 10 s, re-encoded from the 4K source with `libx264 -preset medium -crf 20` |
| Still | PNG, 3840x2160 |

## Method

- CPU: `/proc/<pid>/stat` fields 14 and 15 (utime and stime) sampled before and
  after a 10 s window, divided by `CLK_TCK` and the window length. Values are
  percent of one core, so 200% means two cores.
- Combined CPU: daemon plus its `ffmpeg` child over the same window, or the
  daemon plus its helper process on the dmabuf path.
- RSS: peak `VmRSS` sampled once per second.
- Wakeups: `voluntary_ctxt_switches` from `/proc/<pid>/status` over the window,
  reported per second. This counter covers all blocking syscalls, not only
  timers.
- Idle checks used the same scripts over 5 to 10 s windows.

Scripts live in `.void/` and are not part of the repository build.

## Idle

| State | Daemon CPU | Combined CPU | Daemon RSS | Wakeups |
|---|---|---|---|---|
| Static 4K PNG, 5 s | 0.0% | 0.0% | 138 MB | 0 |
| Video paused, 5 s | 0.0% | 0.0% | 138 MB | 0 |
| Video finished with `--once`, 5 s | 0.0% | 0.0% | 138 MB | 0 |
| Session locked, 10 s | 0.0% | 0.0% | 93 MB | 0 |
| About to suspend, 10 s | 0.0% | 0.0% | 93 MB | 0 |

A static wallpaper leaves no timer registered, so the event loop sleeps until
the next IPC or Wayland event. Paused and finished video behaves the same: the
decoder process stays resident when paused, and is reaped at EOF with `--once`.
A locked session and a machine that is about to suspend stop the decoding the
same way: the timer is dropped, the helper waits for the next command, and the
daemon reports zero wakeups. The 138 MB figure comes from a process that had
displayed a 4K still; a fresh daemon that only plays video reports 84 MB.

## Video playback

### NV12 upload and VA-API (2026-10-21)

All rows are 10 s samples with playback running at 30 fps on an empty tag, so
the wallpaper is fully visible. `video_hwaccel` selected the backend.

| Source | Backend | Daemon CPU | ffmpeg CPU | Combined CPU | Daemon RSS | ffmpeg RSS | Wakeups |
|---|---|---|---|---|---|---|---|
| 4K, decoded to 1080p | VA-API | 13.1% | 29.7% | 42.8% | 84 MB | 211 MB | 758/s |
| 4K, decoded to 1080p | software | 10.7% | 91.8% | 102.5% | 84 MB | 256 MB | 1041/s |

The second sampler (`measure.sh`) reported 38.7% combined for VA-API and 97.6%
for software over the same runs. The split above comes from `cpu.sh`; the
difference is window and startup variance, not a different code path.

### Zero-copy dmabuf import (2026-10-21)

The M4 path decodes through VA-API in a separate helper process, exports each
surface with `vaExportSurfaceHandle`, and imports the object into a Vulkan
texture with `wgpu-hal`. The pixels never reach the CPU. The build needs
`--features video-dmabuf`.

The two rows below are the same binary. The dmabuf rows use the helper; the
`ffmpeg` rows were measured with `LWP_VIDEO_HELPER` pointing at a missing file,
which makes the helper lookup fail and the daemon fall back to the command
line decoder. Samples are 10 to 12 s windows at 30 fps on an empty tag.

| Source | Path | Daemon CPU | Decoder CPU | Combined CPU | Daemon RSS | Decoder RSS | Combined RSS | Wakeups |
|---|---|---|---|---|---|---|---|---|
| 1080p | dmabuf | 4.0-4.9% | 2.1-3.0% | 6.3-7.9% | 90.5 MB | 81.0 MB | 171.7 MB | 91/s |
| 1080p | ffmpeg CLI | 12.1-12.9% | 31.0-31.9% | 43.1-44.8% | 96.4 MB | 171.4 MB | 267.8 MB | 969-1069/s |
| 4K | dmabuf | 4.2-4.5% | 2.3-2.6% | 6.5-7.1% | 90.5 MB | 109.2 MB | 199.7 MB | 120/s |
| 4K, scaled to 1080p | ffmpeg CLI | 14.1-14.2% | 29.7-29.8% | 43.9% | 93.4 MB | 212.3 MB | 305.8 MB | - |

The decoder CPU column is the helper process for the dmabuf rows and the
`ffmpeg` process for the CLI rows. Wakeups are the daemon's
`voluntary_ctxt_switches` per second; the helper adds 60/s.

The 4K dmabuf row decodes at 3840x2160 and lets the GPU scale to the output,
while the CLI row decodes 4K down to the 1920x1080 budget in the filter graph.
The dmabuf path therefore does more decode work and still costs about a sixth
of the CPU.

The daemon's own share drops from 12-14% to 4-5% because the 1.5 bytes per
pixel NV12 upload is gone. The decoder share drops from about 31% to 2-3%
because there is no `hwdownload` to NV12 and no pipe transfer. The remaining
decoder cost is the VA-API decode itself, which matches the helper probe
projection in the next section.

### Frame rate scaling (2026-10-21)

The zero-copy path decodes only the frames it shows. The `ffmpeg` command line
runs its `fps` filter after the decoder, so it decodes every source frame and
drops the extra ones afterwards. The difference grows as the frame rate cap
drops below the source rate.

The 1080p source runs at 30 fps. The 15 fps row uses a re-encode of the same
clip at 15 fps. Samples are 12 s windows of the release build.

| Path | Cap | Daemon CPU | Decoder CPU | Combined CPU | Wakeups |
|---|---|---|---|---|---|
| dmabuf | 15 fps | 2.0% | 1.1% | 3.1% | 60/s |
| dmabuf | 30 fps | 4.2% | 2.5% | 6.7% | 120/s |
| ffmpeg CLI | 5 fps | 2.7% | 17.2% | 19.9% | 157/s |
| ffmpeg CLI | 15 fps | 7.2% | 23.8% | 31.0% | 760/s |
| ffmpeg CLI | 30 fps | 11.4% | 28.0% | 39.4% | 1260/s |

Both paths scale linearly with the frame rate, so the cost per frame can be
read off the slope:

| Path | Per frame | Split |
|---|---|---|
| dmabuf, daemon | 1.47 ms | Vulkan draw, Wayland present, socket round trip |
| dmabuf, helper | 0.90 ms | VA-API decode, surface export, socket send |
| ffmpeg CLI, daemon | 3.48 ms | the same, plus the NV12 upload and the pipe read |
| ffmpeg CLI, ffmpeg | 4.32 ms | decode, `hwdownload`, and the pipe write |

The `ffmpeg` process also carries a fixed cost of about 15% of a core that
does not depend on the output rate, because the decoder still runs at the
source rate. The dmabuf path has no fixed cost: at a 5 fps cap it would decode
five frames per second.

The zero-copy path is 5.9x cheaper at 30 fps and 10x cheaper at 15 fps, and
the gap widens as the cap drops.

### Decoder helper probe, decode and export only (2026-10-21)

`lwp-video-helper` is the feature-gated helper for the M4 zero-copy path. It
decodes through VA-API at source resolution and calls `vaExportSurfaceHandle`.
Without `--socket` it is a probe that prints the exported layout and closes the
descriptors. With `--socket` it serves frames to the daemon. The rows below
used the release build and shell `time` over the whole file, not the 10 s
`/proc` sampler.

| Source | Frames | Wall | Decode rate | User | Sys | CPU (unpaced) | CPU per frame | Projected at 30 fps | Helper RSS |
|---|---|---|---|---|---|---|---|---|---|
| 1080p | 300 | 0.425 s | 766 fps | 0.07 s | 0.10 s | 41% | 0.59 ms | 1.8% | 81 MB |
| 4K | 426 | 1.778 s | 247 fps | 0.21 s | 0.28 s | 28% | 1.15 ms | 3.5% | 109 MB |

The `%CPU` column is unpaced: the helper decodes as fast as the GPU allows, so
it is not playback CPU. The projected column is `CPU per frame * 30` and is not
a measurement. The 4K row decodes at 3840x2160, while the M3 rows decode 4K to a
1080p budget, so the two are not directly comparable. The helper RSS is from
the daemon runs above, where the helper serves a live socket.

Layout checks:

| Source | Surface | Layers | Luma | Chroma | Modifier |
|---|---|---|---|---|---|
| 1080p | 1920x1088 | 2 | R8, offset 0, pitch 2048 | GR88, offset 2621440, pitch 2048 | `0x0200000000201b03` |
| 4K | 3840x2160 | 2 | R8, offset 0, pitch 3840 | GR88, offset 8847360, pitch 4096 | `0x0200000000201b03` |

Both sources exported one dmabuf object with the same AMD tiled modifier and the
same R8 plus GR88 layout the renderer already binds. The helper process RSS is
separate from the daemon and grows with source resolution; the combined memory
of both processes still needs a measurement.

The 1080p surface is 1920x1088 while the decoded frame is 1920x1080. The
metadata must carry the visible frame size, and the daemon must create the luma
and chroma textures at 1920x1080 and 960x540 so the padding rows are not
sampled. The 4K surface is 3840x2160, but its luma object spans 2304 rows at
pitch 3840 and its chroma object starts at offset 8847360 with pitch 4096.

### Baseline, RGBA upload (2026-10-20)

These rows use the previous software decoder that converted to RGBA on the CPU
and uploaded 8.3 MB per 1080p frame.

| Source | Run | Daemon CPU | ffmpeg CPU | Combined CPU | Daemon RSS | ffmpeg RSS | Wakeups |
|---|---|---|---|---|---|---|---|
| 4K, decoded to 1080p | 1 | 20.5% | 112.8% | 133.3% | 152 MB | 368 MB | 2916/s |
| 4K, decoded to 1080p | 2 | 20.2% | 113.3% | 133.5% | 152 MB | 368 MB | 3611/s |
| 4K, decoded to 1080p | 3 | 20.1% | 114.2% | 134.3% | 152 MB | 368 MB | 3737/s |
| 4K, fresh daemon | 4 | 21.7% | 112.8% | 134.5% | 88 MB | 376 MB | 1872/s |
| 1080p, no scaling | 1 | 24.9% | 64.8% | 89.7% | 152 MB | 272 MB | 3122/s |
| 1080p, no scaling | 2 | 24.3% | 64.8% | 89.1% | 152 MB | 272 MB | 3674/s |
| 1080p, no scaling | 3 | 24.7% | 65.3% | 90.0% | 152 MB | 272 MB | 3522/s |

The 152 MB daemon RSS rows in the baseline come from a long-lived process that
had displayed a 4K still earlier. A freshly started daemon playing the same
video reports 88 MB, which is the steady-state video figure. The NV12 build
reports 84 MB in both backend rows.

In the baseline, the 1080p source spends less time in decode but the same
amount in the daemon, because both cases upload 1920x1080 RGBA at 30 fps. That
made upload cost the daemon's main CPU component. With NV12 the upload is 1.5
bytes per pixel instead of 4, and the daemon's share drops from about 20% to
11-13% on the same source.

## Functional checks

| Check | Result |
|---|---|
| Present rate | 150 presents in 5 s (30/s), measured with a trace build |
| Pause | two screenshots 2 s apart are identical, 0 wakeups |
| Resume | screenshots taken 1 s apart differ, present rate returns to 30/s |
| Loop seam | one `ffmpeg` process stayed alive for 5 min 50 s across many 14.2 s loops |
| `--once` | stops at EOF, 0 wakeups, `ffmpeg` reaped (no zombie) |
| Restore | a restarted daemon restores the saved video assignment |
| Static idle | 0 voluntary context switches over 10 s |
| NV12 colors | screenshot matches the source frame: red hair, orange eyes, dark red background |
| VFR pacing | a 2.98 s sample with 60 fps slots and 40.2 fps average decodes to 90 frames at the 30 fps cap, within one frame of its source duration |
| VA-API fallback | with `LIBVA_DRIVER_NAME=bogus`, `auto` logs the failed attempt and starts the software decoder |
| Backend policy | `software` omits `-hwaccel`; `vaapi` fails closed when the driver is unusable |
| dmabuf import | the 1080p and 4K clips animate on screen through the helper, and the visible frame size stays 1920x1080 while the surface is 1920x1088 |
| dmabuf loop | one helper process served 300 frames, seeked back to the start, and kept serving |
| dmabuf release | no "too many unreleased frames" error over minutes of playback, so the surface release path works |
| dmabuf fallback | with a missing `LWP_VIDEO_HELPER` the daemon logs the reason and starts the `ffmpeg` decoder |
| dmabuf runtime fallback | killing the helper mid-playback logs the broken pipe and restarts the wallpaper on the `ffmpeg` path |
| dmabuf texture reuse | the same fallback at the same 1920x1080 size replaces the imported texture instead of writing into it, so the daemon survives |
| session lock | setting the logind lock hint pauses the decode: the daemon and the helper drop to 0.0% CPU and 0 wakeups per second, and the timer is removed |
| session unlock | clearing the hint resumes the playback at the same rate as before |
| suspend | the logind prepare-for-sleep signal pauses the decode the same way, and waking up resumes it |
| device loss | destroying the GPU device on purpose rebuilds the device, the surfaces, and the wallpaper in about 450 ms, and the video animates again |
| clean shutdown | SIGTERM ends the daemon and its decoder child, so no decoder is left running |
| dmabuf `--once` | playback stops at EOF, the last frame stays on screen, and the helper is reaped with the source |
| VFR guard | a 40.2 fps average with a 60 fps real rate is refused by the helper path and stays on `ffmpeg` |

## Resource controls (2026-10-22)

The zero-copy path gained four controls: an occluded-output pause, a Vulkan
allocator hint, an optional imported-texture cache, and an optional VAAPI pool
cap. The source for these runs is the 1080p30 transcode of the 4K clip:
1920x1080, 30 fps, 1.9 Mbps, 14.2 s, 3.4 MB.

All rows use the release build with `video-dmabuf`, a 15 s window, and the same
NixOS session. VRAM and GTT come from `drm-memory-*` in the client fdinfo;
system VRAM comes from `mem_info_vram_used`.

| Build | Daemon VRAM | Helper VRAM | System VRAM | Daemon CPU | Helper CPU | Combined CPU |
|---|---:|---:|---:|---:|---:|---:|
| `MemoryHints::Performance`, cache off | 234.0 MiB | 51.1 MiB | 879.7 MiB | 3.98% | 2.39% | 6.29% |
| `MemoryHints::MemoryUsage`, cache off | 54.0 MiB | 51.1 MiB | 708.2 MiB | 4.24% | 2.25% | 6.61% |
| `MemoryHints::MemoryUsage`, cache on, 6 entries | 72.9 MiB | 51.1 MiB | 708.3 MiB | 4.18% | 2.72% | 6.99% |

`MemoryHints::MemoryUsage` is the largest win: it cuts the daemon's Vulkan
allocation from 234 MiB to 54 MiB and system VRAM by about 171 MiB, with no
measurable CPU regression. The texture cache saves import work but costs about
19 MiB at 1080p (one texture pair per cached surface), so it stays off by
default. The cache limit defaults to six entries; each entry is about 3 MiB at
1080p and 12 MiB at 4K.

The VAAPI pool cap was tested at 4K. The decoder's reference frames dominate,
so the cap does not reduce total memory:

| 4K pool | Helper VRAM | Helper GTT | Total |
|---|---:|---:|---:|
| decoder default | 173.5 MiB | 12.3 MiB | 185.8 MiB |
| 6 surfaces | 87.9 MiB | 103.6 MiB | 191.5 MiB |

The smaller pool moved allocations from VRAM to GTT instead of freeing them,
so `video_pool_size` defaults to zero (decoder default). The frames in flight
cap dropped from eight to four, which still covers the one-frame renderer.

Occlusion was exercised with `LWP_FAULT_OCCLUDED=5`, which reports five draws
as hidden before letting the compositor answer normally:

| State | cgroup CPU | Log |
|---|---:|---|
| forced occluded | 0.03% | `occluded, pausing decode` |
| after the retry | 8.05% | `visible again, playback resumes` |

The timer retries once per second while hidden, so the hidden wallpaper still
costs one wakeup per second instead of 30 decodes per second.

## Interpretation

- The idle rule holds: a static, paused, or finished wallpaper causes zero
  timer wakeups and zero CPU.
- VA-API plus NV12 cuts the 4K source from about 1.34 cores combined to 0.43
  cores, a 3.1x reduction. Software decode plus NV12 lands at 1.03 cores, so
  hardware decode is responsible for most of the win and the NV12 upload is
  responsible for the daemon share dropping from about 20% to 11-13%.
- Zero-copy dmabuf import removes the remaining transfer cost. The 4K source
  drops from 43.9% to 6.5-7.1% of one core combined, a 6.2x reduction, and the
  1080p source from 43.1-44.8% to 6.3-7.9%, a 6.7x reduction. The daemon's own
  share falls from 12-14% to 4-5% because the NV12 upload is gone, and the
  decoder's share falls from about 31% to 2-3% because there is no
  `hwdownload` and no pipe. The M3 target of 12% of one core is met by the
  combined cost.
- The remaining cost is per frame and splits cleanly. The daemon spends
  1.47 ms per frame on the Vulkan draw, the Wayland present, and the socket
  round trip. The helper spends 0.90 ms per frame on the VA-API decode, the
  surface export, and the socket send. Together that is 7.1% of a core at
  30 fps, so the plan's 5% row needs a cap of about 22 fps.
- The `ffmpeg` command line also carries a fixed cost of about 15% of a core
  that does not depend on the output rate, because its `fps` filter runs
  after the decoder. The dmabuf helper decodes only the frames it shows, so
  the gap widens as the frame rate cap drops: 5.9x at 30 fps, 10x at 15 fps.
- Wakeups during dmabuf playback are about 91-120/s in the daemon and 60/s in
  the helper, down from 969-1069/s with the `ffmpeg` pipe. The counter is zero
  when playback stops, so this is frame pacing and not a poll loop.
- The RSS target of 150 MB is met by the daemon in both paths (90-96 MB). The
  decoder process is 81 MB for the 1080p helper, 109 MB for the 4K helper,
  171 MB for the `ffmpeg` VA-API decoder, and 212 MB for the 4K `ffmpeg`
  decoder. The combined RSS drops from 268 MB to 172 MB at 1080p and from
  306 MB to 200 MB at 4K.
- Colours assume BT.709 limited range, which is correct for the HD sources used
  here. HDR, full-range, and BT.601 SD sources are not detected yet.

## Limitations

- The RGBA baseline ran with a Zen Browser window on another tag playing a
  YouTube video during every run, which adds scheduler and GPU contention, so
  those numbers are conservative upper bounds. The NV12 runs used an empty tag
  with the browser idle.
- Samples are 10 s long and the tick resolution is 10 ms, so single-run CPU
  values have about one percentage point of quantization error. The two
  samplers differed by up to five percentage points on the software run.
- The 1080p clip was not re-measured with NV12; its rows are the RGBA baseline.
- The 1080p clip is a re-encode of the 4K source, not an independent sample.
- The dmabuf rows decode at source resolution and let the GPU scale, while the
  `ffmpeg` rows scale in the filter graph to the 1920x1080 budget. The two
  paths therefore render at different quality, and the dmabuf path does more
  decode work for the 4K source.
- The helper protocol allocates a small JSON message and the metadata vectors
  per frame. This is far below the pixel cost, but the plan's "no per-frame
  allocation" rule is not met on the dmabuf path.
- GPU engine time comes from `drm-engine-gfx` and `drm-engine-dec` in the
  client fdinfo. The amdgpu `power1_input` value is whole-GPU and moves with
  the compositor and browser, so the resource-control rows above do not use it
  for attribution.
