struct ProfileParams {
    freq_mhz: f32,
    tx_height_m: f32,
    rx_height_m: f32,
    step_m: f32, // Reserved; each profile carries its own step in the flat array
    points_per_profile: u32, // Stride basis: the maximum point count of any profile in the batch
    num_profiles: u32,
    has_surface: u32,
}

@group(0) @binding(0) var<uniform> params: ProfileParams;
// A flattened 1D array of N terrain profiles. Each occupies a fixed stride of
// (points_per_profile + 2) floats: [step_m, n_points, elev_0 .. elev_{n-1}, padding...]
@group(0) @binding(1) var<storage, read> profiles: array<f32>;
// Output array for the resulting path loss in dB for each profile
@group(0) @binding(2) var<storage, read_write> results: array<f32>;

const C: f32 = 299792458.0;
const EARTH_RADIUS_EFF: f32 = 8493000.0; // 4/3 Earth radius in meters

fn log10(x: f32) -> f32 {
    return log2(x) * 0.3010299956639812;
}

// Free Space Path Loss (FSPL) in dB according to Recommendation ITU-R P.525-2
fn fspl(distance_m: f32, freq_mhz: f32) -> f32 {
    let d_km = distance_m / 1000.0;
    return 20.0 * log10(d_km) + 20.0 * log10(freq_mhz) + 32.44;
}

// Knife-edge diffraction loss in dB, using the ITU-R P.526 approximation of the
// Fresnel integral. Applies down to grazing incidence (nu > -0.78), where an
// edge just below the line of sight still obstructs the first Fresnel zone.
fn knife_edge_loss(nu: f32) -> f32 {
    if (nu <= -0.78) {
        return 0.0;
    }
    let t = nu - 0.1;
    return 6.9 + 20.0 * log10(sqrt(t * t + 1.0) + t);
}

// Scan the interior points of profile[a..=b] (indices relative to `base`) for
// the point with the highest Fresnel diffraction parameter nu, measured against
// the chord from elev_a to elev_b with effective-earth bulge applied.
// Returns (max_nu, index_of_max).
fn find_max_nu(base: u32, a: u32, b: u32, elev_a: f32, elev_b: f32, step_m: f32, lambda: f32) -> vec2<f32> {
    var max_nu: f32 = -1000.0;
    var max_i: f32 = f32(a);
    if (b <= a + 1u) {
        return vec2<f32>(max_nu, max_i);
    }
    let d_total = f32(b - a) * step_m;
    for (var i = a + 1u; i < b; i = i + 1u) {
        let d1 = f32(i - a) * step_m;
        // Subtract sample indices first. Long profiles with a fractional
        // step otherwise lose precision at the receiver Fresnel boundary.
        let d2 = f32(b-i)*step_m;
        let bulge = (d1 * d2) / (2.0 * EARTH_RADIUS_EFF);
        let chord = elev_a + (elev_b - elev_a) * (d1 / d_total);
        let h = profiles[base + i] + bulge - chord;
        let nu = h * sqrt((2.0 * d_total) / (lambda * d1 * d2));
        if (nu > max_nu) {
            max_nu = nu;
            max_i = f32(i);
        }
    }
    return vec2<f32>(max_nu, max_i);
}

