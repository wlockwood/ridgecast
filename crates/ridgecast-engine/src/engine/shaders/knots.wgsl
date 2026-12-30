@group(1) @binding(0) var knots: texture_2d<f32>;

fn point(row:u32, index:u32) -> vec2<f32> {
    return textureLoad(knots, vec2<i32>(i32(index), i32(row)), 0).xy;
}

fn offset(row:u32, angle:f32, count:u32) -> f32 {
    let periodic = row % 2u == 0u;
    if count == 0u {
        return select(0.0, angle, periodic);
    }
    var lo = 0u;
    var hi = count;
    while lo < hi {
        let mid = (lo + hi) / 2u;
        if point(row, mid).x <= angle {
            lo = mid + 1u;
        } else {
            hi = mid;
        }
    }
    var a: vec2<f32>;
    var b: vec2<f32>;
    if lo == 0u || lo == count {
        a = point(row, count - 1u);
        b = point(row, 0u);
        if !periodic {
            return select(a.y, b.y, lo == 0u);
        }
        if lo == 0u {
            a.x -= 360.0;
        } else {
            b.x += 360.0;
        }
    } else {
        a = point(row, lo - 1u);
        b = point(row, lo);
    }
    return mix(a.y, b.y, (angle - a.x) / (b.x - a.x));
}
