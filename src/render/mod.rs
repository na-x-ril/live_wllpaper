//! GPU renderer: one wgpu device, one surface per output.
//!
//! The CPU never resamples pixels. Fit, crop, tiling, and the crossfade are
//! uniform values consumed by a single fullscreen-triangle shader.

use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

#[cfg(feature = "video-dmabuf")]
use std::collections::HashMap;

#[cfg(feature = "video-dmabuf")]
use anyhow::anyhow;
use anyhow::{Context, Result, bail};
use bytemuck::{Pod, Zeroable};
use wayland_client::Connection;
use wayland_client::Proxy;
use wayland_client::protocol::wl_surface::WlSurface;
use wgpu::rwh::{
    DisplayHandle, HandleError, HasDisplayHandle, RawDisplayHandle, RawWindowHandle,
    WaylandDisplayHandle, WaylandWindowHandle,
};

use crate::cli::Fit;
use crate::source::fit;
#[cfg(feature = "video-dmabuf")]
use crate::source::video_dmabuf::DmabufFrame;
use crate::source::{FrameData, PixelFormat};
use crate::util::dims;
#[cfg(feature = "video-dmabuf")]
use crate::video_protocol::{FOURCC_GR88, FOURCC_R8};

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub struct Params {
    pub offset_a: [f32; 2],
    pub scale_a: [f32; 2],
    pub offset_b: [f32; 2],
    pub scale_b: [f32; 2],
    pub clamp_a: f32,
    pub clamp_b: f32,
    pub mix_amount: f32,
    pub format_a: f32,
    pub format_b: f32,
    pub _pad: [f32; 3],
}

/// Everything the shader needs to know about one texture slot.
#[derive(Clone, Copy)]
struct Layer {
    fit: Fit,
    size: (u32, u32),
    format: PixelFormat,
}

impl Params {
    fn new(a: Layer, b: Layer, output: (u32, u32), mix_amount: f32) -> Self {
        let a_uv = fit::compute(a.fit, a.size, output, None);
        let b_uv = fit::compute(b.fit, b.size, output, None);
        Self {
            offset_a: a_uv.offset,
            scale_a: a_uv.scale,
            offset_b: b_uv.offset,
            scale_b: b_uv.scale,
            clamp_a: a_uv.clamp_uv,
            clamp_b: b_uv.clamp_uv,
            mix_amount,
            format_a: format_flag(a.format),
            format_b: format_flag(b.format),
            _pad: [0.0; 3],
        }
    }
}

fn format_flag(format: PixelFormat) -> f32 {
    match format {
        PixelFormat::Rgba => 0.0,
        PixelFormat::Nv12 => 1.0,
    }
}

fn texture_format(format: PixelFormat) -> wgpu::TextureFormat {
    match format {
        PixelFormat::Rgba => wgpu::TextureFormat::Rgba8UnormSrgb,
        PixelFormat::Nv12 => wgpu::TextureFormat::R8Unorm,
    }
}

/// Decide whether a slot needs a fresh texture for an incoming frame.
///
/// An imported dmabuf texture is never written into. It is created without
/// `COPY_DST` and its memory belongs to the helper, so it is replaced
/// instead of reused, even when the size and the format match.
fn needs_fresh_texture(
    imported: bool,
    dims: (u32, u32),
    format: PixelFormat,
    current_dims: (u32, u32),
    current_format: PixelFormat,
) -> bool {
    imported || dims != current_dims || format != current_format
}

/// The interleaved NV12 chroma plane is one RG8 texel per 2x2 pixel block.
fn chroma_size(format: PixelFormat, width: u32, height: u32) -> (u32, u32) {
    match format {
        PixelFormat::Rgba => (1, 1),
        PixelFormat::Nv12 => {
            debug_assert!(dims::is_even(width), "NV12 needs an even width");
            debug_assert!(dims::is_even(height), "NV12 needs an even height");
            ((width / 2).max(1), (height / 2).max(1))
        }
    }
}

#[derive(Debug)]
struct WaylandDisplay(NonNull<c_void>);

// The display pointer is only used by wgpu from the render thread; wgpu stores
// it behind an Arc, so these impls mirror what the raw handle requires.
unsafe impl Send for WaylandDisplay {}
unsafe impl Sync for WaylandDisplay {}

