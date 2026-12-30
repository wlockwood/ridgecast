struct VertexOutput {
    @builtin(position) clip: vec4<f32>,
};

@group(0) @binding(0) var scene_texture: texture_2d<f32>;

@vertex
fn composite_vertex(@builtin(vertex_index) vertex: u32) -> VertexOutput {
    let positions = array(vec2(-1.0, 1.0), vec2(-1.0, -3.0), vec2(3.0, 1.0));
    return VertexOutput(vec4(positions[vertex], 0.0, 1.0));
}

@fragment
fn composite_gamma(in: VertexOutput) -> @location(0) vec4<f32> {
    return textureLoad(scene_texture, local_pixel(in.clip.xy), 0);
}

@fragment
fn composite_srgb(in: VertexOutput) -> @location(0) vec4<f32> {
    let encoded = textureLoad(scene_texture, local_pixel(in.clip.xy), 0);
    let linear = select(encoded.rgb / 12.92, pow((encoded.rgb + 0.055) / 1.055, vec3(2.4)), encoded.rgb > vec3(0.04045));
    return vec4(linear, encoded.a);
}

@group(0) @binding(1) var<uniform> viewport_origin: vec4<u32>;

fn local_pixel(pixel: vec2<f32>) -> vec2<i32> {
    return vec2<i32>(pixel) - vec2<i32>(viewport_origin.xy);
}
