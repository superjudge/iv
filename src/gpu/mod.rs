use std::future::Future;
use std::num::NonZeroU64;
use std::pin::pin;
use std::sync::{Arc, mpsc};
use std::task::{Context, Poll, Wake, Waker};

use bytemuck::{Pod, Zeroable};
use egui_wgpu::CallbackResources;
use fast_image_resize::images::{Image, ImageRef};
use fast_image_resize::{FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer};
use wgpu::util::DeviceExt as _;

use crate::decode::DecodedImage;
use crate::model::{EditParams, MIN_LEVELS_GAP, NormalizedTransform};

const DEFAULT_CROP_DIM_FACTOR: f32 = 0.35;

/// GPU uniform buffer matching the WGSL `PhotoUniforms` std140 layout (80 bytes).
#[repr(C)]
#[derive(Debug, Copy, Clone, PartialEq, Pod, Zeroable)]
pub struct PhotoUniforms {
    /// Source texture UV at frame center `(0.5, 0.5)`.
    pub origin: [f32; 2],
    /// Source texture UV delta per +1.0 change in frame `u`.
    pub col_u: [f32; 2],
    /// Source texture UV delta per +1.0 change in frame `v`.
    pub col_v: [f32; 2],
    /// Scale mapping normalized viewport UV `[0, 1]^2` to frame UV.
    pub vp_scale: [f32; 2],
    /// Offset mapping normalized viewport UV `[0, 1]^2` to frame UV.
    pub vp_offset: [f32; 2],
    /// Exposure compensation in EV stops applied in linear sRGB light.
    pub exposure_ev: f32,
    /// Non-zero in Edit mode to show the full rotated photo dimmed outside `crop_rect`.
    pub show_crop_context: u32,
    /// Active crop bounds `[center_u, center_v, half_w, half_h]` in frame UV space.
    pub crop_rect: [f32; 4],
    /// Non-zero when rendering into an sRGB render target that performs hardware linear-to-sRGB.
    pub output_is_srgb: u32,
    /// Brightness multiplier applied outside `crop_rect` when `show_crop_context != 0`.
    pub dim_factor: f32,
    /// Normalized sRGB input black level in `[0, 1 - 1/255]`.
    pub black_point: f32,
    /// Normalized sRGB input white level in `[black_point + 1/255, 1]`.
    pub white_point: f32,
}

