// One invocation per target. Relative heights in metres keep small
// clearances representable on elevated plateaus. z is the validity mask.
struct Grid {
    side: u32,
    radius: u32,
    step_m: f32,
    curvature: f32,
}
@group(0) @binding(0) var<uniform> grid: Grid;
@group(0) @binding(1) var<storage,read> heights: array<vec4<f32>>;
@group(0) @binding(2) var<storage,read_write> results: array<f32>;

@compute @workgroup_size(64)
fn main(@builtin(global_invocation_id) id:vec3<u32>) {
    let index = id.x;
    if index >= grid.side * grid.side { return; }
    let center = i32(grid.radius);
    let delta = vec2<i32>(i32(index % grid.side), i32(index / grid.side)) - vec2<i32>(center);
    let squared = delta.x * delta.x + delta.y * delta.y;
    if squared > center * center { results[index] = 0.0; return; }
    if heights[index].z == 0.0 { results[index] = 1.0; return; }
    let n = max(abs(delta.x), abs(delta.y));
    if n == 0 { results[index] = 3.0; return; }
    let distance = sqrt(f32(squared)) * grid.step_m;
    let step = distance / f32(n);
    var skyline = -1.0e30;
    for (var j = 1; j < n; j++) {
        // Rounded nearest cell on the dominant axis. Integer numerators
        // avoid half-cell drift on long diagonals.
        let pos = (vec2<i32>(2 * center * n + n) + delta * (2 * j)) / vec2<i32>(2 * n);
        let sample = heights[u32(pos.y) * grid.side + u32(pos.x)];
        if sample.z == 0.0 { results[index] = 1.0; return; }
        let d = step * f32(j);
        skyline = max(skyline, sample.y / d - d * grid.curvature);
    }
    let slope = heights[index].x / distance - distance * grid.curvature;
    // Let the double precision traversal settle near-grazing comparisons.
    let tolerance = 0.000002 * max(1.0, abs(slope));
    results[index] = select(select(2.0, 3.0, slope >= skyline), 4.0, abs(slope - skyline) <= tolerance);
}
