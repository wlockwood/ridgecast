// Native decoding, classification and extrema are transactional CPU work.
// Provenance is replayed in CPU donor order with exact f64 quantization.
struct Params { width: u32, height: u32, span: u32, dispatch_stride: u32 }
struct Cell { top: f32, ground: f32 }
struct Estimate { sum: f32, count: u32 }
@group(0) @binding(0) var<uniform> params: Params;
@group(0) @binding(1) var<storage, read> source: array<Cell>;
@group(0) @binding(2) var<storage, read_write> destination: array<Cell>;
@group(0) @binding(3) var<storage, read_write> estimates: array<Estimate>;
const NODATA: f32 = -9999.0;
fn index(id: vec3<u32>) -> u32 { return id.x + id.y * params.dispatch_stride; }

fn focal(i: u32, radius: i32, ground: bool) -> f32 {
    let existing = select(source[i].top, source[i].ground, ground);
    if existing != NODATA { return existing; }
    let row = i32(i / params.width); let col = i32(i % params.width);
    var sum = 0.0; var compensation = 0.0; var count = 0u;
    for (var dy = -radius; dy <= radius; dy++) {
        let r = row + dy; if r < 0 || r >= i32(params.height) { continue; }
        for (var dx = -radius; dx <= radius; dx++) {
            let c = col + dx; if c < 0 || c >= i32(params.width) { continue; }
            let cell = source[u32(r) * params.width + u32(c)];
            let z = select(cell.top, cell.ground, ground);
            if z != NODATA {
                let corrected = z - compensation;
                let next = sum + corrected;
                compensation = (next - sum) - corrected;
                sum = next; count++;
            }
        }
    }
    if count == 0u { return NODATA; }
    return sum / f32(count);
}

@compute @workgroup_size(128) fn fill_surface(@builtin(global_invocation_id) id: vec3<u32>) {
    let i = index(id); if i >= params.width * params.height { return; }
    destination[i] = Cell(focal(i, 2, false), source[i].ground);
}
@compute @workgroup_size(128) fn fill_ground(@builtin(global_invocation_id) id: vec3<u32>) {
    let i = index(id); if i >= params.width * params.height { return; }
    destination[i] = Cell(source[i].top, focal(i, 4, true));
}

// Separate passes preserve deterministic row-before-column estimates.
@compute @workgroup_size(128) fn bracket_rows(@builtin(global_invocation_id) id: vec3<u32>) {
    let row = index(id); if row >= params.height { return; }
    let start = row * params.width;
    for (var c = 0u; c < params.width; c++) { estimates[start + c] = Estimate(0.0, 0u); }
    var c = 0u;
    loop {
        if c >= params.width { break; }
        if source[start + c].ground != NODATA { c++; continue; }
        let gap = c;
        loop { if c >= params.width || source[start + c].ground != NODATA { break; } c++; }
        if gap == 0u || c == params.width { continue; }
        let left = gap - 1u; let span = c - left;
        if span > params.span + 1u { continue; }
        let a = source[start + left].ground; let b = source[start + c].ground;
        for (var p = gap; p < c; p++) {
            estimates[start + p] = Estimate(a + (b - a) * (f32(p - left) / f32(span)), 1u);
        }
    }
}
@compute @workgroup_size(128) fn bracket_columns(@builtin(global_invocation_id) id: vec3<u32>) {
    let col = index(id); if col >= params.width { return; }
    var r = 0u;
    loop {
        if r >= params.height { break; }
        if source[r * params.width + col].ground != NODATA { r++; continue; }
        let gap = r;
        loop { if r >= params.height || source[r * params.width + col].ground != NODATA { break; } r++; }
        if gap == 0u || r == params.height { continue; }
        let above = gap - 1u; let span = r - above;
        if span > params.span + 1u { continue; }
        let a = source[above * params.width + col].ground; let b = source[r * params.width + col].ground;
        for (var p = gap; p < r; p++) {
            let i = p * params.width + col;
            estimates[i].sum += a + (b - a) * (f32(p - above) / f32(span));
            estimates[i].count++;
        }
    }
}
@compute @workgroup_size(128) fn finish(@builtin(global_invocation_id) id: vec3<u32>) {
    let i = index(id); if i >= params.width * params.height { return; }
    var cell = source[i]; let estimate = estimates[i];
    if estimate.count > 0u { cell.ground = estimate.sum / f32(estimate.count); }
    destination[i] = cell;
}