impl PhotoUniforms {
    /// Builds `PhotoUniforms` from `tf` and viewport/zoom/pan parameters.
    ///
    /// `zoom = 1.0` fits the active frame inside `viewport_size` preserving aspect ratio;
    /// `pan` shifts the sampled frame center in normalized frame-UV units (positive moves image right/down).
    pub fn from_transform(
        tf: &NormalizedTransform,
        exposure_ev: f32,
        viewport_size: [f32; 2],
        src_size: [f32; 2],
        zoom: f32,
        pan: [f32; 2],
        show_crop_context: bool,
    ) -> Self {
        let vp_w = if viewport_size[0].is_finite() {
            viewport_size[0].max(1.0)
        } else {
            1.0
        };
        let vp_h = if viewport_size[1].is_finite() {
            viewport_size[1].max(1.0)
        } else {
            1.0
        };
        let vp_aspect = vp_w / vp_h;

        let src_w_u32 = if src_size[0].is_finite() {
            src_size[0].round().max(1.0) as u32
        } else {
            1
        };
        let src_h_u32 = if src_size[1].is_finite() {
            src_size[1].round().max(1.0) as u32
        } else {
            1
        };

        let safe_zoom = if zoom.is_finite() {
            zoom.max(1e-4)
        } else {
            1.0
        };
        let pan_x = if pan[0].is_finite() { pan[0] } else { 0.0 };
        let pan_y = if pan[1].is_finite() { pan[1] } else { 0.0 };
        let safe_ev = if exposure_ev.is_finite() {
            exposure_ev
        } else {
            0.0
        };

        let (origin, col_u, col_v, frame_aspect, crop_rect) = if !show_crop_context {
            let (out_w, out_h) = tf.output_size(src_w_u32, src_h_u32);
            let frame_aspect = (out_w.max(1) as f32) / (out_h.max(1) as f32);
            (
                tf.origin,
                tf.col_u,
                tf.col_v,
                frame_aspect,
                [0.5, 0.5, 0.5, 0.5],
            )
        } else {
            let rot_aspect = tf.rot_aspect.max(1e-6);
            let cos_t = tf.straighten_rad.cos();
            let sin_t = tf.straighten_rad.sin();
            let bb_w = (rot_aspect * cos_t.abs() + sin_t.abs()).max(1e-6);
            let bb_h = (rot_aspect * sin_t.abs() + cos_t.abs()).max(1e-6);
            let frame_aspect = bb_w / bb_h;

            // Reuse NormalizedTransform's rotate_90 + straighten inverse matrix for full uncropped frame.
            let full_tf = NormalizedTransform::from_edit(
                src_w_u32,
                src_h_u32,
                &EditParams {
                    rotate_90: tf.rotate_90,
                    straighten_deg: tf.straighten_rad.to_degrees(),
                    ..Default::default()
                },
            );
            let scale_u = bb_w / rot_aspect;
            let scale_v = bb_h;
            let col_u = [full_tf.col_u[0] * scale_u, full_tf.col_u[1] * scale_u];
            let col_v = [full_tf.col_v[0] * scale_v, full_tf.col_v[1] * scale_v];

            let dx = (tf.crop.cx - 0.5) * rot_aspect;
            let dy = tf.crop.cy - 0.5;
            let crop_sx = cos_t * dx + sin_t * dy;
            let crop_sy = -sin_t * dx + cos_t * dy;

            let crop_rect = [
                0.5 + crop_sx / bb_w,
                0.5 + crop_sy / bb_h,
                0.5 * tf.crop.w.abs() * rot_aspect / bb_w,
                0.5 * tf.crop.h.abs() / bb_h,
            ];
            (full_tf.origin, col_u, col_v, frame_aspect, crop_rect)
        };

        let (fit_w, fit_h) = if vp_aspect >= frame_aspect {
            (frame_aspect / vp_aspect, 1.0)
        } else {
            (1.0, vp_aspect / frame_aspect)
        };
        let vp_scale = [1.0 / (fit_w * safe_zoom), 1.0 / (fit_h * safe_zoom)];
        let vp_offset = [
            0.5 - 0.5 * vp_scale[0] - pan_x,
            0.5 - 0.5 * vp_scale[1] - pan_y,
        ];

        Self {
            origin,
            col_u,
            col_v,
            vp_scale,
            vp_offset,
            exposure_ev: safe_ev,
            show_crop_context: u32::from(show_crop_context),
            crop_rect,
            output_is_srgb: 0,
            dim_factor: DEFAULT_CROP_DIM_FACTOR,
            black_point: 0.0,
            white_point: 1.0,
        }
    }

    /// Applies sanitized sRGB input levels `(black_point, white_point)` to these uniforms.
    pub fn with_levels(mut self, black_point: f32, white_point: f32) -> Self {
        let bp = if black_point.is_finite() {
            black_point.clamp(0.0, 1.0 - MIN_LEVELS_GAP)
        } else {
            0.0
        };
        let wp = if white_point.is_finite() {
            white_point.clamp(bp + MIN_LEVELS_GAP, 1.0)
        } else {
            1.0
        };
        self.black_point = bp;
        self.white_point = wp;
        self
    }
}

