//! The wallpaper daemon.
//!
//! One process owns the Wayland connection, one layer surface per output, one
//! wgpu device, and all playback state. Clients only send commands over IPC.

mod config;
mod session;
mod store;

use std::cell::RefCell;
use std::collections::HashMap;
use std::fs::OpenOptions;

use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use calloop::channel::{Event as ChannelEvent, channel};
use calloop::timer::{TimeoutAction, Timer};
use calloop::{EventLoop, LoopHandle, RegistrationToken};
use calloop_wayland_source::WaylandSource;
use serde_json::{Value, json};
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::wl_compositor::{self, WlCompositor};
use wayland_client::protocol::wl_output::{self, WlOutput};
use wayland_client::protocol::wl_registry::{self, WlRegistry};
use wayland_client::protocol::wl_surface::{self, WlSurface};
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle, WEnum};
use wayland_protocols_wlr::layer_shell::v1::client::zwlr_layer_shell_v1::{
    Layer, ZwlrLayerShellV1,
};
use wayland_protocols_wlr::layer_shell::v1::client::zwlr_layer_surface_v1::{
    self, Anchor, KeyboardInteractivity, ZwlrLayerSurfaceV1,
};

use crate::cli::{Fit, Transition};
use crate::ipc::{self, Envelope, Request, Response};
use crate::render::{DrawOutcome, Gpu, OutputSurface};
use crate::source::video::{HwAccel, VideoOptions};
use crate::source::{FrameData, Source, WallpaperSpec};
use crate::util::paths;

use self::config::{Config, PlaylistConfig};
use self::session::{SessionEvent, SessionState, SessionWatcher};
use self::store::{Assignment, Store};

const NAMESPACE: &str = "lwp";

/// True when this build can decode video without a pixel copy.
pub const HAS_ZERO_COPY: bool = cfg!(feature = "video-dmabuf");

/// How often a failed present is retried before the output waits for the next
/// source frame (or the next command) instead of polling.
const MAX_REDRAW_ATTEMPTS: u32 = 5;

/// How many consecutive draw errors mean that the GPU device is broken. The
/// device is rebuilt when the count is reached.
const MAX_DRAW_ERRORS: u32 = 5;

pub fn run(_foreground: bool) -> Result<()> {
    let runtime = paths::runtime_dir();
    std::fs::create_dir_all(&runtime)
        .with_context(|| format!("cannot create {}", runtime.display()))?;

    let _lock = DaemonLock::acquire(&paths::lock_path())?;

    let socket_path = paths::socket_path();
    let _ = std::fs::remove_file(&socket_path);
    let listener = UnixListener::bind(&socket_path)
        .with_context(|| format!("cannot bind {}", socket_path.display()))?;
    std::fs::set_permissions(&socket_path, std::fs::Permissions::from_mode(0o600))
        .with_context(|| format!("cannot restrict {}", socket_path.display()))?;

    let conn = connect_wayland()?;
    let (globals, mut event_queue) =
        registry_queue_init::<App>(&conn).context("cannot read the Wayland registry")?;
    let qh = event_queue.handle();

    let compositor: WlCompositor = globals
        .bind(&qh, 4..=6, ())
        .context("compositor does not advertise wl_compositor v4")?;
    let layer_shell: ZwlrLayerShellV1 = globals
        .bind(&qh, 1..=4, ())
        .context("compositor does not advertise zwlr_layer_shell_v1")?;

    let config_path = Config::path();
    let config_generation = Config::generation(&config_path);
    let config = Config::load(&config_path).unwrap_or_else(|err| {
        tracing::warn!("{err:#}");
        Config::default()
    });
    let store = Store::load();
    let (anim_tx, anim_rx) = channel::<()>();

    let mut app = App {
        anim_tx,
        conn: conn.clone(),
        qh: qh.clone(),
        compositor,
        layer_shell,
        outputs: HashMap::new(),
        next_output_id: 1,
        gpu: None,
        config_path,
        config,
        store_path: Store::path(),
        store,
        fade_ms: 350,
        default_fps: 30,
        default_fit: Fit::Cover,
        default_transition: Transition::Fade,
        video_max_width: 1920,
        video_max_height: 1080,
        video_threads: 2,
        video_hwaccel: HwAccel::Auto,
        pause_on_occlusion: true,
        occlusion_retry_ms: 1000,
        video_pool_size: 0,
        video_texture_cache: false,
        video_texture_cache_size: 6,
        playlists: HashMap::new(),
        started: Instant::now(),
        socket: socket_path.display().to_string(),
        session: SessionState::default(),
        fault_device_loss: std::env::var("LWP_FAULT_DEVICE_LOSS")
            .ok()
            .and_then(|value| value.parse().ok()),
        fault_occluded: std::env::var("LWP_FAULT_OCCLUDED")
            .ok()
            .and_then(|value| value.parse().ok()),
        frames_drawn: 0,
        draw_errors: 0,
        config_generation,
    };
    app.apply_settings();

    for global in globals.contents().clone_list() {
        if global.interface == "wl_output" {
            let output = globals.registry().bind::<WlOutput, (), App>(
                global.name,
                global.version.min(4),
                &qh,
                (),
            );
            app.add_output(global.name, output);
        }
    }

    event_queue
        .roundtrip(&mut app)
        .context("Wayland roundtrip failed while probing outputs")?;

    tracing::info!(
        "daemon ready: {} output(s), socket {}",
        app.outputs.len(),
        socket_path.display()
    );
    if HAS_ZERO_COPY {
        tracing::info!("video decodes through the zero-copy dmabuf path");
    } else {
        tracing::info!(
            "video decodes through the ffmpeg command line; rebuild with \
             --features video-dmabuf for the zero-copy path"
        );
    }

    let (tx, rx) = channel::<Envelope>();
    ipc::serve(listener, tx);

    let mut event_loop: EventLoop<App> =
        EventLoop::try_new().context("cannot create event loop")?;
    let handle = event_loop.handle();

    WaylandSource::new(conn, event_queue)
        .insert(handle.clone())
        .map_err(|err| anyhow!("cannot watch the Wayland socket: {err}"))?;
    handle
        .insert_source(rx, |event, _, app| {
            if let ChannelEvent::Msg(envelope) = event {
                app.handle_envelope(envelope);
            }
        })
        .map_err(|err| anyhow!("cannot watch the IPC channel: {err}"))?;

    // Animation is timer driven. The channel only exists to move, replace, or
    // drop that timer when playback starts, stops, or changes rate. While a
    // static wallpaper is idle no timer is registered at all.
    let timer_key: Rc<RefCell<Option<RegistrationToken>>> = Rc::new(RefCell::new(None));
    {
        let timer_handle = handle.clone();
        let key = timer_key.clone();
        handle
            .insert_source(anim_rx, move |_, _, app| {
                reschedule_timer(&timer_handle, &key, app);
            })
            .map_err(|err| anyhow!("cannot watch the animation channel: {err}"))?;
    }

    // The session lock and the suspend signal stop the decoding. The watcher
    // is optional: a session that logind does not know about simply keeps
    // playing.
    let (session_tx, session_rx) = channel::<SessionEvent>();
    let _session_watcher = match SessionWatcher::spawn(session_tx) {
        Ok(watcher) => Some(watcher),
        Err(err) => {
            tracing::debug!("cannot watch the session state: {err:#}");
            None
        }
    };
    handle
        .insert_source(session_rx, |event, _, app| {
            if let ChannelEvent::Msg(state) = event {
                app.set_session_state(state);
            }
        })
        .map_err(|err| anyhow!("cannot watch the session channel: {err}"))?;

    // A clean shutdown matters. The decoders are child processes, and an
    // abrupt exit would leave them running on their own.
    let signals = calloop::signals::Signals::new(&[
        calloop::signals::Signal::SIGTERM,
        calloop::signals::Signal::SIGINT,
    ])
    .map_err(|err| anyhow!("cannot watch the termination signals: {err}"))?;
    let stop = event_loop.get_signal();
    handle
        .insert_source(signals, move |event, _, _| {
            tracing::info!("received {:?}, shutting down", event.signal());
            stop.stop();
            stop.wakeup();
        })
        .map_err(|err| anyhow!("cannot watch the termination signals: {err}"))?;

    if let Some((name, interval)) = app.rotation_schedule() {
        let timer = Timer::from_duration(interval);
        handle
            .insert_source(timer, move |_, _, app| {
                app.rotate(&name);
                TimeoutAction::ToDuration(interval)
            })
            .map_err(|err| anyhow!("cannot schedule playlist rotation: {err}"))?;
    }

    event_loop
        .run(None, &mut app, |_| {})
        .context("event loop failed")?;

    let _ = std::fs::remove_file(&socket_path);
    Ok(())
}