impl HasDisplayHandle for WaylandDisplay {
    fn display_handle(&self) -> Result<DisplayHandle<'_>, HandleError> {
        let raw = RawDisplayHandle::Wayland(WaylandDisplayHandle::new(self.0));
        Ok(unsafe { DisplayHandle::borrow_raw(raw) })
    }
}

pub struct Gpu {
    instance: wgpu::Instance,
    adapter: wgpu::Adapter,
    pub device: wgpu::Device,
    pub queue: wgpu::Queue,
    bind_group_layout: wgpu::BindGroupLayout,
    pipeline_layout: wgpu::PipelineLayout,
    shader: wgpu::ShaderModule,
    sampler: wgpu::Sampler,
    sampler_clamp: wgpu::Sampler,
    adapter_name: String,
    dmabuf: bool,
    /// Set when the device is lost. Every resource that belongs to it died, so
    /// the surfaces have to be recreated.
    lost: Arc<AtomicBool>,
}

impl Gpu {
    pub fn new(conn: &Connection) -> Result<Self> {
        let display_ptr = conn.backend().display_ptr() as *mut c_void;
        let display = NonNull::new(display_ptr).context("Wayland display pointer is null")?;

        let mut descriptor =
            wgpu::InstanceDescriptor::new_with_display_handle(Box::new(WaylandDisplay(display)));
        descriptor.backends = wgpu::Backends::VULKAN | wgpu::Backends::GL;

        let instance = wgpu::Instance::new(descriptor);
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::LowPower,
            compatible_surface: None,
            force_fallback_adapter: false,
            apply_limit_buckets: false,
        }))
        .context("no GPU adapter found (Vulkan and GLES both failed)")?;

        let info = adapter.get_info();
        if matches!(info.device_type, wgpu::DeviceType::Cpu) {
            bail!(
                "refusing to run on a software rasterizer: {} ({:?})",
                info.name,
                info.backend
            );
        }
        tracing::info!(
            "GPU: {} ({:?}, {:?})",
            info.name,
            info.backend,
            info.device_type
        );

        // The dmabuf backend needs the Vulkan external-memory feature. GLES and
        // adapters without the extension keep the CPU upload path.
        let dmabuf = cfg!(feature = "video-dmabuf")
            && info.backend == wgpu::Backend::Vulkan
            && adapter
                .features()
                .contains(wgpu::Features::VULKAN_EXTERNAL_MEMORY_DMA_BUF);
        if cfg!(feature = "video-dmabuf") && !dmabuf {
            tracing::debug!(
                "dmabuf import unavailable on {} ({:?})",
                info.name,
                info.backend
            );
        }
        let required_features = if dmabuf {
            wgpu::Features::VULKAN_EXTERNAL_MEMORY_DMA_BUF
        } else {
            wgpu::Features::empty()
        };

        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("lwp"),
            required_features,
            required_limits: wgpu::Limits::default(),
            experimental_features: wgpu::ExperimentalFeatures::disabled(),
            memory_hints: wgpu::MemoryHints::MemoryUsage,
            trace: wgpu::Trace::Off,
        }))
        .context("cannot create GPU device")?;

        // A wallpaper daemon should survive a GPU error. The default handler
        // panics, which would take the whole session down for a mistake in a
        // single frame.
        let lost = Arc::new(AtomicBool::new(false));
        device.on_uncaptured_error(Arc::new(move |error| {
            tracing::error!("GPU error: {error}");
        }));
        let lost_flag = lost.clone();
        device.set_device_lost_callback(move |reason, message| {
            tracing::error!("the GPU device was lost: {reason:?} {message}");
            lost_flag.store(true, Ordering::Relaxed);
        });

        let bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("lwp-image"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 3,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 4,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 5,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 6,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
            ],
        });

        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("lwp-image"),
            bind_group_layouts: &[Some(&bind_group_layout)],
            immediate_size: 0,
        });

        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("lwp-image"),
            source: wgpu::ShaderSource::Wgsl(include_str!("image.wgsl").into()),
        });

        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("lwp-image"),
            address_mode_u: wgpu::AddressMode::Repeat,
            address_mode_v: wgpu::AddressMode::Repeat,
            address_mode_w: wgpu::AddressMode::Repeat,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::MipmapFilterMode::Nearest,
            ..Default::default()
        });
        // NV12 chroma lives in its own texture; clamping keeps sampling inside
        // the plane at the image edges instead of wrapping around.
        let sampler_clamp = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("lwp-image-clamp"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            address_mode_w: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::MipmapFilterMode::Nearest,
            ..Default::default()
        });

        Ok(Self {
            instance,
            adapter,
            device,
            queue,
            bind_group_layout,
            pipeline_layout,
            shader,
            sampler,
            sampler_clamp,
            adapter_name: format!("{} ({:?})", info.name, info.backend),
            dmabuf,
            lost,
        })
    }

    /// True when the device is lost and every resource that belongs to it
    /// died. The surfaces have to be recreated before the next frame.
    pub fn lost(&self) -> bool {
        self.lost.load(Ordering::Relaxed)
    }

    /// Destroy the device on purpose.
    ///
    /// This is how the recovery path is tested: a destroyed device reports
    /// itself as lost, exactly like a driver reset.
    pub fn destroy(&self) {
        self.device.destroy();
    }

    pub fn dmabuf_supported(&self) -> bool {
        self.dmabuf
    }

    fn create_pipeline(&self, format: wgpu::TextureFormat) -> wgpu::RenderPipeline {
        self.device
            .create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("lwp-image"),
                layout: Some(&self.pipeline_layout),
                vertex: wgpu::VertexState {
                    module: &self.shader,
                    entry_point: Some("vs_main"),
                    compilation_options: Default::default(),
                    buffers: &[],
                },
                primitive: wgpu::PrimitiveState::default(),
                depth_stencil: None,
                multisample: wgpu::MultisampleState::default(),
                fragment: Some(wgpu::FragmentState {
                    module: &self.shader,
                    entry_point: Some("fs_main"),
                    compilation_options: Default::default(),
                    targets: &[Some(wgpu::ColorTargetState {
                        format,
                        blend: Some(wgpu::BlendState::REPLACE),
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                }),
                multiview_mask: None,
                cache: None,
            })
    }

    pub fn adapter_name(&self) -> String {
        self.adapter_name.clone()
    }

    pub fn attach(
        &self,
        conn: &Connection,
        wl_surface: &WlSurface,
        width: u32,
        height: u32,
    ) -> Result<OutputSurface> {
        let display_ptr = conn.backend().display_ptr() as *mut c_void;
        let surface_ptr = wl_surface.id().as_ptr() as *mut c_void;

        let raw_display = RawDisplayHandle::Wayland(WaylandDisplayHandle::new(
            NonNull::new(display_ptr).context("Wayland display pointer is null")?,
        ));
        let raw_window = RawWindowHandle::Wayland(WaylandWindowHandle::new(
            NonNull::new(surface_ptr).context("wl_surface pointer is null")?,
        ));

        let surface: wgpu::Surface<'static> = unsafe {
            self.instance
                .create_surface_unsafe(wgpu::SurfaceTargetUnsafe::RawHandle {
                    raw_display_handle: Some(raw_display),
                    raw_window_handle: raw_window,
                })
        }
        .context("cannot create Vulkan surface for wl_surface")?;

        let caps = surface.get_capabilities(&self.adapter);
        if caps.formats.is_empty() {
            bail!("the GPU adapter does not support this Wayland surface");
        }

        let format = caps
            .formats
            .iter()
            .copied()
            .find(wgpu::TextureFormat::is_srgb)
            .unwrap_or(caps.formats[0]);

        let mut config = surface
            .get_default_config(&self.adapter, width, height)
            .context("unsupported surface size")?;
        config.format = format;
        config.present_mode = wgpu::PresentMode::Fifo;
        config.desired_maximum_frame_latency = 2;

        surface.configure(&self.device, &config);

        let pipeline = self.create_pipeline(format);
        let texture_a = self.create_texture(1, 1, wgpu::TextureFormat::Rgba8UnormSrgb);
        let texture_b = self.create_texture(1, 1, wgpu::TextureFormat::Rgba8UnormSrgb);
        let chroma_a = self.create_texture(1, 1, wgpu::TextureFormat::Rg8Unorm);
        let chroma_b = self.create_texture(1, 1, wgpu::TextureFormat::Rg8Unorm);
        let view_a = texture_a.create_view(&Default::default());
        let view_b = texture_b.create_view(&Default::default());
        let chroma_view_a = chroma_a.create_view(&Default::default());
        let chroma_view_b = chroma_b.create_view(&Default::default());

        let params = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("lwp-params"),
            size: std::mem::size_of::<Params>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        let bind_group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("lwp-image"),
            layout: &self.bind_group_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&view_a),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(&view_b),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::Sampler(&self.sampler),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: params.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 4,
                    resource: wgpu::BindingResource::Sampler(&self.sampler_clamp),
                },
                wgpu::BindGroupEntry {
                    binding: 5,
                    resource: wgpu::BindingResource::TextureView(&chroma_view_a),
                },
                wgpu::BindGroupEntry {
                    binding: 6,
                    resource: wgpu::BindingResource::TextureView(&chroma_view_b),
                },
            ],
        });

        Ok(OutputSurface {
            surface,
            config,
            pipeline,
            width,
            height,
            texture_a,
            texture_b,
            chroma_a,
            chroma_b,
            view_a,
            view_b,
            chroma_view_a,
            chroma_view_b,
            size_a: (1, 1),
            size_b: (1, 1),
            format_a: PixelFormat::Rgba,
            format_b: PixelFormat::Rgba,
            fit_a: Fit::Fill,
            fit_b: Fit::Fill,
            #[cfg(feature = "video-dmabuf")]
            dmabuf_a: None,
            #[cfg(feature = "video-dmabuf")]
            dmabuf_b: None,
            #[cfg(feature = "video-dmabuf")]
            dmabuf_cache: HashMap::new(),
            params,
            bind_group,
        })
    }

    fn create_texture(
        &self,
        width: u32,
        height: u32,
        format: wgpu::TextureFormat,
    ) -> wgpu::Texture {
        self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("lwp-source"),
            size: wgpu::Extent3d {
                width: width.max(1),
                height: height.max(1),
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        })
    }

    /// Import the NV12 layers of a dmabuf frame as `R8Unorm` and `Rg8Unorm`
    /// textures. The texture size is the visible frame size, not the padded
    /// VAAPI surface size, so padding rows are never sampled.
    #[cfg(feature = "video-dmabuf")]
    pub fn import_dmabuf(&self, frame: &DmabufFrame) -> Result<(wgpu::Texture, wgpu::Texture)> {
        if !self.dmabuf {
            bail!("dmabuf import is not enabled on this GPU");
        }
        if frame.width == 0
            || frame.height == 0
            || !dims::is_even(frame.width)
            || !dims::is_even(frame.height)
        {
            bail!("dmabuf frame has invalid visible dimensions");
        }

        let hal = unsafe { self.device.as_hal::<wgpu::hal::api::Vulkan>() }
            .context("the GPU device is not a Vulkan device")?;
        tracing::trace!(
            "import dmabuf frame {}: {}x{} visible, {}x{} surface",
            frame.id,
            frame.width,
            frame.height,
            frame.surface_width,
            frame.surface_height
        );

        let import = |layer: &crate::video_protocol::LayerMeta,
                      format: wgpu::TextureFormat,
                      width: u32,
                      height: u32,
                      label: &'static str|
         -> Result<wgpu::Texture> {
            if layer.planes.len() != 1 {
                bail!(
                    "{label} layer has {} planes, expected one",
                    layer.planes.len()
                );
            }
            let plane = &layer.planes[0];
            let index = plane.object as usize;
            let object = frame
                .objects
                .get(index)
                .with_context(|| format!("{label} layer references a missing object"))?;
            let source = frame
                .fds
                .get(index)
                .with_context(|| format!("{label} layer has no file descriptor"))?;
            let fd = nix::unistd::dup(source)
                .with_context(|| format!("cannot duplicate the {label} dmabuf fd"))?;

            let hal_desc = wgpu::hal::TextureDescriptor {
                label: Some(label),
                size: wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: wgpu::TextureUses::RESOURCE,
                memory_flags: wgpu::hal::MemoryFlags::empty(),
                view_formats: Vec::new(),
            };
            let hal_texture = unsafe {
                hal.texture_from_dmabuf_fd(
                    fd,
                    &hal_desc,
                    object.modifier,
                    u64::from(plane.pitch),
                    u64::from(plane.offset),
                )
            }
            .map_err(|err| anyhow!("cannot import the {label} dmabuf: {err:?}"))?;

            let descriptor = wgpu::TextureDescriptor {
                label: Some(label),
                size: hal_desc.size,
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            };
            Ok(unsafe {
                self.device
                    .create_texture_from_hal::<wgpu::hal::api::Vulkan>(
                        hal_texture,
                        &descriptor,
                        wgpu::TextureUses::UNINITIALIZED,
                    )
            })
        };

        let luma = frame
            .layers
            .iter()
            .find(|layer| layer.format == FOURCC_R8)
            .context("dmabuf frame has no R8 luma layer")?;
        let chroma = frame
            .layers
            .iter()
            .find(|layer| layer.format == FOURCC_GR88)
            .context("dmabuf frame has no GR88 chroma layer")?;

        let luma_texture = import(
            luma,
            wgpu::TextureFormat::R8Unorm,
            frame.width,
            frame.height,
            "lwp-dmabuf-luma",
        )?;
        let chroma_texture = import(
            chroma,
            wgpu::TextureFormat::Rg8Unorm,
            frame.width / 2,
            frame.height / 2,
            "lwp-dmabuf-chroma",
        )?;
        Ok((luma_texture, chroma_texture))
    }
}

