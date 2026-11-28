@group(0) @binding(0) var<storage, read> tex1: array<u32>;
@group(0) @binding(1) var<storage, read> tex2: array<u32>;
@group(0) @binding(2) var<storage, read_write> out_tex: array<u32>;

fn unpack_rgba(color: u32) -> vec4<f32> {
    return vec4<f32>(
        f32(color & 0xFFu) / 255.0,
        f32((color >> 8u) & 0xFFu) / 255.0,
        f32((color >> 16u) & 0xFFu) / 255.0,
        f32((color >> 24u) & 0xFFu) / 255.0
    );
}

fn pack_rgba(color: vec4<f32>) -> u32 {
    let r = u32(clamp(color.r, 0.0, 1.0) * 255.0);
    let g = u32(clamp(color.g, 0.0, 1.0) * 255.0);
    let b = u32(clamp(color.b, 0.0, 1.0) * 255.0);
    let a = u32(clamp(color.a, 0.0, 1.0) * 255.0);
    return r | (g << 8u) | (b << 16u) | (a << 24u);
}

@compute @workgroup_size(256)
fn main(@builtin(global_invocation_id) global_id: vec3<u32>) {
    let idx = global_id.x;
    if (idx >= arrayLength(&out_tex)) {
        return;
    }

    let c1 = unpack_rgba(tex1[idx]);
    let c2 = unpack_rgba(tex2[idx]);

    // Multiply blend mode (usually applied to RGB, while alpha can be max or just multiplied depending on use case)
    // Here we do standard multiply for color, and take max alpha to keep it visible
    let blended_color = c1.rgb * c2.rgb;
    let blended_alpha = max(c1.a, c2.a);
    
    out_tex[idx] = pack_rgba(vec4<f32>(blended_color, blended_alpha));
}