use nix::fcntl::{Flock, FlockArg};

/// How long the daemon waits for the Wayland display to appear.
const WAYLAND_WAIT: Duration = Duration::from_secs(30);

/// Connect to the Wayland display, waiting for the compositor.
///
/// A user service starts with the graphical session, and the compositor may
/// still be coming up. Waiting here keeps the service from failing in a
/// loop, and it turns a slow login into a slow start instead of a broken
/// wallpaper.
fn connect_wayland() -> Result<Connection> {
    let deadline = Instant::now() + WAYLAND_WAIT;
    loop {
        match Connection::connect_to_env() {
            Ok(conn) => return Ok(conn),
            Err(err) => {
                if Instant::now() >= deadline {
                    return Err(err).context(
                        "cannot connect to Wayland (is WAYLAND_DISPLAY set, and is the \
                         compositor running?)",
                    );
                }
                tracing::debug!("waiting for the Wayland display: {err}");
                std::thread::sleep(Duration::from_millis(250));
            }
        }
    }
}

struct DaemonLock {
    _lock: Flock<std::fs::File>,
}

impl DaemonLock {
    fn acquire(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(path)
            .with_context(|| format!("cannot open {}", path.display()))?;
        let lock = Flock::lock(file, FlockArg::LockExclusiveNonblock)
            .map_err(|(_, err)| anyhow!("another lwp daemon is already running ({err})"))?;
        Ok(Self { _lock: lock })
    }
}

pub struct App {
    anim_tx: calloop::channel::Sender<()>,
    conn: Connection,
    qh: QueueHandle<App>,
    compositor: WlCompositor,
    layer_shell: ZwlrLayerShellV1,
    outputs: HashMap<u64, OutputEntry>,
    next_output_id: u64,
    gpu: Option<Gpu>,
    config_path: PathBuf,
    config: Config,
    store_path: PathBuf,
    store: Store,
    fade_ms: u64,
    default_fps: u32,
    default_fit: Fit,
    default_transition: Transition,
    video_max_width: u32,
    video_max_height: u32,
    video_threads: u32,
    video_hwaccel: HwAccel,
    pause_on_occlusion: bool,
    occlusion_retry_ms: u64,
    video_pool_size: u32,
    video_texture_cache: bool,
    video_texture_cache_size: usize,
    playlists: HashMap<String, PlaylistState>,
    started: Instant,
    socket: String,
    /// The session is locked or the machine is about to suspend, so nothing
    /// is decoded.
    session: SessionState,
    /// The frame after which the GPU device is destroyed on purpose. This
    /// exists to test the recovery path.
    fault_device_loss: Option<u32>,
    /// The number of draws to report as occluded, to exercise the pause path.
    fault_occluded: Option<u32>,
    /// The number of frames drawn since the daemon started.
    frames_drawn: u32,
    /// The number of consecutive frames that could not be drawn. A broken
    /// device reports the failure here, because a lost device never reaches
    /// the point where the driver reports it.
    draw_errors: u32,
    /// A hash of the configuration file, to notice that it changed.
    config_generation: u64,
}

struct OutputEntry {
    id: u64,
    global_name: u32,
    proxy: WlOutput,
    name: String,
    description: String,
    scale: i32,
    mode: Option<(i32, i32)>,
    done: bool,
    layer: Option<ZwlrLayerSurfaceV1>,
    surface: Option<WlSurface>,
    gpu: Option<OutputSurface>,
    size: (u32, u32),
    configured: bool,
    initialized: bool,
    wallpaper: Option<Wallpaper>,
    pending: Option<PendingSpec>,
}

struct PendingSpec {
    spec: WallpaperSpec,
    transition: Transition,
}

struct Wallpaper {
    source: Source,
    /// The resolved spec of the running source. It is kept so the daemon can
    /// restart the same wallpaper on the `ffmpeg` fallback path.
    spec: WallpaperSpec,
    fit: Fit,
    once: bool,
    playing: bool,
    /// The compositor reported the surface as hidden. Decoding is paused and
    /// the timer retries slowly until it is visible again.
    occluded: bool,
    needs_redraw: bool,
    redraw_attempts: u32,
    frame_delay: Duration,
    next_at: Instant,
    transition: Option<Fade>,
}

impl Wallpaper {
    /// Advance the deadline in fixed steps so decode time does not accumulate
    /// into drift. If the decoder fell far behind, resynchronise instead of
    /// presenting a burst of stale frames.
    fn schedule_next(&mut self, now: Instant) {
        self.next_at += self.frame_delay;
        if self.next_at <= now {
            self.next_at = now + self.frame_delay;
        }
    }
}

struct Fade {
    started: Instant,
    duration: Duration,
}