pub struct OutputSurface {
    surface: wgpu::Surface<'static>,
    config: wgpu::SurfaceConfiguration,
    pipeline: wgpu::RenderPipeline,
    width: u32,
    height: u32,
    texture_a: wgpu::Texture,
    texture_b: wgpu::Texture,
    chroma_a: wgpu::Texture,
    chroma_b: wgpu::Texture,
    view_a: wgpu::TextureView,
    view_b: wgpu::TextureView,
    chroma_view_a: wgpu::TextureView,
    chroma_view_b: wgpu::TextureView,
    size_a: (u32, u32),
    size_b: (u32, u32),
    format_a: PixelFormat,
    format_b: PixelFormat,
    fit_a: Fit,
    fit_b: Fit,
    #[cfg(feature = "video-dmabuf")]
    dmabuf_a: Option<DmabufSlot>,
    #[cfg(feature = "video-dmabuf")]
    dmabuf_b: Option<DmabufSlot>,
    #[cfg(feature = "video-dmabuf")]
    dmabuf_cache: HashMap<u32, CachedDmabuf>,
    params: wgpu::Buffer,
    bind_group: wgpu::BindGroup,
}

#[cfg(feature = "video-dmabuf")]
struct DmabufSlot {
    id: u64,
    release: std::sync::mpsc::Sender<u64>,
}