pub(crate) fn fit_dimensions_to_max(width: u32, height: u32, max_dim: u32) -> Option<(u32, u32)> {
    if width == 0 || height == 0 || max_dim == 0 {
        return None;
    }
    if width.max(height) <= max_dim {
        return Some((width, height));
    }
    if width >= height {
        let dst_h = ((f64::from(height) * f64::from(max_dim)) / f64::from(width))
            .round()
            .clamp(1.0, f64::from(max_dim)) as u32;
        Some((max_dim, dst_h))
    } else {
        let dst_w = ((f64::from(width) * f64::from(max_dim)) / f64::from(height))
            .round()
            .clamp(1.0, f64::from(max_dim)) as u32;
        Some((dst_w, max_dim))
    }
}

struct CachedPhotoTexture {
    photo_key: String,
    generation: u64,
    source_width: u32,
    source_height: u32,
    max_dim: u32,
    texture: wgpu::Texture,
    bind_group: wgpu::BindGroup,
}

/// Shared `wgpu` pipeline, uniform buffer, and single-photo GPU texture cache for `egui_wgpu`.
pub struct PhotoRenderResources {
    pipeline: wgpu::RenderPipeline,
    uniform_buffer: wgpu::Buffer,
    uniform_bind_group: wgpu::BindGroup,
    texture_bind_group_layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    target_is_srgb: bool,
    cached_texture: Option<CachedPhotoTexture>,
    upload_count: u64,
}