struct PlaylistState {
    config: PlaylistConfig,
    index: usize,
}

impl App {
    fn apply_settings(&mut self) {
        self.fade_ms = self.config.daemon.fade_ms;
        self.default_fps = self.config.daemon.default_fps.max(1);
        self.default_fit = self.config.daemon.default_fit;
        self.default_transition = self.config.daemon.default_transition;
        self.video_max_width = self.config.daemon.video_max_width.max(2);
        self.video_max_height = self.config.daemon.video_max_height.max(2);
        self.video_threads = self.config.daemon.video_threads.max(1);
        self.video_hwaccel = self.config.daemon.video_hwaccel;
        self.pause_on_occlusion = self.config.daemon.pause_on_occlusion;
        self.occlusion_retry_ms = self.config.daemon.occlusion_retry_ms.max(50);
        self.video_pool_size = self.config.daemon.video_pool_size.min(64);
        self.video_texture_cache = self.config.daemon.video_texture_cache;
        self.video_texture_cache_size = self.config.daemon.video_texture_cache_size.min(64);
        self.playlists = self
            .config
            .playlists
            .iter()
            .map(|(name, config)| {
                let index = self
                    .playlists
                    .get(name)
                    .map(|state| state.index)
                    .unwrap_or(0);
                (
                    name.clone(),
                    PlaylistState {
                        config: config.clone(),
                        index,
                    },
                )
            })
            .collect();
    }

    fn rotation_schedule(&self) -> Option<(String, Duration)> {
        self.playlists.iter().find_map(|(name, state)| {
            state
                .config
                .interval()
                .map(|interval| (name.clone(), interval))
        })
    }

    fn add_output(&mut self, global_name: u32, proxy: WlOutput) {
        if self.outputs.values().any(|entry| entry.proxy == proxy) {
            return;
        }
        let id = self.next_output_id;
        self.next_output_id += 1;
        tracing::debug!("output {global_name} appeared");
        self.outputs.insert(
            id,
            OutputEntry {
                id,
                global_name,
                proxy,
                name: String::new(),
                description: String::new(),
                scale: 1,
                mode: None,
                done: false,
                layer: None,
                surface: None,
                gpu: None,
                size: (0, 0),
                configured: false,
                initialized: false,
                wallpaper: None,
                pending: None,
            },
        );
    }

    fn remove_output_by_global(&mut self, global_name: u32) {
        let Some(id) = self
            .outputs
            .values()
            .find(|entry| entry.global_name == global_name)
            .map(|entry| entry.id)
        else {
            return;
        };
        if let Some(mut entry) = self.outputs.remove(&id) {
            if let Some(name) = Some(entry.name.clone()).filter(|name| !name.is_empty()) {
                tracing::info!("output {name} disappeared");
            }
            entry.gpu = None;
            if let Some(layer) = entry.layer.take() {
                layer.destroy();
            }
            if let Some(surface) = entry.surface.take() {
                surface.destroy();
            }
            if entry.proxy.version() >= 3 {
                entry.proxy.release();
            }
        }
        self.schedule_animation();
    }

    fn on_output_event(&mut self, proxy: &WlOutput, event: wl_output::Event) {
        let Some(id) = self
            .outputs
            .values()
            .find(|entry| entry.proxy == *proxy)
            .map(|entry| entry.id)
        else {
            return;
        };
        let Some(entry) = self.outputs.get_mut(&id) else {
            return;
        };

        match event {
            wl_output::Event::Geometry { .. } => {}
            wl_output::Event::Mode {
                flags,
                width,
                height,
                ..
            } => {
                let current = match flags {
                    WEnum::Value(flags) => flags.contains(wl_output::Mode::Current),
                    WEnum::Unknown(_) => true,
                };
                if current || entry.mode.is_none() {
                    entry.mode = Some((width, height));
                }
            }
            wl_output::Event::Scale { factor } => {
                entry.scale = factor.max(1);
            }
            wl_output::Event::Name { name } => {
                entry.name = name;
            }
            wl_output::Event::Description { description } => {
                entry.description = description;
            }
            wl_output::Event::Done => {
                entry.done = true;
                self.on_output_done(id);
            }
            _ => {}
        }
    }

    fn on_output_done(&mut self, id: u64) {
        let Some(entry) = self.outputs.get(&id) else {
            return;
        };
        if entry.layer.is_some() || entry.mode.is_none() {
            return;
        }
        if let Err(err) = self.create_layer(id) {
            tracing::error!("cannot create layer surface for output {id}: {err:#}");
        }
    }

    fn create_layer(&mut self, id: u64) -> Result<()> {
        let Some(entry) = self.outputs.get(&id) else {
            return Ok(());
        };
        let surface = self.compositor.create_surface(&self.qh, ());
        let layer = self.layer_shell.get_layer_surface(
            &surface,
            Some(&entry.proxy),
            Layer::Background,
            NAMESPACE.to_string(),
            &self.qh,
            id,
        );
        layer.set_anchor(Anchor::all());
        layer.set_exclusive_zone(-1);
        layer.set_keyboard_interactivity(KeyboardInteractivity::None);
        layer.set_size(0, 0);
        surface.commit();

        let entry = self.outputs.get_mut(&id).expect("output vanished");
        entry.surface = Some(surface);
        entry.layer = Some(layer);
        Ok(())
    }

    fn on_configure(&mut self, id: u64, serial: u32, width: u32, height: u32) {
        let Some(entry) = self.outputs.get_mut(&id) else {
            return;
        };
        let Some(layer) = entry.layer.as_ref() else {
            return;
        };
        layer.ack_configure(serial);

        let scale = entry.scale.max(1) as u32;
        let (logical_w, logical_h) = if width > 0 && height > 0 {
            (width, height)
        } else {
            match entry.mode {
                Some((mode_w, mode_h)) => (
                    (mode_w.max(1) as u32) / scale,
                    (mode_h.max(1) as u32) / scale,
                ),
                None => (0, 0),
            }
        };

        if logical_w == 0 || logical_h == 0 {
            tracing::warn!("output {id} configured with an empty size; waiting for a mode");
            return;
        }

        let buffer_w = logical_w * scale;
        let buffer_h = logical_h * scale;
        entry.size = (buffer_w, buffer_h);
        entry.configured = true;

        if let Some(surface) = entry.surface.as_ref() {
            surface.set_buffer_scale(scale as i32);
        }

        let surface = entry.surface.clone();
        let Some(surface) = surface else {
            return;
        };

        if self.gpu.is_none() {
            match Gpu::new(&self.conn) {
                Ok(gpu) => self.gpu = Some(gpu),
                Err(err) => {
                    tracing::error!("cannot initialise the GPU: {err:#}");
                    return;
                }
            }
        }

        let gpu = self.gpu.as_ref().expect("gpu just created");
        let entry = self.outputs.get_mut(&id).expect("output vanished");
        match entry.gpu.as_mut() {
            Some(existing) => {
                if let Err(err) = existing.resize(gpu, buffer_w, buffer_h) {
                    tracing::error!("cannot resize output {id}: {err:#}");
                    return;
                }
            }
            None => match gpu.attach(&self.conn, &surface, buffer_w, buffer_h) {
                Ok(created) => entry.gpu = Some(created),
                Err(err) => {
                    tracing::error!("cannot create GPU surface for output {id}: {err:#}");
                    return;
                }
            },
        }

        self.apply_initial(id);
    }