/// One imported VAAPI surface, kept so the next frame that reuses the same
/// surface does not need another Vulkan import, texture allocation, or view.
#[cfg(feature = "video-dmabuf")]
struct CachedDmabuf {
    width: u32,
    height: u32,
    luma: wgpu::Texture,
    chroma: wgpu::Texture,
    luma_view: wgpu::TextureView,
    chroma_view: wgpu::TextureView,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Slot {
    A,
    B,
}

/// Result of one present attempt. The daemon uses this to tell a hidden output
/// from a busy one: a hidden wallpaper can stop decoding entirely, while a
/// busy or out-of-date surface retries shortly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DrawOutcome {
    Presented,
    Occluded,
    Timeout,
    Outdated,
}

impl OutputSurface {
    pub fn resize(&mut self, gpu: &Gpu, width: u32, height: u32) -> Result<()> {
        if width == self.width && height == self.height {
            return Ok(());
        }
        if width == 0 || height == 0 {
            bail!("cannot configure a zero-sized surface");
        }

        self.width = width;
        self.height = height;
        self.config.width = width;
        self.config.height = height;
        self.surface.configure(&gpu.device, &self.config);
        Ok(())
    }

    /// Upload a frame as the "current" image (texture A).
    ///
    /// The upload comes first so that `upload_into` still sees the slot as
    /// holding an imported texture and replaces it. A CPU frame must never
    /// be written into an imported texture.
    pub fn set_current(&mut self, gpu: &Gpu, frame: &FrameData, fit: Fit) {
        self.upload_into(gpu, Slot::A, frame, fit);
        #[cfg(feature = "video-dmabuf")]
        self.release_dmabuf(gpu, Slot::A);
    }

