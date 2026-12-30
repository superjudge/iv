use std::sync::Arc;

use iv::decode::DecodedImage;
use iv::export::render_to_rgba;
use iv::gpu::{
    PhotoRenderResources, PhotoUniforms, PhotoViewportCallback, render_offscreen_for_test,
};
use iv::model::{AspectPreset, CropRect, EditParams, NormalizedTransform, apply_aspect_preset};

fn build_synthetic_image(width: u32, height: u32) -> DecodedImage {
    let mut rgba = vec![0u8; width as usize * height as usize * 4];
    for y in 0..height {
        for x in 0..width {
            let checker = ((x / 8) + (y / 8)) % 2 == 0;
            let grad_x = ((x * 255) / (width - 1).max(1)) as u8;
            let grad_y = ((y * 255) / (height - 1).max(1)) as u8;
            let r = if checker {
                grad_x.saturating_add(40)
            } else {
                grad_x / 2
            };
            let g = if checker {
                grad_y / 2
            } else {
                grad_y.saturating_add(35)
            };
            let b = ((grad_x as u16 + grad_y as u16) / 2) as u8;
            let idx = (y as usize * width as usize + x as usize) * 4;
            rgba[idx] = r;
            rgba[idx + 1] = g;
            rgba[idx + 2] = b;
            rgba[idx + 3] = 255;
        }
    }
    DecodedImage {
        width,
        height,
        rgba,
    }
}

fn eval_uniform_source_uv(uniforms: &PhotoUniforms, vp_u: f32, vp_v: f32) -> [f32; 2] {
    let fu = uniforms.vp_scale[0] * vp_u + uniforms.vp_offset[0];
    let fv = uniforms.vp_scale[1] * vp_v + uniforms.vp_offset[1];
    let ou = fu - 0.5;
    let ov = fv - 0.5;
    [
        uniforms.origin[0] + uniforms.col_u[0] * ou + uniforms.col_v[0] * ov,
        uniforms.origin[1] + uniforms.col_u[1] * ou + uniforms.col_v[1] * ov,
    ]
}

fn acquire_test_device() -> Option<(wgpu::Device, wgpu::Queue)> {
    if wgpu::Instance::enabled_backend_features().is_empty() {
        return None;
    }
    let instance = wgpu::Instance::default();
    let adapter = poll_future(instance.request_adapter(&wgpu::RequestAdapterOptions {
        power_preference: wgpu::PowerPreference::default(),
        force_fallback_adapter: false,
        compatible_surface: None,
        apply_limit_buckets: false,
    }))
    .ok()
    .or_else(|| {
        poll_future(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::default(),
            force_fallback_adapter: true,
            compatible_surface: None,
            apply_limit_buckets: false,
        }))
        .ok()
    })?;

    poll_future(adapter.request_device(&wgpu::DeviceDescriptor::default())).ok()
}