    fn apply_initial(&mut self, id: u64) {
        let Some(entry) = self.outputs.get(&id) else {
            return;
        };
        if entry.initialized {
            if entry.wallpaper.is_some() {
                self.tick(id);
            }
            return;
        }

        let pending = self
            .outputs
            .get_mut(&id)
            .and_then(|entry| entry.pending.take());
        if let Some(pending) = pending {
            if let Err(err) = self.apply_spec(id, pending.spec, pending.transition, true) {
                tracing::error!("cannot restore pending wallpaper: {err:#}");
            }
            return;
        }

        // The store remembers the last applied wallpaper, but only while the
        // configuration has not changed. A changed configuration wins, so a
        // declarative setup takes effect instead of being hidden by an old
        // assignment.
        let store_is_current = self.store.config_generation == self.config_generation;
        let rule = self
            .outputs
            .get(&id)
            .and_then(|entry| self.config.matching_rule(&entry.name).cloned());

        match (rule, store_is_current) {
            (Some(rule), false) => {
                let spec = WallpaperSpec {
                    source: rule.source,
                    fit: rule.fit.unwrap_or(self.default_fit),
                    fps: rule.fps.unwrap_or(self.default_fps),
                    once: rule.once,
                };
                let transition = rule.transition.unwrap_or(self.default_transition);
                if let Err(err) = self.apply_spec(id, spec, transition, true) {
                    tracing::error!("cannot apply config rule: {err:#}");
                }
            }
            _ => {
                if let Some(assignment) = self
                    .outputs
                    .get(&id)
                    .and_then(|entry| self.store.get(&entry.name).cloned())
                {
                    let spec = WallpaperSpec {
                        source: assignment.source,
                        fit: assignment.fit,
                        fps: assignment.fps,
                        once: assignment.once,
                    };
                    if let Err(err) = self.apply_spec(id, spec, self.default_transition, true) {
                        tracing::error!("cannot restore saved wallpaper: {err:#}");
                    }
                }
            }
        }

        if let Some(entry) = self.outputs.get_mut(&id) {
            entry.initialized = true;
        }
        if self
            .outputs
            .get(&id)
            .is_some_and(|entry| entry.wallpaper.is_some())
        {
            self.tick(id);
        }
    }

    fn apply_spec(
        &mut self,
        id: u64,
        spec: WallpaperSpec,
        transition: Transition,
        initial: bool,
    ) -> Result<()> {
        self.apply_spec_with_dmabuf(id, spec, transition, initial, true)
    }

    /// Apply a wallpaper to one output.
    ///
    /// `allow_dmabuf` is false when the daemon restarts a wallpaper on the
    /// `ffmpeg` command line after the dmabuf helper failed. The helper is
    /// only offered when the GPU can import dmabufs in the first place.
    fn apply_spec_with_dmabuf(
        &mut self,
        id: u64,
        spec: WallpaperSpec,
        transition: Transition,
        initial: bool,
        allow_dmabuf: bool,
    ) -> Result<()> {
        let gpu = self.gpu.as_ref().context("GPU is not ready")?;
        let dmabuf = allow_dmabuf && gpu.dmabuf_supported();
        let max_width = self.video_max_width;
        let max_height = self.video_max_height;
        let threads = self.video_threads;
        let hwaccel = self.video_hwaccel;
        let pool = self.video_pool_size;
        let cache_limit = if self.video_texture_cache {
            self.video_texture_cache_size
        } else {
            0
        };
        let options = |dmabuf: bool| VideoOptions {
            max_width,
            max_height,
            fps: spec.fps,
            once: spec.once,
            threads,
            hwaccel,
            dmabuf,
            pool,
        };
        let mut source = Source::open(&spec.source, options(dmabuf))?;
        let dmabuf_source = source.is_dmabuf();

        let Some(entry) = self.outputs.get_mut(&id) else {
            bail!("unknown output");
        };
        let Some(surface) = entry.gpu.as_mut() else {
            entry.pending = Some(PendingSpec { spec, transition });
            return Ok(());
        };
        let fallback_spec = spec.clone();
        // A new source starts a new helper and its own VAAPI surface ids, so
        // imported textures cached for the previous source must not be reused.
        surface.clear_dmabuf_cache();

        // A dmabuf source cannot be crossfaded: the incoming image would have
        // to be a second imported surface, and the fade would keep the first
        // one alive for the whole transition.
        let fade = !dmabuf_source && !initial && transition == Transition::Fade && self.fade_ms > 0;
        tracing::debug!(
            "apply {} to output {id} (fade={fade}, fps={}, dmabuf={dmabuf_source})",
            spec.source.display(),
            spec.fps
        );
        if fade {
            surface.set_next(gpu, source.current(), spec.fit);
        } else {
            if let Err(err) = apply_source_frame(&mut source, surface, gpu, spec.fit, cache_limit) {
                if !dmabuf_source {
                    return Err(err);
                }
                // The helper produced a frame the GPU could not import. Fall
                // back to the command line decoder, which uploads plain pixels.
                tracing::warn!(
                    "dmabuf import failed for {}: {err:#}; using the ffmpeg path",
                    spec.source.display()
                );
                source = Source::open(&spec.source, options(false))?;
                surface.clear_dmabuf_cache();
                apply_source_frame(&mut source, surface, gpu, spec.fit, cache_limit)?;
            }
            surface.set_next(gpu, source.current(), spec.fit);
        }

        let min_delay = Duration::from_millis(1000 / u64::from(spec.fps.max(1)));
        let delay = source.delay().max(min_delay);
        entry.wallpaper = Some(Wallpaper {
            source,
            spec: fallback_spec,
            fit: spec.fit,
            once: spec.once,
            playing: true,
            occluded: false,
            needs_redraw: true,
            redraw_attempts: 0,
            frame_delay: delay,
            next_at: Instant::now() + delay,
            transition: fade.then(|| Fade {
                started: Instant::now(),
                duration: Duration::from_millis(self.fade_ms),
            }),
        });

        if let Some(name) = Some(entry.name.clone()).filter(|name| !name.is_empty()) {
            self.store.set(Assignment {
                output: name,
                source: spec.source,
                fit: spec.fit,
                fps: spec.fps,
                once: spec.once,
            });
            self.store.config_generation = self.config_generation;
            self.save_store();
        }

        self.schedule_animation();
        Ok(())
    }