    /// Upload a frame as the incoming image for a crossfade (texture B).
    pub fn set_next(&mut self, gpu: &Gpu, frame: &FrameData, fit: Fit) {
        self.upload_into(gpu, Slot::B, frame, fit);
        #[cfg(feature = "video-dmabuf")]
        self.release_dmabuf(gpu, Slot::B);
    }

    /// Install an imported dmabuf frame as the current image. The previous
    /// dmabuf frame is released only after all work submitted so far is done.
    ///
    /// The helper recycles a fixed VAAPI surface pool, so several frames share
    /// the same surface id. With `cache_limit` above zero, the imported
    /// textures are kept per surface and reused instead of importing the same
    /// dmabuf again for every frame. The limit is the number of surfaces kept.
    #[cfg(feature = "video-dmabuf")]
    pub fn set_current_dmabuf(
        &mut self,
        gpu: &Gpu,
        frame: DmabufFrame,
        fit: Fit,
        cache_limit: usize,
    ) -> Result<()> {
        let key = frame.surface;
        let cached = if cache_limit > 0 {
            self.dmabuf_cache
                .get(&key)
                .filter(|entry| entry.width == frame.width && entry.height == frame.height)
                .map(|entry| {
                    (
                        entry.luma.clone(),
                        entry.chroma.clone(),
                        entry.luma_view.clone(),
                        entry.chroma_view.clone(),
                    )
                })
        } else {
            None
        };

        let (luma, chroma, luma_view, chroma_view) = match cached {
            Some((luma, chroma, luma_view, chroma_view)) => (luma, chroma, luma_view, chroma_view),
            None => {
                let (luma, chroma) = match gpu.import_dmabuf(&frame) {
                    Ok(textures) => textures,
                    Err(err) => {
                        // The frame never reached a texture slot. Release it now so the
                        // helper does not exhaust its in-flight surface budget.
                        let _ = frame.release.send(frame.id);
                        return Err(err);
                    }
                };
                let luma_view = luma.create_view(&Default::default());
                let chroma_view = chroma.create_view(&Default::default());
                if cache_limit > 0 {
                    if self.dmabuf_cache.len() >= cache_limit {
                        if let Some(oldest) = self.dmabuf_cache.keys().next().copied() {
                            self.dmabuf_cache.remove(&oldest);
                        }
                    }
                    self.dmabuf_cache.insert(
                        key,
                        CachedDmabuf {
                            width: frame.width,
                            height: frame.height,
                            luma: luma.clone(),
                            chroma: chroma.clone(),
                            luma_view: luma_view.clone(),
                            chroma_view: chroma_view.clone(),
                        },
                    );
                }
                (luma, chroma, luma_view, chroma_view)
            }
        };

        self.release_dmabuf(gpu, Slot::A);
        self.texture_a = luma;
        self.chroma_a = chroma;
        self.view_a = luma_view;
        self.chroma_view_a = chroma_view;
        self.size_a = (frame.width.max(1), frame.height.max(1));
        self.format_a = PixelFormat::Nv12;
        self.fit_a = fit;
        self.dmabuf_a = Some(DmabufSlot {
            id: frame.id,
            release: frame.release,
        });
        self.rebuild_bind_group(gpu);
        Ok(())
    }

