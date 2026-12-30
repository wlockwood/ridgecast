//! Free-space link ceiling used to prune pairs before any expensive work.
//!
//! One implementation shared by ordinary network recalculation and LiDAR
//! surface preparation, so a pair that cannot close does not trigger an
//! unnecessary LiDAR download.

use crate::graph::models::ResolvedNodeProfile;

/// How far below the free-space ceiling a link is still given real analysis.
///
/// ITM clamps its terrain attenuation at zero, but the median-deviation term it
/// adds on top can come out slightly negative, so the model can land a fraction
/// of a dB under free space. A whole dB of slack costs nothing: it only widens
/// the band of pairs that get analysis they were always going to fail.
pub const FREE_SPACE_GATE_MARGIN_DB: f64 = 1.0;

pub(crate) fn free_space_path_loss_db(freq_mhz: f64, dist_m: f64) -> f64 {
    20.0 * freq_mhz.log10() + 32.44 + 20.0 * (dist_m.max(1.0) / 1000.0).log10()
}

/// Calculates maximum free-space link budget baseline following Recommendation
/// ITU-R P.525-2 ("Calculation of free-space attenuation"):
/// FSPL(dB) = 20*log10(d_km) + 20*log10(f_MHz) + 32.44.
///
/// Returns the budget in dB at 1 km: the distance term is left out and added by
/// [`free_space_snr_db`]. Uses boresight antenna gains (no pattern offset).
pub fn free_space_budget_db(
    src: &ResolvedNodeProfile,
    dst: &ResolvedNodeProfile,
    freq_mhz: f64,
) -> f64 {
    src.prediction_dbm() + dst.antenna_gain_dbi
        - dst.system_loss_db
        - dst.rx_sensitivity_dbm
        - free_space_path_loss_db(freq_mhz, 1000.0)
}

/// SNR at `dist_m` for a budget from [`free_space_budget_db`], with no terrain
/// and no clutter in the path.
///
/// Distances under a meter are clamped, matching how the coverage calculation
/// handles a cell sitting on top of its own node.
pub fn free_space_snr_db(budget_db: f64, dist_m: f64, pattern_db: f64) -> f64 {
    budget_db - 20.0 * (dist_m.max(1.0) / 1000.0).log10() + pattern_db
}

/// The best SNR `src` -> `dst` could possibly reach: free-space loss only, and
/// both antennas assumed to be looking straight at each other.
///
/// Terrain and land-cover obstructions only ever add loss on top of this, so a
/// pair that cannot clear the cutoff needs no further analysis or LiDAR data.
pub fn free_space_link_ceiling_db(
    src: &ResolvedNodeProfile,
    dst: &ResolvedNodeProfile,
    freq_mhz: f64,
    dist_m: f64,
) -> f64 {
    // `free_space_budget_db` uses boresight gains, so passing no pattern
    // offset keeps this the ceiling rather than the bearing-specific answer.
    free_space_snr_db(free_space_budget_db(src, dst, freq_mhz), dist_m, 0.0)
}

/// Whether a directed pair is worth evaluating at all.
///
/// Both directions are tested because the two ends can differ in power and
/// sensitivity, and the test has to agree with itself when an enumeration comes
/// back around the other way.
pub fn pair_clears_free_space_gate(
    src: &ResolvedNodeProfile,
    dst: &ResolvedNodeProfile,
    freq_mhz: f64,
    dist_m: f64,
    snr_marginal: f64,
) -> bool {
    let gate = snr_marginal - FREE_SPACE_GATE_MARGIN_DB;
    free_space_link_ceiling_db(src, dst, freq_mhz, dist_m) >= gate
        || free_space_link_ceiling_db(dst, src, freq_mhz, dist_m) >= gate
}

/// Whether the node types permit an RF link at all.
///
/// Markers are annotations, not radios. Two user nodes are both clients and
/// never link to each other.
pub fn node_types_can_link(src: &ResolvedNodeProfile, dst: &ResolvedNodeProfile) -> bool {
    use crate::graph::models::NodeType;
    if src.radio.colocated(dst.radio)
        || src.node_type == NodeType::Marker
        || dst.node_type == NodeType::Marker
    {
        return false;
    }
    !(src.node_type == NodeType::User && dst.node_type == NodeType::User)
}