impl PhotoRenderResources {
    /// Creates the `photo.wgsl` render pipeline and uniform/sampler resources for `target_format`.
    pub fn new(device: &wgpu::Device, target_format: wgpu::TextureFormat) -> Self {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("iv_photo_shader"),
            source: wgpu::ShaderSource::Wgsl(include_str!("photo.wgsl").into()),
        });

        let uniform_buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("iv_photo_uniform_buffer"),
            contents: bytemuck::bytes_of(&PhotoUniforms::zeroed()),
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        });

        let uniform_bind_group_layout =
            device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("iv_photo_uniform_bgl"),
                entries: &[wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: NonZeroU64::new(
                            std::mem::size_of::<PhotoUniforms>() as u64
                        ),
                    },
                    count: None,
                }],
            });

        let uniform_bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("iv_photo_uniform_bg"),
            layout: &uniform_bind_group_layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: uniform_buffer.as_entire_binding(),
            }],
        });

        let texture_bind_group_layout =
            device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("iv_photo_texture_bgl"),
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
                        ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                        count: None,
                    },
                ],
            });

        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("iv_photo_sampler"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            address_mode_w: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });

        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("iv_photo_pipeline_layout"),
            bind_group_layouts: &[
                Some(&uniform_bind_group_layout),
                Some(&texture_bind_group_layout),
            ],
            immediate_size: 0,
        });

        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("iv_photo_pipeline"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                buffers: &[],
            },
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleList,
                strip_index_format: None,
                front_face: wgpu::FrontFace::Ccw,
                cull_mode: None,
                unclipped_depth: false,
                polygon_mode: wgpu::PolygonMode::Fill,
                conservative: false,
            },
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_main"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format: target_format,
                    blend: Some(wgpu::BlendState::ALPHA_BLENDING),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            multiview_mask: None,
            cache: None,
        });

        Self {
            pipeline,
            uniform_buffer,
            uniform_bind_group,
            texture_bind_group_layout,
            sampler,
            target_is_srgb: target_format.is_srgb(),
            cached_texture: None,
            upload_count: 0,
        }
    }

    /// Updates uniforms and uploads `image` only when `(photo_key, generation)` changes.
    pub fn prepare_photo(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        photo_key: &str,
        generation: u64,
        image: Option<&DecodedImage>,
        uniforms: PhotoUniforms,
    ) -> bool {
        let max_dim = device.limits().max_texture_dimension_2d;
        self.prepare_photo_with_max_dim(
            device, queue, photo_key, generation, image, uniforms, max_dim,
        )
    }

    /// Updates uniforms and uploads `image`, proportionally downscaling when exceeding `max_dim`.
    #[allow(clippy::too_many_arguments)]
    pub fn prepare_photo_with_max_dim(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        photo_key: &str,
        generation: u64,
        image: Option<&DecodedImage>,
        mut uniforms: PhotoUniforms,
        max_dim: u32,
    ) -> bool {
        uniforms.output_is_srgb = u32::from(self.target_is_srgb);
        queue.write_buffer(&self.uniform_buffer, 0, bytemuck::bytes_of(&uniforms));

        let effective_max = max_dim.min(device.limits().max_texture_dimension_2d);
        if effective_max == 0 {
            return false;
        }

        let cache_hit = self.cached_texture.as_ref().is_some_and(|cached| {
            cached.photo_key == photo_key
                && cached.generation == generation
                && cached.max_dim == effective_max
                && image.is_none_or(|img| {
                    cached.source_width == img.width && cached.source_height == img.height
                })
        });
        if cache_hit {
            return true;
        }

        let Some(img) = image else {
            return false;
        };
        let Some((dst_w, dst_h)) = fit_dimensions_to_max(img.width, img.height, effective_max)
        else {
            return false;
        };
        let Some(expected_bytes) = usize::try_from(img.width)
            .ok()
            .and_then(|w| {
                usize::try_from(img.height)
                    .ok()
                    .and_then(|h| w.checked_mul(h))
            })
            .and_then(|px| px.checked_mul(4))
        else {
            return false;
        };
        if img.rgba.len() < expected_bytes {
            return false;
        }

        let downscaled_buf;
        let upload_rgba: &[u8] = if (dst_w, dst_h) == (img.width, img.height) {
            &img.rgba[..expected_bytes]
        } else {
            let Ok(src_view) = ImageRef::new(
                img.width,
                img.height,
                &img.rgba[..expected_bytes],
                PixelType::U8x4,
            ) else {
                return false;
            };
            let mut dst_view = Image::new(dst_w, dst_h, PixelType::U8x4);
            let mut resizer = Resizer::new();
            let options =
                ResizeOptions::new().resize_alg(ResizeAlg::Convolution(FilterType::Bilinear));
            if resizer.resize(&src_view, &mut dst_view, &options).is_err() {
                return false;
            }
            downscaled_buf = dst_view.into_vec();
            &downscaled_buf
        };

        let size = wgpu::Extent3d {
            width: dst_w,
            height: dst_h,
            depth_or_array_layers: 1,
        };
        // Upload raw sRGB bytes into Rgba8Unorm so textureSampleLevel performs raw byte-space
        // bilinear filtering matching CPU export, followed by explicit WGSL IEC 61966-2-1 math.
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("iv_photo_source_texture"),
            size,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });

        queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            upload_rgba,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(4 * dst_w),
                rows_per_image: Some(dst_h),
            },
            size,
        );

        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("iv_photo_texture_bg"),
            layout: &self.texture_bind_group_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(&self.sampler),
                },
            ],
        });

        if let Some(old) = self.cached_texture.replace(CachedPhotoTexture {
            photo_key: photo_key.to_string(),
            generation,
            source_width: img.width,
            source_height: img.height,
            max_dim: effective_max,
            texture,
            bind_group,
        }) {
            old.texture.destroy();
        }
        self.upload_count += 1;
        true
    }

    /// Returns the total number of GPU texture uploads performed so far.
    pub fn texture_upload_count(&self) -> u64 {
        self.upload_count
    }

    /// Returns `true` if the cached GPU texture matches `(photo_key, generation)`.
    pub fn has_texture(&self, photo_key: &str, generation: u64) -> bool {
        self.cached_texture
            .as_ref()
            .is_some_and(|c| c.photo_key == photo_key && c.generation == generation)
    }

    /// Records the full-screen photo shader draw into `render_pass` if `photo_key/generation` is cached.
    pub fn paint_photo(
        &self,
        render_pass: &mut wgpu::RenderPass<'_>,
        photo_key: &str,
        generation: u64,
    ) {
        let Some(cached) = self.cached_texture.as_ref() else {
            return;
        };
        if cached.photo_key != photo_key || cached.generation != generation {
            return;
        }
        render_pass.set_pipeline(&self.pipeline);
        render_pass.set_bind_group(0, &self.uniform_bind_group, &[]);
        render_pass.set_bind_group(1, &cached.bind_group, &[]);
        render_pass.draw(0..3, 0..1);
    }
}

