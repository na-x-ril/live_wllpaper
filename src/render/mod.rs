//! GPU renderer: one wgpu device, one surface per output.
//!
//! The CPU never resamples pixels. Fit, crop, tiling, and the crossfade are
//! uniform values consumed by a single fullscreen-triangle shader.

use std::ffi::c_void;
use std::ptr::NonNull;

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
use crate::source::{FrameData, PixelFormat};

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

/// The interleaved NV12 chroma plane is one RG8 texel per 2x2 pixel block.
fn chroma_size(format: PixelFormat, width: u32, height: u32) -> (u32, u32) {
    match format {
        PixelFormat::Rgba => (1, 1),
        PixelFormat::Nv12 => {
            debug_assert_eq!(width % 2, 0, "NV12 needs an even width");
            debug_assert_eq!(height % 2, 0, "NV12 needs an even height");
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

        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("lwp"),
            required_features: wgpu::Features::empty(),
            required_limits: wgpu::Limits::default(),
            experimental_features: wgpu::ExperimentalFeatures::disabled(),
            memory_hints: wgpu::MemoryHints::Performance,
            trace: wgpu::Trace::Off,
        }))
        .context("cannot create GPU device")?;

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
        })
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
    params: wgpu::Buffer,
    bind_group: wgpu::BindGroup,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Slot {
    A,
    B,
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
    pub fn set_current(&mut self, gpu: &Gpu, frame: &FrameData, fit: Fit) {
        self.upload_into(gpu, Slot::A, frame, fit);
    }

    /// Upload a frame as the incoming image for a crossfade (texture B).
    pub fn set_next(&mut self, gpu: &Gpu, frame: &FrameData, fit: Fit) {
        self.upload_into(gpu, Slot::B, frame, fit);
    }

    fn upload_into(&mut self, gpu: &Gpu, slot: Slot, frame: &FrameData, fit: Fit) {
        let dims = (frame.width.max(1), frame.height.max(1));
        let chroma = chroma_size(frame.format, dims.0, dims.1);
        match slot {
            Slot::A => {
                if dims != self.size_a || frame.format != self.format_a {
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
                if dims != self.size_b || frame.format != self.format_b {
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
        self.rebuild_bind_group(gpu);
    }

    pub fn draw(&mut self, gpu: &Gpu, mix_amount: f32) -> Result<bool> {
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
            wgpu::CurrentSurfaceTexture::Timeout | wgpu::CurrentSurfaceTexture::Occluded => {
                return Ok(false);
            }
            wgpu::CurrentSurfaceTexture::Outdated => {
                self.surface.configure(&gpu.device, &self.config);
                return Ok(false);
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
        Ok(true)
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
}