    fn save_store(&self) {
        if let Err(err) = self.store.save(&self.store_path) {
            tracing::warn!("cannot persist state: {err:#}");
        }
    }

    /// Rebuild the GPU after a device loss.
    ///
    /// The device takes the surfaces and the textures with it, so every output
    /// gets a new surface and every wallpaper is applied again. The sources
    /// are reopened, which also restarts the decoder helper.
    fn recover_gpu(&mut self) {
        tracing::error!("the GPU device was lost, recreating it");
        self.draw_errors = 0;
        self.gpu = None;
        for entry in self.outputs.values_mut() {
            entry.gpu = None;
        }

        let gpu = match Gpu::new(&self.conn) {
            Ok(gpu) => gpu,
            Err(err) => {
                tracing::error!("cannot recreate the GPU device: {err:#}");
                return;
            }
        };

        let mut restored = Vec::new();
        for (id, entry) in self.outputs.iter_mut() {
            let Some(surface) = entry.surface.clone() else {
                continue;
            };
            let (width, height) = entry.size;
            if width == 0 || height == 0 {
                continue;
            }
            match gpu.attach(&self.conn, &surface, width, height) {
                Ok(created) => {
                    entry.gpu = Some(created);
                    restored.push(*id);
                }
                Err(err) => {
                    tracing::error!("cannot recreate the GPU surface for output {id}: {err:#}");
                }
            }
        }
        self.gpu = Some(gpu);

        for id in restored {
            let spec = self
                .outputs
                .get(&id)
                .and_then(|entry| entry.wallpaper.as_ref())
                .map(|wallpaper| wallpaper.spec.clone());
            let Some(spec) = spec else {
                continue;
            };
            if let Err(err) = self.apply_spec(id, spec, Transition::None, false) {
                tracing::error!("cannot restore the wallpaper on output {id}: {err:#}");
            }
        }
        self.schedule_animation();
    }

    /// Draw one output if a new source frame or a transition step is due.
    ///
    /// Pacing is timer driven: `next_deadline` computes the next wakeup and
    /// `tick_due` runs from the timer. Empty surface commits are never used as
    /// a wakeup source, because wlroots compositors acknowledge them right
    /// away and that turns into a busy loop.
    fn tick(&mut self, id: u64) {
        // A lost device takes every texture and surface with it. The outputs
        // have to be rebuilt before anything can be drawn. A broken device
        // also fails the draw, and a lost device never gets far enough for
        // the driver to report it, so the failures count as well.
        if self.gpu.as_ref().is_some_and(Gpu::lost) || self.draw_errors >= MAX_DRAW_ERRORS {
            self.recover_gpu();
            return;
        }
        let Some(gpu) = self.gpu.as_ref() else {
            return;
        };
        let cache_limit = if self.video_texture_cache {
            self.video_texture_cache_size
        } else {
            0
        };
        let pause_on_occlusion = self.pause_on_occlusion;
        let occlusion_retry = Duration::from_millis(self.occlusion_retry_ms);
        let Some(entry) = self.outputs.get_mut(&id) else {
            return;
        };

        let now = Instant::now();
        let mut draw = false;
        let mut mix = 0.0f32;
        // Set when the dmabuf helper fails and the wallpaper has to be
        // restarted on the `ffmpeg` command line.
        let mut fallback: Option<WallpaperSpec> = None;

        if let (Some(surface), Some(wallpaper)) = (entry.gpu.as_mut(), entry.wallpaper.as_mut()) {
            if let Some(fade) = &wallpaper.transition {
                let elapsed = now.saturating_duration_since(fade.started);
                let duration = fade.duration.as_secs_f32().max(0.001);
                let fraction = (elapsed.as_secs_f32() / duration).clamp(0.0, 1.0);
                mix = fraction;
                draw = true;

                if fraction >= 1.0 {
                    wallpaper.transition = None;
                    surface.swap_textures(gpu);
                    mix = 0.0;
                    wallpaper.next_at = now + wallpaper.frame_delay;
                }
            } else if wallpaper.occluded {
                // The surface was hidden on the last attempt. Do not advance
                // the decoder; just redraw the frame already in the slot to
                // ask the compositor whether the output is visible again.
                draw = true;
            } else if wallpaper.source.is_animated()
                && wallpaper.playing
                && !self.session.paused()
                && now >= wallpaper.next_at
            {
                match wallpaper.source.advance() {
                    Ok(true) => {
                        let fit = wallpaper.fit;
                        match apply_source_frame(
                            &mut wallpaper.source,
                            surface,
                            gpu,
                            fit,
                            cache_limit,
                        ) {
                            Ok(()) => {
                                wallpaper.schedule_next(now);
                                draw = true;
                            }
                            Err(err) => {
                                tracing::warn!("cannot present frame on output {id}: {err:#}");
                                wallpaper.playing = false;
                                if wallpaper.source.is_dmabuf() {
                                    fallback = Some(wallpaper.spec.clone());
                                }
                            }
                        }
                    }
                    Ok(false) => {
                        if wallpaper.once {
                            wallpaper.playing = false;
                        } else if let Err(err) = wallpaper.source.rewind() {
                            tracing::warn!("cannot loop animation: {err:#}");
                            wallpaper.playing = false;
                            if wallpaper.source.is_dmabuf() {
                                fallback = Some(wallpaper.spec.clone());
                            }
                        } else {
                            let fit = wallpaper.fit;
                            match apply_source_frame(
                                &mut wallpaper.source,
                                surface,
                                gpu,
                                fit,
                                cache_limit,
                            ) {
                                Ok(()) => {
                                    wallpaper.next_at = now + wallpaper.frame_delay;
                                    draw = true;
                                }
                                Err(err) => {
                                    tracing::warn!("cannot present frame on output {id}: {err:#}");
                                    wallpaper.playing = false;
                                    if wallpaper.source.is_dmabuf() {
                                        fallback = Some(wallpaper.spec.clone());
                                    }
                                }
                            }
                        }
                    }
                    Err(err) => {
                        tracing::warn!("animation stopped: {err:#}");
                        wallpaper.playing = false;
                        if wallpaper.source.is_dmabuf() {
                            fallback = Some(wallpaper.spec.clone());
                        }
                    }
                }
            }

            // A new source was uploaded (or the surface was just created).
            // Still images have no animation branch, so present them here and
            // then return to idle.
            if wallpaper.needs_redraw {
                wallpaper.needs_redraw = false;
                draw = true;
            }

            if draw {
                tracing::trace!("present output {id} mix={mix}");
                let forced_occlusion = match self.fault_occluded.as_mut() {
                    Some(remaining) if *remaining > 0 => {
                        *remaining -= 1;
                        true
                    }
                    _ => false,
                };
                let outcome = if forced_occlusion {
                    Some(DrawOutcome::Occluded)
                } else {
                    match surface.draw(gpu, mix) {
                        Ok(outcome) => {
                            self.draw_errors = 0;
                            Some(outcome)
                        }
                        Err(err) => {
                            tracing::warn!("draw failed on output {id}: {err:#}");
                            self.draw_errors += 1;
                            None
                        }
                    }
                };
                match outcome {
                    Some(DrawOutcome::Presented) => {
                        if wallpaper.occluded {
                            wallpaper.occluded = false;
                            wallpaper.next_at = now + wallpaper.frame_delay;
                            tracing::debug!("output {id}: visible again, playback resumes");
                        }
                        wallpaper.redraw_attempts = 0;
                    }
                    Some(DrawOutcome::Occluded) if pause_on_occlusion => {
                        if !wallpaper.occluded {
                            tracing::debug!("output {id}: occluded, pausing decode");
                        }
                        wallpaper.occluded = true;
                        wallpaper.needs_redraw = false;
                        wallpaper.redraw_attempts = 0;
                        wallpaper.next_at = now + occlusion_retry;
                    }
                    Some(DrawOutcome::Occluded | DrawOutcome::Timeout | DrawOutcome::Outdated)
                    | None => {
                        // Retry shortly instead of leaving the output blank, but
                        // stop after a few attempts. A busy or out-of-date
                        // surface must not turn into a poll loop.
                        wallpaper.redraw_attempts = wallpaper.redraw_attempts.saturating_add(1);
                        if wallpaper.redraw_attempts < MAX_REDRAW_ATTEMPTS {
                            wallpaper.needs_redraw = true;
                        } else if wallpaper.needs_redraw {
                            wallpaper.needs_redraw = false;
                            tracing::debug!("output {id}: deferring redraws until the next frame");
                        }
                    }
                }
            }
        }

        if draw {
            fault_check(&mut self.fault_device_loss, &mut self.frames_drawn, gpu);
        }

        if let Some(spec) = fallback {
            tracing::warn!(
                "dmabuf video failed on output {id}; falling back to the ffmpeg path for {}",
                spec.source.display()
            );
            if let Err(err) = self.apply_spec_with_dmabuf(id, spec, Transition::None, false, false)
            {
                tracing::error!("cannot fall back to the ffmpeg path on output {id}: {err:#}");
            }
        }
    }

