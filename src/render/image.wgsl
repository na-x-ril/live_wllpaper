struct Params {
    offset_a: vec2<f32>,
    scale_a: vec2<f32>,
    offset_b: vec2<f32>,
    scale_b: vec2<f32>,
    clamp_a: f32,
    clamp_b: f32,
    mix_amount: f32,
    format_a: f32,
    format_b: f32,
    _pad0: f32,
    _pad1: f32,
    _pad2: f32,
};

@group(0) @binding(0) var tex_a: texture_2d<f32>;
@group(0) @binding(1) var tex_b: texture_2d<f32>;
@group(0) @binding(2) var samp: sampler;
@group(0) @binding(3) var<uniform> params: Params;
@group(0) @binding(4) var samp_clamp: sampler;
@group(0) @binding(5) var chroma_a: texture_2d<f32>;
@group(0) @binding(6) var chroma_b: texture_2d<f32>;

struct VertexOutput {
    @builtin(position) position: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) index: u32) -> VertexOutput {
    var positions = array<vec2<f32>, 3>(
        vec2<f32>(-1.0, -1.0),
        vec2<f32>(3.0, -1.0),
        vec2<f32>(-1.0, 3.0),
    );

    let pos = positions[index];
    var out: VertexOutput;
    out.position = vec4<f32>(pos, 0.0, 1.0);
    // Texture row 0 is the top of the image, while clip space +Y is up, so
    // flip V here instead of flipping pixels on the CPU.
    out.uv = vec2<f32>(pos.x * 0.5 + 0.5, 0.5 - pos.y * 0.5);
    return out;
}

fn outside(uv: vec2<f32>) -> bool {
    return uv.x < 0.0 || uv.x > 1.0 || uv.y < 0.0 || uv.y > 1.0;
}

fn srgb_to_linear(color: vec3<f32>) -> vec3<f32> {
    let low = color / 12.92;
    let high = pow((color + 0.055) / 1.055, vec3<f32>(2.4));
    return select(high, low, color <= vec3<f32>(0.04045));
}

// NV12 uploads arrive as a full-size R8 luma texture and a half-size RG8
// chroma texture holding one interleaved Cb/Cr pair per 2x2 pixel block.
fn sample_nv12(
    luma_tex: texture_2d<f32>,
    chroma_tex: texture_2d<f32>,
    uv: vec2<f32>,
) -> vec4<f32> {
    let p = fract(uv);
    let luma = textureSample(luma_tex, samp_clamp, p).r;
    let chroma = textureSample(chroma_tex, samp_clamp, p).rg;

    // BT.709 limited range, used by HD video. Sampling returns encoded values,
    // so linearise after the matrix to match the sRGB render target.
    let y = (luma - 16.0 / 255.0) * (255.0 / 219.0);
    let u = (chroma.x - 128.0 / 255.0) * (255.0 / 224.0);
    let v = (chroma.y - 128.0 / 255.0) * (255.0 / 224.0);
    let rgb = vec3<f32>(
        y + 1.5748 * v,
        y - 0.1873 * u - 0.4681 * v,
        y + 1.8556 * u,
    );
    return vec4<f32>(srgb_to_linear(clamp(rgb, vec3<f32>(0.0), vec3<f32>(1.0))), 1.0);
}

fn sample_slot(
    luma: texture_2d<f32>,
    chroma: texture_2d<f32>,
    uv: vec2<f32>,
    nv12: bool,
) -> vec4<f32> {
    if (nv12) {
        return sample_nv12(luma, chroma, uv);
    }
    return textureSample(luma, samp, uv);
}

@fragment
fn fs_main(in: VertexOutput) -> @location(0) vec4<f32> {
    let uv_a = params.offset_a + in.uv * params.scale_a;
    let uv_b = params.offset_b + in.uv * params.scale_b;

    var a = sample_slot(tex_a, chroma_a, uv_a, params.format_a > 0.5);
    var b = sample_slot(tex_b, chroma_b, uv_b, params.format_b > 0.5);

    if (params.clamp_a > 0.5 && outside(uv_a)) {
        a = vec4<f32>(0.0, 0.0, 0.0, 1.0);
    }
    if (params.clamp_b > 0.5 && outside(uv_b)) {
        b = vec4<f32>(0.0, 0.0, 0.0, 1.0);
    }

    return mix(a, b, params.mix_amount);
}