/// `egui_wgpu` paint callback rendering the active photo via `photo.wgsl`.
#[derive(Clone)]
pub struct PhotoViewportCallback {
    pub photo_key: String,
    pub generation: u64,
    pub image: Option<Arc<DecodedImage>>,
    pub uniforms: PhotoUniforms,
}

impl egui_wgpu::CallbackTrait for PhotoViewportCallback {
    fn prepare(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        _screen_descriptor: &egui_wgpu::ScreenDescriptor,
        _egui_encoder: &mut wgpu::CommandEncoder,
        callback_resources: &mut CallbackResources,
    ) -> Vec<wgpu::CommandBuffer> {
        if let Some(resources) = callback_resources.get_mut::<PhotoRenderResources>() {
            resources.prepare_photo(
                device,
                queue,
                &self.photo_key,
                self.generation,
                self.image.as_deref(),
                self.uniforms,
            );
        }
        Vec::new()
    }

    fn paint(
        &self,
        _info: egui::PaintCallbackInfo,
        render_pass: &mut wgpu::RenderPass<'static>,
        callback_resources: &CallbackResources,
    ) {
        if let Some(resources) = callback_resources.get::<PhotoRenderResources>() {
            resources.paint_photo(render_pass, &self.photo_key, self.generation);
        }
    }
}

struct ThreadWaker(std::thread::Thread);

impl Wake for ThreadWaker {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.unpark();
    }
}

fn block_on<F: Future>(fut: F) -> F::Output {
    let waker = Waker::from(Arc::new(ThreadWaker(std::thread::current())));
    let mut cx = Context::from_waker(&waker);
    let mut fut = pin!(fut);
    loop {
        match fut.as_mut().poll(&mut cx) {
            Poll::Ready(out) => return out,
            Poll::Pending => std::thread::park(),
        }
    }
}

fn acquire_headless_device() -> Option<(wgpu::Device, wgpu::Queue)> {
    if wgpu::Instance::enabled_backend_features().is_empty() {
        return None;
    }

    let instance = wgpu::Instance::default();
    let adapter = block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
        power_preference: wgpu::PowerPreference::default(),
        force_fallback_adapter: false,
        compatible_surface: None,
        apply_limit_buckets: false,
    }))
    .ok()
    .or_else(|| {
        block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::default(),
            force_fallback_adapter: true,
            compatible_surface: None,
            apply_limit_buckets: false,
        }))
        .ok()
    })?;

    block_on(adapter.request_device(&wgpu::DeviceDescriptor::default())).ok()
}

