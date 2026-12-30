// Four sorted RG32F rows of (angle in degrees, gain in dB).
// Horizontal rows wrap at north. Elevation holds the nearest endpoint.
struct Parameters {
    counts: vec4<u32>,
    queries: u32,
}
@group(0) @binding(0) var<uniform> params: Parameters;
@group(0) @binding(1) var<storage, read> angles: array<vec4<f32>>;
@group(0) @binding(2) var<storage, read_write> result: array<f32>;
@compute @workgroup_size(64)
fn main(@builtin(global_invocation_id) id:vec3<u32>) {
    if id.x >= params.queries { return; }
    let q = angles[id.x];
    result[id.x] = offset(0u, q.x, params.counts[0u]) + offset(1u, q.y, params.counts[1u])
        + offset(2u, q.z, params.counts[2u]) + offset(3u, q.w, params.counts[3u]);
}