fn readback_texture(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    texture: &wgpu::Texture,
    width: u32,
    height: u32,
) -> Vec<u8> {
    let unpadded_bytes_per_row = width * 4;
    let align = wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
    let padded_bytes_per_row = unpadded_bytes_per_row.div_ceil(align) * align;
    let buffer_size = u64::from(padded_bytes_per_row) * u64::from(height);

    let staging = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("test_readback"),
        size: buffer_size,
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });

    let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
    encoder.copy_texture_to_buffer(
        wgpu::TexelCopyTextureInfo {
            texture,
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

    let (tx, rx) = std::sync::mpsc::channel();
    staging
        .slice(..)
        .map_async(wgpu::MapMode::Read, move |res| {
            let _ = tx.send(res);
        });
    device
        .poll(wgpu::PollType::wait_indefinitely())
        .expect("device poll failed");
    rx.recv().unwrap().unwrap();

    let mapped = staging.slice(..).get_mapped_range().unwrap();
    let mut out = Vec::with_capacity(width as usize * height as usize * 4);
    for row in 0..height as usize {
        let start = row * padded_bytes_per_row as usize;
        out.extend_from_slice(&mapped[start..start + unpadded_bytes_per_row as usize]);
    }
    drop(mapped);
    staging.unmap();
    out
}

fn poll_future<F: std::future::Future>(fut: F) -> F::Output {
    struct ThreadWaker(std::thread::Thread);
    impl std::task::Wake for ThreadWaker {
        fn wake(self: std::sync::Arc<Self>) {
            self.0.unpark();
        }
        fn wake_by_ref(self: &std::sync::Arc<Self>) {
            self.0.unpark();
        }
    }

    let waker = std::task::Waker::from(std::sync::Arc::new(ThreadWaker(std::thread::current())));
    let mut cx = std::task::Context::from_waker(&waker);
    let mut fut = std::pin::pin!(fut);
    loop {
        match fut.as_mut().poll(&mut cx) {
            std::task::Poll::Ready(out) => return out,
            std::task::Poll::Pending => std::thread::park(),
        }
    }
}

#[test]
fn wgsl_shader_compiles_and_validates_with_naga() {
    assert_eq!(std::mem::size_of::<PhotoUniforms>() % 16, 0);

    let wgsl_source = include_str!("../src/gpu/photo.wgsl");
    let module = naga::front::wgsl::parse_str(wgsl_source).expect("photo.wgsl should parse");

    let mut validator = naga::valid::Validator::new(
        naga::valid::ValidationFlags::all(),
        naga::valid::Capabilities::empty(),
    );
    validator
        .validate(&module)
        .expect("photo.wgsl should pass naga validation");

    assert!(
        module
            .entry_points
            .iter()
            .any(|ep| ep.name == "vs_main" && ep.stage == naga::ShaderStage::Vertex),
        "missing vertex entry point vs_main"
    );
    assert!(
        module
            .entry_points
            .iter()
            .any(|ep| ep.name == "fs_main" && ep.stage == naga::ShaderStage::Fragment),
        "missing fragment entry point fs_main"
    );

    let mut layouter = naga::proc::Layouter::default();
    layouter
        .update(module.to_ctx())
        .expect("naga layouter should compute WGSL std140 layouts");

    let (uniform_ty_handle, uniform_ty) = module
        .types
        .iter()
        .find(|(_, ty)| ty.name.as_deref() == Some("PhotoUniforms"))
        .expect("PhotoUniforms struct must exist in photo.wgsl");

    let layout = &layouter[uniform_ty_handle];
    assert_eq!(
        layout.size as usize,
        std::mem::size_of::<PhotoUniforms>(),
        "WGSL PhotoUniforms size must match Rust PhotoUniforms size"
    );

    let naga::TypeInner::Struct { members, .. } = &uniform_ty.inner else {
        panic!("PhotoUniforms must be a WGSL struct");
    };

    let member_offset = |name: &str| -> usize {
        members
            .iter()
            .find(|m| m.name.as_deref() == Some(name))
            .unwrap_or_else(|| panic!("missing WGSL PhotoUniforms member {name}"))
            .offset as usize
    };

    assert_eq!(
        member_offset("origin"),
        std::mem::offset_of!(PhotoUniforms, origin)
    );
    assert_eq!(
        member_offset("col_u"),
        std::mem::offset_of!(PhotoUniforms, col_u)
    );
    assert_eq!(
        member_offset("col_v"),
        std::mem::offset_of!(PhotoUniforms, col_v)
    );
    assert_eq!(
        member_offset("vp_scale"),
        std::mem::offset_of!(PhotoUniforms, vp_scale)
    );
    assert_eq!(
        member_offset("vp_offset"),
        std::mem::offset_of!(PhotoUniforms, vp_offset)
    );
    assert_eq!(
        member_offset("exposure_ev"),
        std::mem::offset_of!(PhotoUniforms, exposure_ev)
    );
    assert_eq!(
        member_offset("show_crop_context"),
        std::mem::offset_of!(PhotoUniforms, show_crop_context)
    );
    assert_eq!(
        member_offset("crop_rect"),
        std::mem::offset_of!(PhotoUniforms, crop_rect)
    );
    assert_eq!(
        member_offset("output_is_srgb"),
        std::mem::offset_of!(PhotoUniforms, output_is_srgb)
    );
    assert_eq!(
        member_offset("dim_factor"),
        std::mem::offset_of!(PhotoUniforms, dim_factor)
    );
    assert_eq!(
        member_offset("black_point"),
        std::mem::offset_of!(PhotoUniforms, black_point)
    );
    assert_eq!(
        member_offset("white_point"),
        std::mem::offset_of!(PhotoUniforms, white_point)
    );
}

#[test]
fn gpu_shader_matches_cpu_export_within_tolerance() {
    let src = build_synthetic_image(64, 48);
    let img_aspect = 64.0 / 48.0;
    let crop_4x5 = apply_aspect_preset(
        CropRect::full(),
        AspectPreset::Ratio4x5,
        true,
        img_aspect,
        7.0,
    );

    let scenarios = [
        ("identity", EditParams::default()),
        (
            "+1.2 EV",
            EditParams {
                exposure_ev: 1.2,
                ..Default::default()
            },
        ),
        (
            "-0.8 EV",
            EditParams {
                exposure_ev: -0.8,
                ..Default::default()
            },
        ),
        (
            "rotate_90 = 1",
            EditParams {
                rotate_90: 1,
                ..Default::default()
            },
        ),
        (
            "straighten 7.0 + 4:5 crop",
            EditParams {
                straighten_deg: 7.0,
                crop: crop_4x5,
                aspect: AspectPreset::Ratio4x5,
                aspect_portrait: true,
                ..Default::default()
            },
        ),
        (
            "exposure +0.6 + levels B 14 / W 238 + straighten + crop",
            EditParams {
                straighten_deg: 4.5,
                crop: crop_4x5,
                aspect: AspectPreset::Ratio4x5,
                aspect_portrait: true,
                exposure_ev: 0.6,
                black_point: 14.0 / 255.0,
                white_point: 238.0 / 255.0,
                ..Default::default()
            },
        ),
        (
            "+6.0 EV max exposure",
            EditParams {
                exposure_ev: 6.0,
                ..Default::default()
            },
        ),
        (
            "-6.0 EV min exposure",
            EditParams {
                exposure_ev: -6.0,
                ..Default::default()
            },
        ),
        (
            "extreme levels B 254 / W 255",
            EditParams {
                black_point: 254.0 / 255.0,
                white_point: 1.0,
                ..Default::default()
            },
        ),
        (
            "extreme levels B 0 / W 1",
            EditParams {
                black_point: 0.0,
                white_point: 1.0 / 255.0,
                ..Default::default()
            },
        ),
    ];

    for (name, edit) in scenarios {
        let tf = NormalizedTransform::from_edit(src.width, src.height, &edit);
        let (out_w, out_h) = tf.output_size(src.width, src.height);
        let uniforms = PhotoUniforms::from_transform(
            &tf,
            edit.exposure_ev,
            [out_w as f32, out_h as f32],
            [src.width as f32, src.height as f32],
            1.0,
            [0.0, 0.0],
            false,
        );

        for oy in 0..out_h {
            for ox in 0..out_w {
                let u = (ox as f32 + 0.5) / out_w as f32;
                let v = (oy as f32 + 0.5) / out_h as f32;
                let cpu_uv = tf.output_uv_to_source_uv(u, v);
                let gpu_uv = eval_uniform_source_uv(&uniforms, u, v);
                assert!(
                    (cpu_uv[0] - gpu_uv[0]).abs() < 1e-6 && (cpu_uv[1] - gpu_uv[1]).abs() < 1e-6,
                    "scenario {name} UV mismatch at ({ox}, {oy}): cpu={cpu_uv:?}, gpu={gpu_uv:?}"
                );
            }
        }

        let cpu_img = render_to_rgba(&src, &edit, 64);
        assert_eq!((cpu_img.width, cpu_img.height), (out_w, out_h));

        if let Some(gpu_img) = render_offscreen_for_test(&src, &edit) {
            assert_eq!(
                (gpu_img.width, gpu_img.height),
                (cpu_img.width, cpu_img.height),
                "scenario {name} dimensions mismatch"
            );
            assert_eq!(gpu_img.rgba.len(), cpu_img.rgba.len());

            let mut max_diff = 0u8;
            let mut max_pos = (0u32, 0u32, 0usize);
            for y in 1..out_h.saturating_sub(1) {
                for x in 1..out_w.saturating_sub(1) {
                    let idx = (y as usize * out_w as usize + x as usize) * 4;
                    for c in 0..4 {
                        let diff = gpu_img.rgba[idx + c].abs_diff(cpu_img.rgba[idx + c]);
                        if diff > max_diff {
                            max_diff = diff;
                            max_pos = (x, y, c);
                        }
                    }
                }
            }
            eprintln!("parity [{name}] ({out_w}x{out_h}): max interior diff = {max_diff}/255");
            assert!(
                max_diff <= 2,
                "scenario {name}: max interior channel diff {max_diff} > 2 at {:?} (gpu={}, cpu={})",
                max_pos,
                gpu_img.rgba
                    [(max_pos.1 as usize * out_w as usize + max_pos.0 as usize) * 4 + max_pos.2],
                cpu_img.rgba
                    [(max_pos.1 as usize * out_w as usize + max_pos.0 as usize) * 4 + max_pos.2],
            );
        } else {
            eprintln!("parity [{name}]: skipped GPU execution (no adapter)");
        }
    }
}

#[test]
fn crop_context_uniforms_align_crop_corners_and_zoom_pan_preserves_aspect() {
    let edit = EditParams {
        rotate_90: 3,
        straighten_deg: -9.5,
        crop: CropRect {
            cx: 0.44,
            cy: 0.56,
            w: 0.52,
            h: 0.48,
        },
        exposure_ev: 0.5,
        ..Default::default()
    };
    let tf = NormalizedTransform::from_edit(3000, 2000, &edit);
    let uniforms = PhotoUniforms::from_transform(
        &tf,
        edit.exposure_ev,
        [1600.0, 900.0],
        [3000.0, 2000.0],
        1.0,
        [0.0, 0.0],
        true,
    );
    assert_eq!(uniforms.show_crop_context, 1);

    let [ccu, ccv, chw, chh] = uniforms.crop_rect;
    for (cu, cv, fu, fv) in [
        (0.0, 0.0, ccu - chw, ccv - chh),
        (1.0, 0.0, ccu + chw, ccv - chh),
        (0.0, 1.0, ccu - chw, ccv + chh),
        (1.0, 1.0, ccu + chw, ccv + chh),
    ] {
        let expected = tf.output_uv_to_source_uv(cu, cv);
        let actual = [
            uniforms.origin[0] + uniforms.col_u[0] * (fu - 0.5) + uniforms.col_v[0] * (fv - 0.5),
            uniforms.origin[1] + uniforms.col_u[1] * (fu - 0.5) + uniforms.col_v[1] * (fv - 0.5),
        ];
        assert!(
            (expected[0] - actual[0]).abs() < 1e-5 && (expected[1] - actual[1]).abs() < 1e-5,
            "crop context corner mismatch at ({cu}, {cv}): expected={expected:?}, actual={actual:?}"
        );
    }

    let zoomed = PhotoUniforms::from_transform(
        &tf,
        0.0,
        [1600.0, 900.0],
        [3000.0, 2000.0],
        2.0,
        [0.15, -0.10],
        false,
    );
    let center_fu = zoomed.vp_scale[0] * 0.5 + zoomed.vp_offset[0];
    let center_fv = zoomed.vp_scale[1] * 0.5 + zoomed.vp_offset[1];
    assert!((center_fu - 0.35).abs() < 1e-6);
    assert!((center_fv - 0.60).abs() < 1e-6);

    // Non-finite and degenerate inputs sanitize cleanly without NaNs
    let sanitized = PhotoUniforms::from_transform(
        &tf,
        f32::NAN,
        [0.0, f32::INFINITY],
        [0.0, 0.0],
        0.0,
        [f32::NAN, f32::NEG_INFINITY],
        false,
    );
    for val in [
        sanitized.vp_scale[0],
        sanitized.vp_scale[1],
        sanitized.vp_offset[0],
        sanitized.vp_offset[1],
        sanitized.exposure_ev,
    ] {
        assert!(val.is_finite(), "non-finite uniform value: {val}");
    }
}

#[test]
fn photo_render_resources_reuses_cached_texture_for_same_key_and_generation() {
    let Some((device, queue)) = acquire_test_device() else {
        return;
    };

    let mut resources = PhotoRenderResources::new(&device, wgpu::TextureFormat::Rgba8Unorm);
    let img = build_synthetic_image(32, 24);
    let edit1 = EditParams::default();
    let tf1 = NormalizedTransform::from_edit(32, 24, &edit1);
    let u1 = PhotoUniforms::from_transform(
        &tf1,
        0.0,
        [32.0, 24.0],
        [32.0, 24.0],
        1.0,
        [0.0, 0.0],
        false,
    );

    assert!(resources.prepare_photo(&device, &queue, "photo_a", 1, Some(&img), u1));
    assert_eq!(resources.texture_upload_count(), 1);
    assert!(resources.has_texture("photo_a", 1));
    assert!(!resources.has_texture("photo_b", 1));

    // Drag exposure & straighten on same (photo_key, generation): zero re-uploads
    let edit2 = EditParams {
        exposure_ev: 0.9,
        straighten_deg: 3.5,
        ..Default::default()
    };
    let tf2 = NormalizedTransform::from_edit(32, 24, &edit2);
    let u2 = PhotoUniforms::from_transform(
        &tf2,
        edit2.exposure_ev,
        [32.0, 24.0],
        [32.0, 24.0],
        1.5,
        [0.05, 0.0],
        false,
    );
    assert!(resources.prepare_photo(&device, &queue, "photo_a", 1, Some(&img), u2));
    assert_eq!(resources.texture_upload_count(), 1);

    // Switching to missing image does not draw stale cached photo_a
    assert!(!resources.prepare_photo(&device, &queue, "photo_b", 2, None, u2));
    assert!(!resources.has_texture("photo_b", 2));

    // New generation or new photo key triggers upload
    assert!(resources.prepare_photo(&device, &queue, "photo_a", 2, Some(&img), u2));
    assert_eq!(resources.texture_upload_count(), 2);

    assert!(resources.prepare_photo(&device, &queue, "photo_b", 2, Some(&img), u2));
    assert_eq!(resources.texture_upload_count(), 3);

    // CR-0001 INV-10, EDGE-19: oversized texture downscales cleanly, caches on source dims + max_dim,
    // rejects max_dim == 0, and re-uploads when max_dim shrinks.
    let big = build_synthetic_image(128, 96);
    assert!(resources.prepare_photo_with_max_dim(&device, &queue, "big", 1, Some(&big), u1, 64));
    assert_eq!(resources.texture_upload_count(), 4);
    assert!(resources.prepare_photo_with_max_dim(&device, &queue, "big", 1, Some(&big), u2, 64));
    assert_eq!(resources.texture_upload_count(), 4);
    assert!(!resources.prepare_photo_with_max_dim(&device, &queue, "big", 1, Some(&big), u2, 0));
    assert!(resources.prepare_photo_with_max_dim(&device, &queue, "big", 1, Some(&big), u2, 32));
    assert_eq!(resources.texture_upload_count(), 5);
}

#[test]
fn egui_wgpu_callback_and_srgb_and_crop_context_render_correctly() {
    let Some((device, queue)) = acquire_test_device() else {
        return;
    };

    // 1. Verify PhotoViewportCallback executes cleanly via egui_wgpu::Renderer
    let src = Arc::new(build_synthetic_image(64, 48));
    let edit = EditParams {
        exposure_ev: 0.75,
        ..Default::default()
    };
    let tf = NormalizedTransform::from_edit(src.width, src.height, &edit);
    let uniforms = PhotoUniforms::from_transform(
        &tf,
        edit.exposure_ev,
        [64.0, 48.0],
        [64.0, 48.0],
        1.0,
        [0.0, 0.0],
        false,
    );

    let mut egui_renderer = egui_wgpu::Renderer::new(
        &device,
        wgpu::TextureFormat::Rgba8Unorm,
        egui_wgpu::RendererOptions::default(),
    );
    egui_renderer
        .callback_resources
        .insert(PhotoRenderResources::new(
            &device,
            wgpu::TextureFormat::Rgba8Unorm,
        ));

    let rect = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(64.0, 48.0));
    let paint_jobs = vec![egui::epaint::ClippedPrimitive {
        clip_rect: rect,
        primitive: egui::epaint::Primitive::Callback(egui_wgpu::Callback::new_paint_callback(
            rect,
            PhotoViewportCallback {
                photo_key: "cb_photo".to_string(),
                generation: 1,
                image: Some(Arc::clone(&src)),
                uniforms,
            },
        )),
    }];
    let screen_desc = egui_wgpu::ScreenDescriptor {
        size_in_pixels: [64, 48],
        pixels_per_point: 1.0,
    };

    let target_unorm = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("egui_cb_target"),
        size: wgpu::Extent3d {
            width: 64,
            height: 48,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let target_view = target_unorm.create_view(&wgpu::TextureViewDescriptor::default());

    let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
    let user_cmds =
        egui_renderer.update_buffers(&device, &queue, &mut encoder, &paint_jobs, &screen_desc);
    {
        let mut pass = encoder
            .begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("egui_cb_pass"),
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
            })
            .forget_lifetime();
        egui_renderer.render(&mut pass, &paint_jobs, &screen_desc);
    }
    let mut cmds = user_cmds;
    cmds.push(encoder.finish());
    queue.submit(cmds);

    let egui_bytes = readback_texture(&device, &queue, &target_unorm, 64, 48);
    let cpu_img = render_to_rgba(&src, &edit, 64);
    let max_egui_diff = egui_bytes
        .iter()
        .zip(cpu_img.rgba.iter())
        .map(|(a, b)| a.abs_diff(*b))
        .max()
        .unwrap_or(0);
    assert!(
        max_egui_diff <= 2,
        "egui_wgpu callback max diff {max_egui_diff} > 2"
    );

    // 2. Verify Rgba8UnormSrgb target (output_is_srgb == 1) matches CPU sRGB byte values
    let mut srgb_res = PhotoRenderResources::new(&device, wgpu::TextureFormat::Rgba8UnormSrgb);
    assert!(srgb_res.prepare_photo(&device, &queue, "srgb_test", 1, Some(&src), uniforms));
    let target_srgb = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("srgb_target"),
        size: wgpu::Extent3d {
            width: 64,
            height: 48,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8UnormSrgb,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let srgb_view = target_srgb.create_view(&wgpu::TextureViewDescriptor::default());
    let mut enc2 = device.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
    {
        let mut pass = enc2.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("srgb_pass"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &srgb_view,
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
        srgb_res.paint_photo(&mut pass, "srgb_test", 1);
    }
    queue.submit([enc2.finish()]);
    let srgb_bytes = readback_texture(&device, &queue, &target_srgb, 64, 48);
    let max_srgb_diff = srgb_bytes
        .iter()
        .zip(cpu_img.rgba.iter())
        .map(|(a, b)| a.abs_diff(*b))
        .max()
        .unwrap_or(0);
    assert!(
        max_srgb_diff <= 2,
        "Rgba8UnormSrgb max diff {max_srgb_diff} > 2"
    );

    // 3. Verify show_crop_context dims outside active crop rectangle while keeping center full brightness
    let white = DecodedImage {
        width: 64,
        height: 48,
        rgba: [200u8, 200, 200, 255].repeat(64 * 48),
    };
    let crop_edit = EditParams {
        crop: CropRect {
            cx: 0.5,
            cy: 0.5,
            w: 0.5,
            h: 0.5,
        },
        ..Default::default()
    };
    let crop_tf = NormalizedTransform::from_edit(64, 48, &crop_edit);
    let ctx_uniforms = PhotoUniforms::from_transform(
        &crop_tf,
        0.0,
        [64.0, 48.0],
        [64.0, 48.0],
        1.0,
        [0.0, 0.0],
        true,
    );
    let mut ctx_res = PhotoRenderResources::new(&device, wgpu::TextureFormat::Rgba8Unorm);
    assert!(ctx_res.prepare_photo(&device, &queue, "ctx_test", 1, Some(&white), ctx_uniforms));
    let mut enc3 = device.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
    {
        let mut pass = enc3.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("ctx_pass"),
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
        ctx_res.paint_photo(&mut pass, "ctx_test", 1);
    }
    queue.submit([enc3.finish()]);
    let ctx_bytes = readback_texture(&device, &queue, &target_unorm, 64, 48);
    // Center pixel (32, 24) is inside crop: should remain ~200
    let center_idx = (24 * 64 + 32) * 4;
    assert!(ctx_bytes[center_idx].abs_diff(200) <= 1);
    // Corner pixel (4, 4) is outside 0.5x0.5 center crop: dimmed by 0.35 -> ~70
    let corner_idx = (4 * 64 + 4) * 4;
    assert!(
        ctx_bytes[corner_idx].abs_diff(70) <= 2 && ctx_bytes[corner_idx + 3] == 255,
        "expected dimmed ~70, got {:?}",
        &ctx_bytes[corner_idx..corner_idx + 4]
    );
}

#[test]
fn gpu_shader_renders_live_edits_on_cached_offline_webp_preview() {
    use std::collections::BTreeMap;

    use iv::decode::decode_photo_file;
    use iv::model::{ExifSummary, FolderSlot, Mark};
    use iv::shoot::offline_cache::{cache_shoot_previews, load_offline_shoot};
    use iv::shoot::{PhotoItem, Shoot};
    use jpeg_encoder::{ColorType, Encoder, SamplingFactor};
    use tempfile::TempDir;

    let tmp = TempDir::new().unwrap();
    let cache_dir = tmp.path().join("offline_cache");
    let shoot_dir = tmp.path().join("shoot");
    std::fs::create_dir_all(&shoot_dir).unwrap();

    let src = build_synthetic_image(64, 48);
    let mut rgb = Vec::with_capacity(64 * 48 * 3);
    for px in src.rgba.as_chunks::<4>().0 {
        rgb.extend_from_slice(&px[..3]);
    }
    let mut jpg_bytes = Vec::new();
    let mut enc = Encoder::new(&mut jpg_bytes, 95);
    enc.set_sampling_factor(SamplingFactor::F_1_1);
    enc.encode(&rgb, 64, 48, ColorType::Rgb).unwrap();
    let jpg_path = shoot_dir.join("IMG.JPG");
    std::fs::write(&jpg_path, jpg_bytes).unwrap();

    let edit = EditParams {
        exposure_ev: 0.75,
        black_point: 10.0 / 255.0,
        rotate_90: 1,
        ..Default::default()
    };
    let shoot = Shoot {
        root: shoot_dir.clone(),
        photos: vec![PhotoItem {
            key: "img".into(),
            stem: "IMG".into(),
            variant_id: None,
            jpeg_path: Some(jpg_path),
            raw_path: None,
            physical_folder: FolderSlot::Selected,
            mark: Mark::Keep,
            last_executed_folder: Some(FolderSlot::Selected),
            mark_dirty: false,
            capture_time: None,
            exif: ExifSummary::default(),
            edit,
            exports: BTreeMap::new(),
        }],
        manifest_dirty: false,
        had_manifest_on_disk: false,
        stale_exports_to_clean: Vec::new(),
        next_variant_ids: BTreeMap::new(),
    };

    let stats = cache_shoot_previews(&cache_dir, Some(tmp.path()), &shoot, None);
    assert_eq!(stats.generated, 1);

    // Delete original source to ensure offline decoding reads the WebP preview only.
    std::fs::remove_dir_all(&shoot_dir).unwrap();
    let offline = load_offline_shoot(&cache_dir, &shoot_dir).unwrap();
    let preview_path = offline.photos[0].display_path().unwrap();
    let decoded_webp = decode_photo_file(preview_path).unwrap();
    assert_eq!((decoded_webp.width, decoded_webp.height), (64, 48));

    let cached_edit = offline.photos[0].edit;
    let out_w = 48u32;
    let out_h = 64u32;
    let cpu = render_to_rgba(&decoded_webp, &cached_edit, 64);
    assert_eq!((cpu.width, cpu.height), (out_w, out_h));

    let Some(gpu) = render_offscreen_for_test(&decoded_webp, &cached_edit) else {
        eprintln!("skipping GPU readback check: no adapter available");
        return;
    };
    assert_eq!((gpu.width, gpu.height), (out_w, out_h));

    let mut max_diff = 0u8;
    for (a, b) in gpu.rgba.iter().zip(cpu.rgba.iter()) {
        max_diff = max_diff.max(a.abs_diff(*b));
    }
    assert!(
        max_diff <= 4,
        "GPU vs CPU diff on offline WebP preview too high: max_diff={max_diff}"
    );
}