    /// Earliest instant at which any output needs a redraw, or `None` when
    /// everything is idle. A static wallpaper therefore leaves no timer at all.
    fn next_deadline(&self) -> Option<Instant> {
        let now = Instant::now();
        let mut earliest: Option<Instant> = None;
        for entry in self.outputs.values() {
            let Some(wallpaper) = entry.wallpaper.as_ref() else {
                continue;
            };
            let candidate = if wallpaper.transition.is_some() {
                now + Duration::from_millis(16)
            } else if wallpaper.needs_redraw {
                now + Duration::from_millis(10)
            } else if wallpaper.source.is_animated() && wallpaper.playing && !self.session.paused()
            {
                wallpaper.next_at
            } else {
                continue;
            };
            earliest = Some(match earliest {
                Some(current) => current.min(candidate),
                None => candidate,
            });
        }
        earliest
    }

    fn tick_due(&mut self) {
        let ids: Vec<u64> = self.outputs.keys().copied().collect();
        for id in ids {
            self.tick(id);
        }
    }

    /// Ask the event loop to recompute the animation timer. Cheap and
    /// idempotent: the receiver replaces the registered timer.
    fn schedule_animation(&self) {
        let _ = self.anim_tx.send(());
    }

    /// Pause or resume the playback because the session state changed.
    ///
    /// A locked session and a machine that is about to suspend decode
    /// nothing: the wallpaper keeps the last frame and the helper waits for
    /// the next command. The timer is dropped while paused, so the daemon
    /// sleeps like it does for a static wallpaper.
    fn set_session_state(&mut self, event: SessionEvent) {
        if !self.session.apply(event) {
            return;
        }
        if self.session.paused() {
            tracing::info!("session paused, playback is stopped");
        } else {
            tracing::info!("session resumed, playback continues");
        }
        // Re-arm or drop the animation timer.
        self.schedule_animation();
    }

    fn clear_output(&mut self, id: u64) {
        let Some(gpu) = self.gpu.as_ref() else {
            return;
        };
        let Some(entry) = self.outputs.get_mut(&id) else {
            return;
        };
        entry.wallpaper = None;
        entry.pending = None;

        let Some(surface) = entry.gpu.as_mut() else {
            return;
        };

        let frame = FrameData::rgba(1, 1, vec![0, 0, 0, 255]);
        surface.set_current(gpu, &frame, Fit::Fill);
        surface.set_next(gpu, &frame, Fit::Fill);
        if let Err(err) = surface.draw(gpu, 0.0) {
            tracing::warn!("cannot paint clear frame: {err:#}");
        }
    }

    fn resolve_targets(&self, names: &[String]) -> Result<Vec<u64>> {
        if names.is_empty() {
            let mut ids: Vec<u64> = self.outputs.keys().copied().collect();
            ids.sort_unstable();
            if ids.is_empty() {
                bail!("no outputs are known yet");
            }
            return Ok(ids);
        }

        let mut ids = Vec::with_capacity(names.len());
        for name in names {
            match self
                .outputs
                .values()
                .find(|entry| entry.name == *name || entry.description == *name)
            {
                Some(entry) => ids.push(entry.id),
                None => {
                    let known = self
                        .outputs
                        .values()
                        .map(|entry| entry.name.as_str())
                        .filter(|name| !name.is_empty())
                        .collect::<Vec<_>>()
                        .join(", ");
                    bail!("unknown output {name}; available: {known}");
                }
            }
        }
        ids.sort_unstable();
        ids.dedup();
        Ok(ids)
    }

    fn handle_envelope(&mut self, envelope: Envelope) {
        let response = self.handle_request(envelope.request);
        self.schedule_animation();
        let _ = envelope.reply.send(response);
    }

    fn handle_request(&mut self, request: Request) -> Response {
        match self.dispatch(request) {
            Ok(data) => Response::ok(data),
            Err(err) => Response::error("error", format!("{err:#}")),
        }
    }