    /// Drop the imported textures cached for the current dmabuf source.
    ///
    /// The cache is keyed by VAAPI surface id, and a new helper starts its own
    /// pool, so a new source must not reuse the old ids.
    pub fn clear_dmabuf_cache(&mut self) {
        #[cfg(feature = "video-dmabuf")]
        self.dmabuf_cache.clear();
    }

    /// Schedule a release for a dmabuf slot after the GPU finishes all work
    /// submitted so far. The helper then returns the surface to its VAAPI pool.
    #[cfg(feature = "video-dmabuf")]
    fn release_dmabuf(&mut self, gpu: &Gpu, slot: Slot) {
        let slot = match slot {
            Slot::A => self.dmabuf_a.take(),
            Slot::B => self.dmabuf_b.take(),
        };
        if let Some(slot) = slot {
            let release = slot.release;
            let id = slot.id;
            gpu.queue.on_submitted_work_done(move || {
                let _ = release.send(id);
            });
        }
    }

    /// True when the slot currently shows an imported dmabuf texture.
    ///
    /// An imported texture is backed by memory the helper owns, and it is
    /// created without `COPY_DST`. A CPU upload must therefore replace the
    /// texture instead of writing into it.
    #[cfg(feature = "video-dmabuf")]
    fn dmabuf_backed(&self, slot: Slot) -> bool {
        match slot {
            Slot::A => self.dmabuf_a.is_some(),
            Slot::B => self.dmabuf_b.is_some(),
        }
    }