/// Speed of light, m/s.
const C_M_PER_S: f64 = 299_792_458.0;

/// Wavelength in metres; frequencies below 0.001 MHz are clamped so the result stays finite.
pub fn wavelength_m(freq_mhz: f64) -> f64 {
    C_M_PER_S / (freq_mhz.max(0.001) * 1.0e6)
}

/// First Fresnel zone radius at a point `d1_m` from one end of a `d1+d2` path.
///
/// `F1 = sqrt(lambda * d1 * d2 / d)`. This is the radius of the ellipsoid that
/// carries the bulk of the energy between two terminals; obstacles inside it
/// affect the link even when the direct ray is geometrically clear.
pub fn fresnel_radius_m(freq_mhz: f64, d1_m: f64, d2_m: f64) -> f64 {
    let total = d1_m + d2_m;
    if !total.is_finite() || total <= 0.0 || d1_m < 0.0 || d2_m < 0.0 {
        return 0.0;
    }
    (wavelength_m(freq_mhz) * d1_m * d2_m / total)
        .max(0.0)
        .sqrt()
}

/// Widest point of the first Fresnel zone, which is the midpoint:
/// `0.5 * sqrt(lambda * d)`.
pub fn max_fresnel_radius_m(freq_mhz: f64, distance_m: f64) -> f64 {
    fresnel_radius_m(freq_mhz, distance_m / 2.0, distance_m / 2.0)
}

/// How many first-Fresnel radii a LiDAR corridor should span each side of the
/// direct path.
///
/// One radius is the physical minimum: inside it lies the energy the link
/// actually uses. A little margin beyond that catches reflectors just outside
/// the zone and absorbs terminal-position error, without paying for LiDAR that
/// cannot influence the answer.
pub const FRESNEL_CORRIDOR_FACTOR: f64 = 1.5;

/// Corridor half-width a link needs at this frequency and distance.
///
/// This matters far more at VHF than at microwave. At 911 MHz a 20 km link has
/// a 41 m first Fresnel radius and the 100 m default is generous. At 144 MHz
/// the same link has a 102 m radius, and that same default *clips the zone
/// carrying the signal* — the scene would be missing the terrain that decides
/// the result.
pub fn recommended_corridor_half_width_m(freq_mhz: f64, distance_m: f64) -> f64 {
    max_fresnel_radius_m(freq_mhz, distance_m) * FRESNEL_CORRIDOR_FACTOR
}

/// Whether a configured corridor contains the first Fresnel zone.
pub fn corridor_clears_fresnel(freq_mhz: f64, distance_m: f64, corridor_half_width_m: f64) -> bool {
    corridor_half_width_m >= max_fresnel_radius_m(freq_mhz, distance_m)
}

#[cfg(test)]
mod free_space_gate_tests {
    use super::*;
    use crate::graph::models::NodeProfile;

    fn node(lat: f64, lon: f64) -> ResolvedNodeProfile {
        NodeProfile {
            id: (lat * 100.0 + lon) as u32,
            lat,
            lon,
            tx_power_dbm: Some(30.0),
            antenna_gain_dbi: Some(6.0),
            system_loss_db: Some(2.0),
            rx_sensitivity_dbm: Some(-100.0),
            antenna_height_agl: Some(10.0),
            ..NodeProfile::default()
        }
        .resolve(None)
    }