fn readback_rgba_texture(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    target: &wgpu::Texture,
    width: u32,
    height: u32,
    mut encoder: wgpu::CommandEncoder,
) -> Option<Vec<u8>> {
    let unpadded_bytes_per_row = width * 4;
    let align = wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
    let padded_bytes_per_row = unpadded_bytes_per_row.div_ceil(align) * align;
    let buffer_size = u64::from(padded_bytes_per_row) * u64::from(height);

    let staging = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("iv_offscreen_readback"),
        size: buffer_size,
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });

    encoder.copy_texture_to_buffer(
        wgpu::TexelCopyTextureInfo {
            texture: target,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        wgpu::TexelCopyBufferInfo {
            buffer: &staging,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(padded_bytes_per_row),
                rows_per_image: Some(height),
            },
        },
        wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
    );

    queue.submit([encoder.finish()]);

    let (tx, rx) = mpsc::channel();
    staging
        .slice(..)
        .map_async(wgpu::MapMode::Read, move |res| {
            let _ = tx.send(res);
        });
    device.poll(wgpu::PollType::wait_indefinitely()).ok()?;
    rx.recv().ok()?.ok()?;

    let mapped = staging.slice(..).get_mapped_range().ok()?;
    let mut rgba = Vec::with_capacity(width as usize * height as usize * 4);
    for row in 0..height as usize {
        let start = row * padded_bytes_per_row as usize;
        let end = start + unpadded_bytes_per_row as usize;
        rgba.extend_from_slice(&mapped[start..end]);
    }
    drop(mapped);
    staging.unmap();
    Some(rgba)
}

/// Renders `src` through the `photo.wgsl` pipeline to an offscreen `Rgba8Unorm` texture for parity tests.
///
/// Returns `None` only when no `wgpu` hardware or software adapter is available on the host.
pub fn render_offscreen_for_test(src: &DecodedImage, edit: &EditParams) -> Option<DecodedImage> {
    let (device, queue) = acquire_headless_device()?;

    let expected_len = src.width as usize * src.height as usize * 4;
    if src.width == 0 || src.height == 0 || src.rgba.len() < expected_len {
        return Some(DecodedImage {
            width: 0,
            height: 0,
            rgba: Vec::new(),
        });
    }

    let tf = NormalizedTransform::from_edit(src.width, src.height, edit);
    let (out_w, out_h) = tf.output_size(src.width, src.height);
    if out_w == 0 || out_h == 0 {
        return Some(DecodedImage {
            width: 0,
            height: 0,
            rgba: Vec::new(),
        });
    }

    let mut resources = PhotoRenderResources::new(&device, wgpu::TextureFormat::Rgba8Unorm);
    let uniforms = PhotoUniforms::from_transform(
        &tf,
        edit.exposure_ev,
        [out_w as f32, out_h as f32],
        [src.width as f32, src.height as f32],
        1.0,
        [0.0, 0.0],
        false,
    )
    .with_levels(edit.black_point, edit.white_point);
    if !resources.prepare_photo(&device, &queue, "offscreen-test", 1, Some(src), uniforms) {
        return None;
    }

    let target = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("iv_offscreen_target"),
        size: wgpu::Extent3d {
            width: out_w,
            height: out_h,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let target_view = target.create_view(&wgpu::TextureViewDescriptor::default());

    let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
        label: Some("iv_offscreen_encoder"),
    });
    {
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("iv_offscreen_pass"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &target_view,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                    store: wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
            multiview_mask: None,
        });
        resources.paint_photo(&mut pass, "offscreen-test", 1);
    }

    let rgba = readback_rgba_texture(&device, &queue, &target, out_w, out_h, encoder)?;
    Some(DecodedImage {
        width: out_w,
        height: out_h,
        rgba,
    })
}

#[cfg(test)]
mod tests {
    use super::fit_dimensions_to_max;

    // CR-0001 INV-10, EDGE-19
    #[test]
    fn fit_dimensions_to_max_preserves_within_bound_and_clamps_short_edge() {
        assert_eq!(fit_dimensions_to_max(0, 100, 4096), None);
        assert_eq!(fit_dimensions_to_max(100, 0, 4096), None);
        assert_eq!(fit_dimensions_to_max(100, 100, 0), None);
        assert_eq!(fit_dimensions_to_max(4000, 3000, 4096), Some((4000, 3000)));
        assert_eq!(fit_dimensions_to_max(10000, 3, 4096), Some((4096, 1)));
        assert_eq!(fit_dimensions_to_max(3, 10000, 4096), Some((1, 4096)));
        assert_eq!(fit_dimensions_to_max(128, 96, 64), Some((64, 48)));
    }
}