    #[cfg(not(feature = "video-dmabuf"))]
    fn dmabuf_backed(&self, _slot: Slot) -> bool {
        false
    }

    fn upload_into(&mut self, gpu: &Gpu, slot: Slot, frame: &FrameData, fit: Fit) {
        let dims = (frame.width.max(1), frame.height.max(1));
        let chroma = chroma_size(frame.format, dims.0, dims.1);
        match slot {
            Slot::A => {
                if needs_fresh_texture(
                    self.dmabuf_backed(slot),
                    dims,
                    frame.format,
                    self.size_a,
                    self.format_a,
                ) {
                    self.texture_a =
                        gpu.create_texture(dims.0, dims.1, texture_format(frame.format));
                    self.chroma_a =
                        gpu.create_texture(chroma.0, chroma.1, wgpu::TextureFormat::Rg8Unorm);
                    self.view_a = self.texture_a.create_view(&Default::default());
                    self.chroma_view_a = self.chroma_a.create_view(&Default::default());
                    self.size_a = dims;
                    self.format_a = frame.format;
                    self.rebuild_bind_group(gpu);
                }
                self.upload(gpu, &self.texture_a, &self.chroma_a, frame);
                self.fit_a = fit;
            }
            Slot::B => {
                if needs_fresh_texture(
                    self.dmabuf_backed(slot),
                    dims,
                    frame.format,
                    self.size_b,
                    self.format_b,
                ) {
                    self.texture_b =
                        gpu.create_texture(dims.0, dims.1, texture_format(frame.format));
                    self.chroma_b =
                        gpu.create_texture(chroma.0, chroma.1, wgpu::TextureFormat::Rg8Unorm);
                    self.view_b = self.texture_b.create_view(&Default::default());
                    self.chroma_view_b = self.chroma_b.create_view(&Default::default());
                    self.size_b = dims;
                    self.format_b = frame.format;
                    self.rebuild_bind_group(gpu);
                }
                self.upload(gpu, &self.texture_b, &self.chroma_b, frame);
                self.fit_b = fit;
            }
        }
    }

    pub fn swap_textures(&mut self, gpu: &Gpu) {
        std::mem::swap(&mut self.texture_a, &mut self.texture_b);
        std::mem::swap(&mut self.chroma_a, &mut self.chroma_b);
        std::mem::swap(&mut self.view_a, &mut self.view_b);
        std::mem::swap(&mut self.chroma_view_a, &mut self.chroma_view_b);
        std::mem::swap(&mut self.size_a, &mut self.size_b);
        std::mem::swap(&mut self.format_a, &mut self.format_b);
        std::mem::swap(&mut self.fit_a, &mut self.fit_b);
        #[cfg(feature = "video-dmabuf")]
        {
            // The old current image is still sampled by the final crossfade
            // draw, so it is not released here. It is released when slot B is
            // replaced, or when the helper process exits with the source.
            std::mem::swap(&mut self.dmabuf_a, &mut self.dmabuf_b);
        }
        self.rebuild_bind_group(gpu);
    }

    pub fn draw(&mut self, gpu: &Gpu, mix_amount: f32) -> Result<DrawOutcome> {
        let params = Params::new(
            Layer {
                fit: self.fit_a,
                size: self.size_a,
                format: self.format_a,
            },
            Layer {
                fit: self.fit_b,
                size: self.size_b,
                format: self.format_b,
            },
            (self.width, self.height),
            mix_amount,
        );
        gpu.queue
            .write_buffer(&self.params, 0, bytemuck::bytes_of(&params));

        let frame = match self.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(frame) => frame,
            wgpu::CurrentSurfaceTexture::Suboptimal(frame) => frame,
            wgpu::CurrentSurfaceTexture::Timeout => {
                return Ok(DrawOutcome::Timeout);
            }
            wgpu::CurrentSurfaceTexture::Occluded => {
                return Ok(DrawOutcome::Occluded);
            }
            wgpu::CurrentSurfaceTexture::Outdated => {
                self.surface.configure(&gpu.device, &self.config);
                return Ok(DrawOutcome::Outdated);
            }
            wgpu::CurrentSurfaceTexture::Lost => {
                bail!("swapchain lost; surface must be recreated");
            }
            wgpu::CurrentSurfaceTexture::Validation => {
                bail!("swapchain validation error");
            }
        };