    /// The gate assumes a real ITM result can never beat free space by more
    /// than [`FREE_SPACE_GATE_MARGIN_DB`]. ITM clamps its terrain attenuation
    /// at zero but then adds a median-deviation term that can go slightly
    /// negative, so the bound is empirical and worth pinning: if a future ITM
    /// change deepens the dip past the margin, the gate would start discarding
    /// links the full calculation would have kept.
    #[test]
    fn itm_never_beats_free_space_by_more_than_the_gate_margin() {
        for &dist_m in &[100.0, 1_000.0, 20_000.0, 80_000.0, 300_000.0f64] {
            for &height_m in &[1.0, 30.0, 300.0, 3_000.0f64] {
                for &freq_mhz in &[50.0, 145.0, 915.0, 5_800.0f64] {
                    // Flat sea-level ground is the least obstructed profile
                    // ITM will ever be handed, so it is where the model sits
                    // closest to open air.
                    let points = 60;
                    let profile = vec![0.0; points];
                    let step_m = dist_m / (points - 1) as f64;
                    let loss = crate::engine::propagation::calculate_path_loss(
                        freq_mhz, height_m, height_m, step_m, &profile,
                    )
                    .path_loss_db;
                    let free_space =
                        20.0 * (dist_m / 1000.0).log10() + 20.0 * freq_mhz.log10() + 32.44;
                    assert!(
                        loss > free_space - FREE_SPACE_GATE_MARGIN_DB,
                        "ITM came in {:.2} dB under free space at {dist_m} m, {height_m} m antennas, \
                         {freq_mhz} MHz, which exceeds the {FREE_SPACE_GATE_MARGIN_DB} dB gate margin",
                        free_space - loss,
                    );
                }
            }
        }
    }

    #[test]
    fn ceiling_ignores_which_way_the_antenna_points() {
        let src = node(47.6, -122.3);
        let mut dst = node(47.6, -121.3);
        dst.antenna_directional = true;
        dst.antenna_front_to_back_db = 25.0;
        // Aimed at nothing in particular, well off the path.
        dst.antenna_azimuth_deg = 180.0;

        let dist_m =
            crate::engine::terrain::haversine_distance_m(src.lat, src.lon, dst.lat, dst.lon);
        let ceiling = free_space_link_ceiling_db(&src, &dst, 915.0, dist_m);
        let aimed = {
            let mut aimed_dst = dst.clone();
            aimed_dst.antenna_azimuth_deg =
                crate::graph::models::bearing_deg(dst.lat, dst.lon, src.lat, src.lon);
            free_space_link_ceiling_db(&src, &aimed_dst, 915.0, dist_m)
        };
        assert!(
            (ceiling - aimed).abs() < 1e-9,
            "the ceiling must assume boresight, or re-aiming an antenna could turn a\
             previously skipped pair into a viable link without a recalculation"
        );
    }

