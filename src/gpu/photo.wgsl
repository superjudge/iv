struct PhotoUniforms {
    origin: vec2<f32>,
    col_u: vec2<f32>,
    col_v: vec2<f32>,
    vp_scale: vec2<f32>,
    vp_offset: vec2<f32>,
    exposure_ev: f32,
    show_crop_context: u32,
    crop_rect: vec4<f32>,
    output_is_srgb: u32,
    dim_factor: f32,
    black_point: f32,
    white_point: f32,
};

@group(0) @binding(0)
var<uniform> u: PhotoUniforms;

@group(1) @binding(0)
var photo_tex: texture_2d<f32>;

@group(1) @binding(1)
var photo_sampler: sampler;

struct VertexOut {
    @builtin(position) clip_pos: vec4<f32>,
    @location(0) vp_uv: vec2<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) vertex_index: u32) -> VertexOut {
    let x = f32(i32(vertex_index & 1u) * 4 - 1);
    let y = f32(i32(vertex_index & 2u) * 2 - 1);
    var out: VertexOut;
    out.clip_pos = vec4<f32>(x, y, 0.0, 1.0);
    out.vp_uv = vec2<f32>(0.5 * x + 0.5, 0.5 - 0.5 * y);
    return out;
}

fn srgb_to_linear_ch(v: f32) -> f32 {
    let c = clamp(v, 0.0, 1.0);
    if (c <= 0.04045) {
        return c / 12.92;
    }
    return pow((c + 0.055) / 1.055, 2.4);
}

fn srgb_to_linear(rgb: vec3<f32>) -> vec3<f32> {
    return vec3<f32>(
        srgb_to_linear_ch(rgb.x),
        srgb_to_linear_ch(rgb.y),
        srgb_to_linear_ch(rgb.z),
    );
}

fn linear_to_srgb_ch(v: f32) -> f32 {
    let c = clamp(v, 0.0, 1.0);
    if (c <= 0.0031308) {
        return c * 12.92;
    }
    return 1.055 * pow(c, 1.0 / 2.4) - 0.055;
}

fn linear_to_srgb(rgb: vec3<f32>) -> vec3<f32> {
    return vec3<f32>(
        linear_to_srgb_ch(rgb.x),
        linear_to_srgb_ch(rgb.y),
        linear_to_srgb_ch(rgb.z),
    );
}

@fragment
fn fs_main(in: VertexOut) -> @location(0) vec4<f32> {
    let frame_uv = u.vp_scale * in.vp_uv + u.vp_offset;
    let d = frame_uv - vec2<f32>(0.5, 0.5);
    let source_uv = u.origin + u.col_u * d.x + u.col_v * d.y;

    let sampled = textureSampleLevel(photo_tex, photo_sampler, source_uv, 0.0);

    let in_crop = abs(frame_uv.x - u.crop_rect.x) <= u.crop_rect.z
        && abs(frame_uv.y - u.crop_rect.y) <= u.crop_rect.w;
    let in_source = source_uv.x >= -1e-5 && source_uv.x <= 1.0 + 1e-5
        && source_uv.y >= -1e-5 && source_uv.y <= 1.0 + 1e-5;

    if (u.show_crop_context == 0u) {
        if (!in_crop) {
            return vec4<f32>(0.0, 0.0, 0.0, 0.0);
        }
    } else {
        if (!in_source) {
            return vec4<f32>(0.0, 0.0, 0.0, 0.0);
        }
    }

    var out_srgb = clamp(sampled.rgb, vec3<f32>(0.0), vec3<f32>(1.0));
    if (abs(u.exposure_ev) >= 1e-5) {
        let gain = exp2(u.exposure_ev);
        let lin = clamp(srgb_to_linear(out_srgb) * gain, vec3<f32>(0.0), vec3<f32>(1.0));
        out_srgb = linear_to_srgb(lin);
    }
    if (u.black_point > 1e-5 || (1.0 - u.white_point) > 1e-5) {
        let span = max(u.white_point - u.black_point, 1.0 / 255.0);
        out_srgb = clamp((out_srgb - vec3<f32>(u.black_point)) / span, vec3<f32>(0.0), vec3<f32>(1.0));
    }

    if (u.show_crop_context != 0u && !in_crop) {
        out_srgb = out_srgb * u.dim_factor;
    }

    var out_rgb = out_srgb;
    if (u.output_is_srgb != 0u) {
        out_rgb = srgb_to_linear(out_srgb);
    }

    return vec4<f32>(out_rgb, sampled.a);
}