// Path loss over profile[base..=base+last] with the given endpoint antenna
// elevations (terrain + antenna, in meters ASL).
fn compute_path_loss(base: u32, last: u32, step_m: f32, tx_elev: f32, rx_elev: f32, tx_agl:f32, rx_agl:f32) -> f32 {
    let total_distance = f32(last) * step_m;
    let lambda = C / (params.freq_mhz * 1000000.0);

    // Diffraction: Deygout construction with up to three knife edges.
    // The principal edge is the interior point with the highest nu; if it
    // obstructs the path, secondary edges are sought on each side against
    // chords terminating at the principal edge's top.
    var loss_diffraction: f32 = 0.0;
    let main_edge = find_max_nu(base, 0u, last, tx_elev, rx_elev, step_m, lambda);
    if (main_edge.x > -0.78) {
        loss_diffraction = knife_edge_loss(main_edge.x);
        if (main_edge.x > 0.0) {
            let p = u32(main_edge.y);
            let p_top = profiles[base + p];
            let left = find_max_nu(base, 0u, p, tx_elev, p_top, step_m, lambda);
            let right = find_max_nu(base, p, last, p_top, rx_elev, step_m, lambda);
            loss_diffraction = loss_diffraction + knife_edge_loss(left.x) + knife_edge_loss(right.x);
        }
    }

    // Two-ray ground-reflection floor: beyond the Fresnel break distance the
    // median loss over ground follows plane-earth loss (40 log d), not FSPL.
    // Effective antenna heights are measured against the mean path terrain so
    // a terminal on high ground is not penalized as if it sat on a plain, but
    // never fall below the structural height above ground.
    var terrain_sum: f32 = 0.0;
    for (var i = 0u; i <= last; i = i + 1u) {
        terrain_sum = terrain_sum + profiles[base + i];
    }
    let mean_terrain = terrain_sum / f32(last + 1u);
    let h1_eff = max(tx_elev - mean_terrain, max(tx_agl, 1.0));
    let h2_eff = max(rx_elev - mean_terrain, max(rx_agl, 1.0));

    let loss_fspl = fspl(total_distance, params.freq_mhz);
    let loss_plane_earth = 40.0 * log10(total_distance) - 20.0 * log10(h1_eff) - 20.0 * log10(h2_eff);
    let excess_two_ray = max(loss_plane_earth - loss_fspl, 0.0);

    // Obstructed paths take the diffraction loss; open low-antenna paths take
    // the two-ray excess. max() keeps the transition continuous and avoids
    // double-counting the two mechanisms.
    return loss_fspl + max(excess_two_ray, loss_diffraction);
}

@compute @workgroup_size(64)
fn main(@builtin(global_invocation_id) global_id: vec3<u32>) {
    let profile_idx = global_id.x;
    if (profile_idx >= params.num_profiles) {
        return;
    }

    let stride = params.points_per_profile + 2u;
    let start_idx = profile_idx * stride;
    let step_m = profiles[start_idx];
    let n_points = u32(profiles[start_idx + 1u]);
    let base = start_idx + 2u;

    if (n_points < 2u || step_m <= 0.0) {
        results[profile_idx] = 0.0;
        return;
    }

    let last = n_points - 1u;
    let tx_elev = profiles[base] + params.tx_height_m;
    let rx_elev = profiles[base + last] + params.rx_height_m;
    results[profile_idx] = compute_path_loss(base, last, step_m, tx_elev, rx_elev, params.tx_height_m, params.rx_height_m);
}

// Radial sweep kernel: one thread per (ray, distance ring) pair, so a whole
// sweep runs in a single dispatch instead of one blocking dispatch per ring.
// Each ray occupies a stride of (2 * points_per_profile + 2) floats:
// [step_m, n_points, elev_0 .. elev_{cap-1}, clutter_0 .. clutter_{cap-1}]
// Elevations include clutter (it obstructs interior points); the clutter array
// lets endpoint antennas stand on the ground rather than on the clutter.
// Output layout: results[ray * (points_per_profile - 1) + (ring - 1)].
@compute @workgroup_size(64)
fn radial_main(@builtin(global_invocation_id) global_id: vec3<u32>) {
    let rings = params.points_per_profile - 1u;
    if (global_id.x >= params.num_profiles * rings) {
        return;
    }
    let ray_idx = global_id.x / rings;
    let ring = 1u + (global_id.x % rings);

    let stride = 2u * params.points_per_profile + 2u;
    let start_idx = ray_idx * stride;
    let step_m = profiles[start_idx];
    let n_points = u32(profiles[start_idx + 1u]);
    let base = start_idx + 2u;
    let clut_base = base + params.points_per_profile;

    if (ring >= n_points || step_m <= 0.0) {
        results[global_id.x] = 0.0;
        return;
    }

    let tx_elev = profiles[base] - profiles[clut_base] + params.tx_height_m;
    let rx_elev = profiles[base + ring] - profiles[clut_base + ring] + params.rx_height_m;
    results[global_id.x] = compute_path_loss(base, ring, step_m, tx_elev, rx_elev, params.tx_height_m, params.rx_height_m);
}