    #[test]
    fn ceiling_falls_below_the_cutoff_for_an_out_of_state_node() {
        let seattle = node(47.6, -122.3);
        let denver = node(39.7, -104.99);
        let dist_m = crate::engine::terrain::haversine_distance_m(
            seattle.lat,
            seattle.lon,
            denver.lat,
            denver.lon,
        );

        // A default marginal cutoff. Nothing in this link budget reaches 1600 km
        // through open air, so the pair is skipped before any tile is touched.
        let cutoff = -10.0;
        assert!(free_space_link_ceiling_db(&seattle, &denver, 915.0, dist_m) < cutoff);
        assert!(free_space_link_ceiling_db(&denver, &seattle, 915.0, dist_m) < cutoff);

        // A neighbour a few km away still gets a real profile.
        let neighbour = node(47.65, -122.25);
        let near_m = crate::engine::terrain::haversine_distance_m(
            seattle.lat,
            seattle.lon,
            neighbour.lat,
            neighbour.lon,
        );
        assert!(free_space_link_ceiling_db(&seattle, &neighbour, 915.0, near_m) > cutoff);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::models::NodeType;

    fn node(id: &str, node_type: NodeType) -> ResolvedNodeProfile {
        ResolvedNodeProfile {
            radio: Default::default(),
            calibration: None,
            antenna_vertical_response: None,
            antenna_pattern: None,
            id: 1,
            name: id.to_string(),
            lat: 47.0,
            lon: -122.0,
            node_type,
            tx_power_dbm: 30.0,
            rx_sensitivity_dbm: -100.0,
            receiver_noise_figure_db: 6.0,
            noise_equivalent_bandwidth_hz: 125_000.0,
            equipment_configuration_id: "1".to_string(),
            noise_floor_mode: Default::default(),
            measured_noise_floors: Vec::new(),
            antenna_gain_dbi: 6.0,
            antenna_height_agl: 20.0,
            antenna_height_reference: crate::graph::models::HeightReference::Ground,
            system_loss_db: 1.0,
            antenna_directional: false,
            antenna_azimuth_deg: 0.0,
            antenna_azimuth_target_id: None,
            antenna_front_to_back_db: 20.0,
            antenna_elevation_deg: 0.0,
            coverage_range_m: None,
            coverage_resolution_m: 50.0,
            coverage_angular_resolution_deg: 1.0,
        }
    }

    #[test]
    fn markers_and_user_pairs_never_link() {
        let mesh = node("m", NodeType::Repeater);
        let marker = node("k", NodeType::Marker);
        let user_a = node("u1", NodeType::User);
        let user_b = node("u2", NodeType::User);
        assert!(node_types_can_link(&mesh, &user_a));
        assert!(!node_types_can_link(&mesh, &marker));
        assert!(!node_types_can_link(&marker, &mesh));
        assert!(!node_types_can_link(&user_a, &user_b));
    }

    #[test]
    fn a_pair_that_cannot_close_in_open_air_is_pruned() {
        let a = node("a", NodeType::Repeater);
        let b = node("b", NodeType::Repeater);
        assert!(pair_clears_free_space_gate(&a, &b, 911.0, 1_000.0, 5.0));
        assert!(!pair_clears_free_space_gate(
            &a,
            &b,
            911.0,
            5_000_000.0,
            5.0
        ));
    }

    #[test]
    fn the_gate_is_symmetric_for_asymmetric_ends() {
        // A high-power transmitter talking to a deaf receiver still clears the
        // gate in the direction that works.
        let mut loud = node("loud", NodeType::Repeater);
        loud.tx_power_dbm = 46.0;
        let mut deaf = node("deaf", NodeType::Repeater);
        deaf.rx_sensitivity_dbm = -60.0;
        deaf.tx_power_dbm = 0.0;
        assert_eq!(
            pair_clears_free_space_gate(&loud, &deaf, 911.0, 10_000.0, 5.0),
            pair_clears_free_space_gate(&deaf, &loud, 911.0, 10_000.0, 5.0)
        );
    }

    #[test]
    fn the_fresnel_zone_is_widest_at_the_midpoint_and_zero_at_the_ends() {
        let (freq, distance) = (911.0, 10_000.0);
        let midpoint = fresnel_radius_m(freq, 5_000.0, 5_000.0);
        assert!(midpoint > fresnel_radius_m(freq, 1_000.0, 9_000.0));
        assert_eq!(fresnel_radius_m(freq, 0.0, distance), 0.0);
        assert_eq!(fresnel_radius_m(freq, distance, 0.0), 0.0);
        assert!((max_fresnel_radius_m(freq, distance) - midpoint).abs() < 1e-9);
    }

    #[test]
    fn fresnel_radius_matches_the_closed_form() {
        // 0.5 * sqrt(lambda * d) at 911 MHz over 10 km.
        let expected = 0.5 * ((299.792_458 / 911.0) * 10_000.0f64).sqrt();
        assert!((max_fresnel_radius_m(911.0, 10_000.0) - expected).abs() < 1e-6);
    }

    #[test]
    fn vhf_needs_a_far_wider_corridor_than_the_microwave_default() {
        // The 100 m default is generous at 911 MHz and inadequate at 144 MHz:
        // this is the concrete reason a VHF user must not keep the default.
        assert!(corridor_clears_fresnel(911.0, 20_000.0, 100.0));
        assert!(!corridor_clears_fresnel(144.0, 20_000.0, 100.0));

        let uhf = recommended_corridor_half_width_m(911.0, 20_000.0);
        let vhf = recommended_corridor_half_width_m(144.0, 20_000.0);
        assert!(vhf > uhf * 2.0, "vhf {vhf} vs uhf {uhf}");
        assert!((60.0..=70.0).contains(&uhf), "uhf {uhf}");
        assert!((150.0..=160.0).contains(&vhf), "vhf {vhf}");
    }

    #[test]
    fn degenerate_geometry_yields_no_radius_rather_than_a_nan() {
        for (freq, distance) in [
            (911.0, 0.0),
            (911.0, f64::NAN),
            (0.0, 10_000.0),
            (911.0, f64::INFINITY),
        ] {
            let radius = max_fresnel_radius_m(freq, distance);
            assert!(!radius.is_nan(), "freq {freq} distance {distance}");
        }
    }
}
