struct MeshUniform {
    clip_from_mesh_origin: mat4x4<f32>,
    base_uv_transform: vec4<f32>,
    overlay_opacity: f32,
    overlay_multiply: u32,
    reference_surface: u32,
    has_base: u32,
};

struct VertexOutput {
    @builtin(position) clip: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) color: vec4<f32>,
    @location(2) @interpolate(flat) pick_id: u32,
    // Padded half extents, signed half fill width (negative for a whisker) and outline alpha.
    @location(3) @interpolate(flat) stroke: vec4<f32>,
    // Pixel distances are linear in screen space, unlike terrain texture coordinates.
    @location(4) @interpolate(linear) stroke_position: vec2<f32>,
};

@group(0) @binding(0) var<uniform> mesh: MeshUniform;
@group(1) @binding(0) var base_texture: texture_2d<f32>;
@group(1) @binding(1) var base_sampler: sampler;
@group(2) @binding(0) var overlay_texture: texture_2d<f32>;
@group(3) @binding(0) var obstruction_texture: texture_2d<f32>;

@vertex
fn scene_vertex(
    @location(0) position: vec3<f32>,
    @location(1) color: vec4<f32>,
    @location(2) uv: vec2<f32>,
    @location(3) pick_id: u32,
    @location(4) stroke: vec2<u32>,
) -> VertexOutput {
    let clip = mesh.clip_from_mesh_origin * vec4<f32>(position, 1.0);
    let half_width = f32(stroke.x) / 256.0;
    let width = select(half_width, -half_width, (stroke.y & 256u) != 0u);
    let style = vec4<f32>(abs(uv), width, f32(stroke.y & 255u) / 255.0);
    return VertexOutput(clip, uv, color, pick_id, style, uv);
}

@fragment
fn scene_fragment(in: VertexOutput) -> @location(0) vec4<f32> {
    if in.stroke.z != 0.0 {
        let local = in.stroke_position;
        let pos = abs(local);
        let radius = abs(in.stroke.z);
        if in.stroke.z < 0.0 {
            // A 30 degree whisker starts on the shaft. Keep its dark edge
            // from drawing a notch through the shaft at the join.
            let from_start = local.x + in.stroke.x - 0.5;
            let from_shaft = 0.5 * from_start + 0.8660254 * local.y;
            if abs(from_shaft) < radius {
                discard;
            }
        }
        let outer = saturate(in.stroke.xy - pos);
        let fill = min(outer.y, saturate(radius + 0.5 - pos.y));
        let ink = fill * in.color.a;
        let alpha = ink + (outer.y - fill) * in.stroke.w;
        if alpha * outer.x <= 0.0 {
            discard;
        }
        return vec4<f32>(in.color.rgb * ink, alpha) * outer.x;
    }
    var rgb = in.color.rgb;
    if mesh.has_base != 0u {
        let base_uv = in.uv * mesh.base_uv_transform.xy + mesh.base_uv_transform.zw;
        let imagery = textureSample(base_texture, base_sampler, base_uv);
        // An uncovered basemap texel reveals neutral terrain at the same depth.
        let neutral = vec3<f32>(190.0, 197.0, 185.0) / 255.0;
        rgb *= mix(neutral, imagery.rgb, imagery.a);
    }
    if in.color.a == 0.0 {
        discard;
    }
    // Single-pixel transparent placeholder when tint is off. Point sampling
    // preserves missing returns along the boundary of a surveyed area.
    if mesh.reference_surface == 0u {
        let extent = vec2<i32>(textureDimensions(obstruction_texture));
        let texel = clamp(vec2<i32>(floor(in.uv * vec2<f32>(extent))), vec2<i32>(0), extent - vec2<i32>(1));
        let obstruction = textureLoad(obstruction_texture, texel, 0);
        rgb = mix(rgb, obstruction.rgb, obstruction.a);
    }
    if mesh.overlay_opacity > 0.0 {
        // Point-sample in precisely the same texel coordinates as the CPU coverage hit.
        let extent = vec2<i32>(textureDimensions(overlay_texture));
        let texel = clamp(vec2<i32>(floor(in.uv * vec2<f32>(extent))), vec2<i32>(0), extent - vec2<i32>(1));
        let overlay = textureLoad(overlay_texture, texel, 0);
        let weight = overlay.a * mesh.overlay_opacity;
        let tint = select(overlay.rgb, rgb * overlay.rgb, mesh.overlay_multiply != 0u);
        rgb = mix(rgb, tint, weight);
    }
    if mesh.reference_surface != 0u {
        // Screen-space stripes retain a readable spacing as ground recedes.
        let stripe = step(0.78, fract((in.clip.x + in.clip.y) / 13.0));
        let gray = dot(rgb, vec3<f32>(0.2126, 0.7152, 0.0722));
        rgb = mix(mix(rgb, vec3<f32>(gray), 0.42), vec3<f32>(0.15, 0.18, 0.22), stripe * 0.35);
    }
    return vec4<f32>(rgb * in.color.a, in.color.a);
}

@fragment
fn pick_fragment(in: VertexOutput) -> @location(0) u32 {
    if in.stroke.z != 0.0 && any(abs(in.stroke_position) > in.stroke.xy - vec2<f32>(0.5)) {
        discard;
    }
    if in.color.a == 0.0 {
        discard;
    }
    // Non-targets still write depth to occlude targets behind them.
    return in.pick_id;
}