        let view = frame.texture.create_view(&Default::default());
        let mut encoder = gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("lwp-frame"),
            });

        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("lwp-frame"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });

            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(0, &self.bind_group, &[]);
            pass.draw(0..3, 0..1);
        }

        gpu.queue.submit(Some(encoder.finish()));
        gpu.queue.present(frame);
        Ok(DrawOutcome::Presented)
    }

    fn upload(
        &self,
        gpu: &Gpu,
        texture: &wgpu::Texture,
        chroma: &wgpu::Texture,
        frame: &FrameData,
    ) {
        let width = frame.width.max(1);
        let height = frame.height.max(1);
        match frame.format {
            PixelFormat::Rgba => {
                gpu.queue.write_texture(
                    wgpu::TexelCopyTextureInfo {
                        texture,
                        mip_level: 0,
                        origin: wgpu::Origin3d::ZERO,
                        aspect: wgpu::TextureAspect::All,
                    },
                    &frame.data,
                    wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(4 * width),
                        rows_per_image: Some(height),
                    },
                    wgpu::Extent3d {
                        width,
                        height,
                        depth_or_array_layers: 1,
                    },
                );
            }
            PixelFormat::Nv12 => {
                let luma_len = width as usize * height as usize;
                gpu.queue.write_texture(
                    wgpu::TexelCopyTextureInfo {
                        texture,
                        mip_level: 0,
                        origin: wgpu::Origin3d::ZERO,
                        aspect: wgpu::TextureAspect::All,
                    },
                    &frame.data[..luma_len],
                    wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(width),
                        rows_per_image: Some(height),
                    },
                    wgpu::Extent3d {
                        width,
                        height,
                        depth_or_array_layers: 1,
                    },
                );
                gpu.queue.write_texture(
                    wgpu::TexelCopyTextureInfo {
                        texture: chroma,
                        mip_level: 0,
                        origin: wgpu::Origin3d::ZERO,
                        aspect: wgpu::TextureAspect::All,
                    },
                    &frame.data[luma_len..],
                    wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(width),
                        rows_per_image: Some(height / 2),
                    },
                    wgpu::Extent3d {
                        width: width / 2,
                        height: height / 2,
                        depth_or_array_layers: 1,
                    },
                );
            }
        }
    }

    fn rebuild_bind_group(&mut self, gpu: &Gpu) {
        self.bind_group = gpu.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("lwp-image"),
            layout: &gpu.bind_group_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&self.view_a),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(&self.view_b),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::Sampler(&gpu.sampler),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: self.params.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 4,
                    resource: wgpu::BindingResource::Sampler(&gpu.sampler_clamp),
                },
                wgpu::BindGroupEntry {
                    binding: 5,
                    resource: wgpu::BindingResource::TextureView(&self.chroma_view_a),
                },
                wgpu::BindGroupEntry {
                    binding: 6,
                    resource: wgpu::BindingResource::TextureView(&self.chroma_view_b),
                },
            ],
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn params_match_the_shader_layout() {
        // image.wgsl declares 16 f32 fields with vec2 alignment.
        assert_eq!(std::mem::size_of::<Params>(), 64);
        assert_eq!(std::mem::offset_of!(Params, offset_a), 0);
        assert_eq!(std::mem::offset_of!(Params, offset_b), 16);
        assert_eq!(std::mem::offset_of!(Params, clamp_a), 32);
        assert_eq!(std::mem::offset_of!(Params, format_a), 44);
        assert_eq!(std::mem::offset_of!(Params, format_b), 48);
    }

    #[test]
    fn an_imported_texture_is_never_written_into() {
        let dims = (1920, 1080);
        // Same size and format, but the slot holds an imported texture.
        assert!(needs_fresh_texture(
            true,
            dims,
            PixelFormat::Nv12,
            dims,
            PixelFormat::Nv12
        ));
        // A plain CPU texture with the same size and format is reused.
        assert!(!needs_fresh_texture(
            false,
            dims,
            PixelFormat::Nv12,
            dims,
            PixelFormat::Nv12
        ));
        // A different size or format also forces a new texture.
        assert!(needs_fresh_texture(
            false,
            (1280, 720),
            PixelFormat::Nv12,
            dims,
            PixelFormat::Nv12
        ));
        assert!(needs_fresh_texture(
            false,
            dims,
            PixelFormat::Rgba,
            dims,
            PixelFormat::Nv12
        ));
    }
}