    fn dispatch(&mut self, request: Request) -> Result<Value> {
        match request {
            Request::Ping => Ok(json!({ "pong": true })),
            Request::Set(request) => {
                let targets = self.resolve_targets(&request.outputs)?;
                if !request.source.is_file() {
                    bail!("source is not a file: {}", request.source.display());
                }

                let spec = WallpaperSpec {
                    source: request.source.clone(),
                    fit: request.fit,
                    fps: request.fps.unwrap_or(self.default_fps).max(1),
                    once: request.once,
                };

                let mut applied = Vec::new();
                let mut first_error = None;
                for id in &targets {
                    let configured = self
                        .outputs
                        .get(id)
                        .map(|entry| entry.configured)
                        .unwrap_or(false);

                    let result = if configured {
                        self.apply_spec(*id, spec.clone(), request.transition, false)
                    } else {
                        let pending = PendingSpec {
                            spec: spec.clone(),
                            transition: request.transition,
                        };
                        if let Some(entry) = self.outputs.get_mut(id) {
                            entry.pending = Some(pending);
                        }
                        Ok(())
                    };

                    if let Err(err) = result {
                        tracing::warn!("cannot set wallpaper: {err:#}");
                        if first_error.is_none() {
                            first_error = Some(format!("{err:#}"));
                        }
                    } else if let Some(entry) = self.outputs.get(id) {
                        if !entry.name.is_empty() && !applied.contains(&entry.name) {
                            applied.push(entry.name.clone());
                        }
                    }
                }

                if applied.is_empty() && first_error.is_none() {
                    bail!("no configured outputs to apply the wallpaper to");
                }
                if let Some(err) = first_error {
                    if applied.is_empty() {
                        bail!("{err}");
                    }
                }

                for id in &targets {
                    self.tick(*id);
                }

                Ok(json!({ "applied": applied }))
            }
            Request::Unset { outputs } => {
                let targets = self.resolve_targets(&outputs)?;
                let mut cleared = Vec::new();
                for id in targets {
                    if let Some(entry) = self.outputs.get(&id) {
                        if !entry.name.is_empty() {
                            self.store.remove(&entry.name);
                            cleared.push(entry.name.clone());
                        }
                    }
                    self.clear_output(id);
                }
                self.save_store();
                Ok(json!({ "cleared": cleared }))
            }
            Request::List => {
                let mut rows = Vec::new();
                let mut entries: Vec<&OutputEntry> = self.outputs.values().collect();
                entries.sort_by(|a, b| a.name.cmp(&b.name));
                for entry in entries {
                    rows.push(match &entry.wallpaper {
                        Some(wallpaper) => json!({
                            "output": entry.name,
                            "description": entry.description,
                            "source": wallpaper.source.path().display().to_string(),
                            "fit": wallpaper.fit.as_str(),
                            "kind": wallpaper.source.kind(),
                            "animated": wallpaper.source.is_animated(),
                            "playing": wallpaper.playing,
                        }),
                        None => json!({
                            "output": entry.name,
                            "description": entry.description,
                            "source": Value::Null,
                            "fit": Value::Null,
                            "kind": Value::Null,
                            "animated": false,
                            "playing": false,
                        }),
                    });
                }
                Ok(json!({ "outputs": rows }))
            }
            Request::Outputs => {
                let mut rows = Vec::new();
                let mut entries: Vec<&OutputEntry> = self.outputs.values().collect();
                entries.sort_by(|a, b| a.name.cmp(&b.name));
                for entry in entries {
                    let scale = entry.scale.max(1) as u32;
                    let (mode_w, mode_h) = entry.mode.unwrap_or((0, 0));
                    rows.push(json!({
                        "name": entry.name,
                        "description": entry.description,
                        "scale": entry.scale,
                        "physical_width": mode_w,
                        "physical_height": mode_h,
                        "logical_width": (mode_w.max(0) as u32) / scale,
                        "logical_height": (mode_h.max(0) as u32) / scale,
                        "buffer_width": entry.size.0,
                        "buffer_height": entry.size.1,
                        "configured": entry.configured,
                    }));
                }
                Ok(json!({ "outputs": rows }))
            }
            Request::Status => {
                let animating = self
                    .outputs
                    .values()
                    .filter(|entry| {
                        entry.wallpaper.as_ref().is_some_and(|wallpaper| {
                            wallpaper.source.is_animated() && wallpaper.playing
                        }) || entry
                            .wallpaper
                            .as_ref()
                            .is_some_and(|wallpaper| wallpaper.transition.is_some())
                    })
                    .count();
                Ok(json!({
                    "running": true,
                    "pid": std::process::id(),
                    "uptime_secs": self.started.elapsed().as_secs(),
                    "socket": self.socket,
                    "outputs": self.outputs.len(),
                    "configured": self.outputs.values().filter(|entry| entry.configured).count(),
                    "animating": animating,
                    "gpu": self.gpu.as_ref().map(Gpu::adapter_name).unwrap_or_else(|| "not initialised".to_string()),
                }))
            }
            Request::Pause { outputs } => self.set_playing(&outputs, false),
            Request::Resume { outputs } => self.set_playing(&outputs, true),
            Request::Next { playlist } => self.step_playlist(&playlist, 1),
            Request::Prev { playlist } => self.step_playlist(&playlist, -1),
            Request::Reload => {
                let config = Config::load(&self.config_path)?;
                self.config = config;
                self.apply_settings();
                let ids: Vec<u64> = self.outputs.keys().copied().collect();
                let mut applied = Vec::new();
                for id in ids {
                    let name = self
                        .outputs
                        .get(&id)
                        .map(|entry| entry.name.clone())
                        .unwrap_or_default();
                    if self
                        .outputs
                        .get(&id)
                        .is_some_and(|entry| entry.wallpaper.is_none())
                    {
                        if let Some(rule) = self.config.matching_rule(&name).cloned() {
                            let spec = WallpaperSpec {
                                source: rule.source,
                                fit: rule.fit.unwrap_or(self.default_fit),
                                fps: rule.fps.unwrap_or(self.default_fps),
                                once: rule.once,
                            };
                            let transition = rule.transition.unwrap_or(self.default_transition);
                            if let Err(err) = self.apply_spec(id, spec, transition, false) {
                                tracing::warn!("reload: {err:#}");
                            } else {
                                self.tick(id);
                                applied.push(name);
                            }
                        }
                    }
                }
                Ok(json!({ "reloaded": true, "applied": applied }))
            }
        }
    }

    fn set_playing(&mut self, outputs: &[String], play: bool) -> Result<Value> {
        let targets = self.resolve_targets(outputs)?;
        let mut names = Vec::new();
        for id in targets {
            if let Some(entry) = self.outputs.get_mut(&id) {
                if let Some(wallpaper) = entry.wallpaper.as_mut() {
                    wallpaper.playing = play;
                    if play {
                        wallpaper.next_at = Instant::now();
                    }
                    names.push(entry.name.clone());
                }
            }
        }
        for id in self.outputs.keys().copied().collect::<Vec<_>>() {
            self.tick(id);
        }
        Ok(json!({ "outputs": names, "playing": play }))
    }

    fn step_playlist(&mut self, name: &str, direction: i64) -> Result<Value> {
        let (index, item, fit, fps, source_name) = {
            let Some(state) = self.playlists.get_mut(name) else {
                let known = self
                    .playlists
                    .keys()
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ");
                bail!("unknown playlist {name}; available: {known}");
            };
            let len = state.config.items.len();
            if len == 0 {
                bail!("playlist {name} has no items");
            }
            state.index = if direction >= 0 {
                (state.index + 1) % len
            } else {
                (state.index + len - 1) % len
            };
            let item = state.config.items[state.index].clone();
            let fit = state.config.fit.unwrap_or(self.default_fit);
            let fps = state.config.fps.unwrap_or(self.default_fps).max(1);
            let source_name = item.display().to_string();
            (state.index, item, fit, fps, source_name)
        };

        let ids: Vec<u64> = self
            .outputs
            .values()
            .filter(|entry| entry.configured)
            .map(|entry| entry.id)
            .collect();
        if ids.is_empty() {
            bail!("no configured outputs");
        }

        let spec = WallpaperSpec {
            source: item,
            fit,
            fps,
            once: false,
        };
        let mut applied = Vec::new();
        for id in ids {
            match self.apply_spec(id, spec.clone(), self.default_transition, false) {
                Ok(()) => {
                    self.tick(id);
                    if let Some(entry) = self.outputs.get(&id) {
                        applied.push(entry.name.clone());
                    }
                }
                Err(err) => tracing::warn!("playlist {name}: {err:#}"),
            }
        }

        Ok(json!({
            "playlist": name,
            "index": index,
            "source": source_name,
            "applied": applied,
        }))
    }

    fn rotate(&mut self, name: &str) {
        if let Err(err) = self.step_playlist(name, 1) {
            tracing::warn!("playlist rotation failed: {err:#}");
        }
    }
}

impl Dispatch<WlRegistry, GlobalListContents> for App {
    fn event(
        state: &mut Self,
        registry: &WlRegistry,
        event: wl_registry::Event,
        _data: &GlobalListContents,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } => {
                if interface == "wl_output" {
                    let output = registry.bind::<WlOutput, (), App>(name, version.min(4), qh, ());
                    state.add_output(name, output);
                }
            }
            wl_registry::Event::GlobalRemove { name } => state.remove_output_by_global(name),
            _ => {}
        }
    }
}

impl Dispatch<WlCompositor, ()> for App {
    fn event(
        _state: &mut Self,
        _proxy: &WlCompositor,
        _event: wl_compositor::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WlSurface, ()> for App {
    fn event(
        _state: &mut Self,
        _proxy: &WlSurface,
        _event: wl_surface::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZwlrLayerShellV1, ()> for App {
    fn event(
        _state: &mut Self,
        _proxy: &ZwlrLayerShellV1,
        _event: wayland_protocols_wlr::layer_shell::v1::client::zwlr_layer_shell_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WlOutput, ()> for App {
    fn event(
        state: &mut Self,
        proxy: &WlOutput,
        event: wl_output::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        state.on_output_event(proxy, event);
    }
}

impl Dispatch<ZwlrLayerSurfaceV1, u64> for App {
    fn event(
        state: &mut Self,
        _proxy: &ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        data: &u64,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_layer_surface_v1::Event::Configure {
                serial,
                width,
                height,
            } => state.on_configure(*data, serial, width, height),
            zwlr_layer_surface_v1::Event::Closed => state.recreate_layer(*data),
            _ => {}
        }
    }
}

impl App {
    fn recreate_layer(&mut self, id: u64) {
        let Some(entry) = self.outputs.get_mut(&id) else {
            return;
        };
        entry.gpu = None;
        entry.wallpaper = None;
        entry.configured = false;
        entry.initialized = false;
        if let Some(layer) = entry.layer.take() {
            layer.destroy();
        }
        if let Some(surface) = entry.surface.take() {
            surface.destroy();
        }
        if let Err(err) = self.create_layer(id) {
            tracing::error!("cannot recreate layer surface: {err:#}");
        }
        self.schedule_animation();
    }
}

/// Destroy the device once, to exercise the recovery path.
///
/// The frame count comes from `LWP_FAULT_DEVICE_LOSS`, so the recovery can be
/// tested on a machine without a way to reset the GPU.
fn fault_check(fault: &mut Option<u32>, frames: &mut u32, gpu: &Gpu) {
    let Some(at) = *fault else {
        return;
    };
    *frames += 1;
    if *frames == at {
        *fault = None;
        tracing::warn!("destroying the GPU device on purpose");
        gpu.destroy();
    }
}

/// Present the frame the source produced in its last `advance`.
///
/// A dmabuf source hands over an imported surface instead of CPU pixels, so
/// the frame is installed directly in the render slot. Every other source
/// uploads its current frame as before.
fn apply_source_frame(
    source: &mut Source,
    surface: &mut OutputSurface,
    gpu: &Gpu,
    fit: Fit,
    cache_limit: usize,
) -> Result<()> {
    #[cfg(feature = "video-dmabuf")]
    if let Some(frame) = source.take_dmabuf_frame() {
        return surface.set_current_dmabuf(gpu, frame, fit, cache_limit);
    }
    let _ = cache_limit;
    surface.set_current(gpu, source.current(), fit);
    Ok(())
}

/// Replace the registered animation timer with one for the earliest deadline.
/// With no active animation the timer is removed, which restores a completely
/// idle event loop.
fn reschedule_timer(
    handle: &LoopHandle<'_, App>,
    key: &Rc<RefCell<Option<RegistrationToken>>>,
    app: &App,
) {
    if let Some(token) = key.borrow_mut().take() {
        handle.remove(token);
    }

    let Some(deadline) = app.next_deadline() else {
        return;
    };

    let key_for_timer = key.clone();
    match handle.insert_source(Timer::from_deadline(deadline), move |_, _, app| {
        app.tick_due();
        match app.next_deadline() {
            Some(deadline) => TimeoutAction::ToInstant(deadline),
            None => {
                *key_for_timer.borrow_mut() = None;
                TimeoutAction::Drop
            }
        }
    }) {
        Ok(token) => *key.borrow_mut() = Some(token),
        Err(err) => tracing::warn!("cannot schedule the animation timer: {err}"),
    }
}
