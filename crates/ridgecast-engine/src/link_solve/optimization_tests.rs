//! Numerical checks against independently sampled directed paths.
use super::*;
use crate::engine::local_raster::{LocalRaster, LocalRasterSource, RasterRole};
use crate::engine::parallel::{LinkProfile, calculate_links_parallel_with_settings};
use crate::engine::propagation::{PropagationModel, PropagationSettings};
use crate::engine::terrain::{
    GeoPoint, ProfileSampling, RasterBounds, TerrainManagerConfig, TerrainStorage, TerrainTile,
};
use crate::graph::models::DirectedLink;
use crate::graph::models::{HeightReference, NodeProfile, NodeType, VerticalAntennaResponse};

struct Fixture {
    root: tempfile::TempDir,
    terrain: Arc<TerrainManager>,
    landcover: Arc<LandCoverManager>,
    population: Arc<PopulationManager>,
    nodes: Vec<ResolvedNodeProfile>,
}

impl Fixture {
    fn new() -> Self {
        let classes = (0..256)
            .flat_map(|row| (0..256).map(move |col| [42, 24, 71, 22][(col / 3 + row / 4) % 4]))
            .collect();
        Self::with_rasters(
            RasterBounds {
                south: 47.45,
                north: 47.55,
                west: -122.55,
                east: -122.45,
            },
            classes,
        )
    }

    fn with_rasters(bounds: RasterBounds, classes: Vec<u8>) -> Self {
        let root = tempfile::tempdir().unwrap();
        let source = LocalRasterSource {
            sha256: "a".repeat(64),
            name: "Sloped terrain with a transverse ridge".into(),
            original_path: root.path().join("slope.tif"),
            cached_path: root.path().join("slope.tif"),
            role: RasterRole::BareEarthDem,
            bounds,
            width: 65,
            height: 65,
            vertical_units: "m".into(),
            vertical_datum: "fixture".into(),
            vertical_offset_m: 0.0,
            enabled: true,
        };
        let terrain = Arc::new(TerrainManager::with_config_prepared(
            Some(root.path().join("terrain")),
            TerrainManagerConfig {
                local_dem_sources: vec![source.clone()],
                enable_3dep: false,
                enable_3dep_s3_mirror: false,
                enable_glo30: false,
                enable_legacy_skadi_fallback: false,
                ..Default::default()
            },
        ));
        let elevations = (0..65)
            .flat_map(|row| {
                (0..65).map(move |col| {
                    let ridge = 80.0 * (-((col as f32 - 31.0) / 5.0).powi(2)).exp();
                    250.0 + row as f32 * 1.3 + col as f32 * 0.7 + ridge
                })
            })
            .collect();
        terrain
            .local_source_store()
            .insert(LocalRaster {
                tile: Arc::new(TerrainTile {
                    bounds: source.bounds,
                    width: 65,
                    height: 65,
                    storage: TerrainStorage::Dense(elevations),
                }),
                source,
            })
            .unwrap();
        let landcover = Arc::new(LandCoverManager::new(Some(root.path().join("landcover"))));
        // Distinct forest, urban and open patches affect both endpoint clutter
        // and the per-receiver ambient floor. All requested cells are known.
        tiff::encoder::TiffEncoder::new(
            std::fs::File::create(landcover.cache_dir().join("nlcd_n47_w123.tif")).unwrap(),
        )
        .unwrap()
        .write_image::<tiff::encoder::colortype::Gray8>(256, 256, &classes)
        .unwrap();
        let population = Arc::new(PopulationManager::with_sources(
            Some(root.path().join("population")),
            Vec::new(),
        ));
        let nodes = [
            (
                11,
                47.478,
                -122.528,
                36.0,
                31.0,
                2.0,
                HeightReference::Ground,
            ),
            (
                7,
                47.513,
                -122.482,
                9.0,
                18.0,
                7.0,
                HeightReference::Surface,
            ),
            (
                23,
                47.531,
                -122.519,
                19.0,
                26.0,
                4.0,
                HeightReference::Ground,
            ),
        ]
        .into_iter()
        .enumerate()
        .map(
            |(index, (id, lat, lon, height, power, figure, reference))| {
                let mut node = NodeProfile::default().resolve(None);
                node.id = id;
                node.lat = lat;
                node.lon = lon;
                node.node_type = NodeType::Repeater;
                node.antenna_height_agl = height;
                node.antenna_height_reference = reference;
                node.tx_power_dbm = power;
                node.receiver_noise_figure_db = figure;
                node.noise_equivalent_bandwidth_hz = [125_000.0, 250_000.0, 62_500.0][index];
                node.antenna_gain_dbi = [8.0, 5.0, 2.0][index];
                node.system_loss_db = [1.0, 2.5, 0.5][index];
                node.antenna_directional = true;
                node.antenna_azimuth_deg = [75.0, 230.0, 160.0][index];
                node.antenna_front_to_back_db = [12.0, 20.0, 8.0][index];
                node.antenna_elevation_deg = [3.0, -2.0, 0.0][index];
                node.antenna_vertical_response =
                    Some(VerticalAntennaResponse::new(25.0, 30.0).unwrap());
                node
            },
        )
        .collect();
        Self {
            root,
            terrain,
            landcover,
            population,
            nodes,
        }
    }

    fn solve(
        &self,
        nodes: Vec<ResolvedNodeProfile>,
        model: PropagationModel,
        target: Option<NodeId>,
        cached: bool,
    ) -> (Vec<DirectedLink>, bool) {
        let (sender, receiver) = std::sync::mpsc::channel();
        LinkSolve {
            cache: cached
                .then(|| Arc::new(crate::engine::link_cache::LinkCache::new(self.root.path()))),
            nodes,
            target,
            frequency_mhz: 915.0,
            snr_marginal_db: -1000.0,
            ambient_noise: noise_config(),
            propagation: settings(model),
            land_cover_config: LandCoverConfig::default(),
            terrain: self.terrain.clone(),
            land_cover: self.landcover.clone(),
            population: self.population.clone(),
            lidar_storage: Default::default(),
            population_data_revision: 0,
            propagation_status: "directional regression".into(),
            cancel: None,
            saved_links: None,
        }
        .run(sender, Wake::noop());
        let mut links = Vec::new();
        let mut finished = false;
        let mut hit = false;
        for message in receiver.try_iter() {
            match message {
                CalcMessage::PartialResult(batch) => links.extend(batch),
                CalcMessage::Finished => finished = true,
                CalcMessage::Progress(_, _, status) => {
                    hit |= status.contains("cached network links")
                }
                _ => {}
            }
        }
        assert!(finished, "{model:?} must finish");
        (links, hit)
    }

    // This is the pre-optimization contract: sample each ordered path afresh,
    // then ask the existing engine kernels for that direction's loss and noise.
    // It deliberately does not call PreparedPath or the all-pairs helpers.
    fn directed_reference(
        &self,
        src: &ResolvedNodeProfile,
        dst: &ResolvedNodeProfile,
        model: PropagationModel,
    ) -> (f64, f64, f64, f64) {
        self.directed_reference_with_classes(src, dst, model, None)
    }

    fn directed_reference_with_classes(
        &self,
        src: &ResolvedNodeProfile,
        dst: &ResolvedNodeProfile,
        model: PropagationModel,
        class_override: Option<Vec<u8>>,
    ) -> (f64, f64, f64, f64) {
        let propagation = settings(model);
        let distance =
            crate::engine::terrain::haversine_distance_m(src.lat, src.lon, dst.lat, dst.lon);
        let count = ((distance / 30.0).ceil() as usize).clamp(10, 600);
        let terrain = self
            .terrain
            .sample_profile(
                &[
                    GeoPoint {
                        lat: src.lat,
                        lon: src.lon,
                    },
                    GeoPoint {
                        lat: dst.lat,
                        lon: dst.lon,
                    },
                ],
                ProfileSampling::Count(count),
                &|| true,
            )
            .unwrap();
        let terrain: Vec<_> = terrain
            .into_iter()
            .map(|point| point.sample.elevation_m.unwrap())
            .collect();
        let classes = class_override.unwrap_or_else(|| {
            self.landcover.generate_class_profile_cached_worker(
                src.lat, src.lon, dst.lat, dst.lon, count, None, 0,
            )
        });
        assert!(!classes.contains(&0));
        assert!(
            classes.windows(2).any(|pair| pair[0] != pair[1]),
            "each independent reference must traverse nonuniform clutter"
        );
        let lcc = LandCoverConfig::default();
        let clutter: Vec<_> = classes
            .iter()
            .map(|&class| lcc.clutter_height(class))
            .collect();
        let tx_height = src.height_agl_over(clutter[0]);
        let rx_height = dst.height_agl_over(clutter[count - 1]);
        let step = distance / (count - 1) as f64;
        let profile = LinkProfile {
            id: 0,
            freq_mhz: 915.0,
            tx_height_m: tx_height,
            rx_height_m: rx_height,
            tx_height_agl_m: tx_height,
            rx_height_agl_m: rx_height,
            step_m: step,
            elevation_profile: terrain.clone(),
            clutter_profile: Some(clutter.clone()),
            tx_clutter_m: clutter[0],
            rx_clutter_m: clutter[count - 1],
            tx_class: classes[0],
            rx_class: classes[count - 1],
            endpoints: Some([(src.lat, src.lon), (dst.lat, dst.lon)]),
        };
        let mut loss =
            calculate_links_parallel_with_settings(&[profile], &propagation)[0].path_loss_db;
        if propagation.uses_legacy_clutter_penalty() {
            loss += crate::engine::itm_dsm::clutter_excess_db_with_settings(
                &propagation,
                loss,
                &terrain,
                &clutter,
                &classes,
                crate::engine::itm_dsm::CanopyDensity::UNMEASURED,
                tx_height,
                rx_height,
                step,
                915.0,
                &lcc,
            );
        }
        let elevation = crate::graph::models::ray_elevation_deg(
            terrain[0] + tx_height,
            terrain[count - 1] + rx_height,
            distance,
        );
        let rsl = src.eirp_for_ray(
            crate::graph::models::bearing_deg(src.lat, src.lon, dst.lat, dst.lon),
            elevation,
        ) - loss
            + dst.gain_for_ray_dbi(
                crate::graph::models::bearing_deg(dst.lat, dst.lon, src.lat, src.lon),
                -elevation,
            )
            - dst.system_loss_db;
        let noise = crate::engine::ambient_noise::calculate_for_node(
            dst,
            915.0,
            &self.landcover,
            Some(&self.population),
            &noise_config(),
            None,
            0,
        )
        .effective_noise_floor_dbm;
        (loss, rsl, rsl - noise, noise)
    }
}

fn noise_config() -> AmbientNoiseConfig {
    AmbientNoiseConfig {
        local_radius_m: 150.0,
        context_radius_m: 400.0,
        population_blend: 0.0,
        ..Default::default()
    }
}

fn settings(model: PropagationModel) -> PropagationSettings {
    let mut settings = PropagationSettings {
        model,
        ..Default::default()
    };
    if model == PropagationModel::ItuRP1812Complete {
        settings.p1812_complete = Some(crate::engine::p1812_complete::P1812Settings {
            delta_n_n_per_km: Some(50.0),
            sea_level_refractivity_n: Some(320.0),
            radio_climatic_zone: Some(crate::engine::p1812_complete::RadioClimaticZone::Inland),
            coast_distance_tx_km: Some(5.0),
            coast_distance_rx_km: Some(30.0),
            ..Default::default()
        });
    }
    settings
}

fn assert_close(actual: f64, expected: f64, context: &str) {
    // Reversing coordinates changes the last few interpolation bits. This is
    // one hundred-millionth of a dB, well below displayed precision.
    assert!(
        actual.is_finite() && expected.is_finite() && (actual - expected).abs() <= 1e-8,
        "{context}: actual={actual:.15}, expected={expected:.15}, difference={:.12}",
        actual - expected
    );
}

#[test]
fn unordered_network_matches_fresh_directional_paths_and_persisted_results() {
    let _offline = crate::engine::download_tracker::TestOfflineScope::new();
    let fixture = Fixture::new();
    for model in PropagationModel::ALL {
        let (network, hit) = fixture.solve(fixture.nodes.clone(), model, None, true);
        assert!(!hit);
        let order: Vec<_> = network
            .iter()
            .map(|link| (link.source_id, link.target_id))
            .collect();
        assert_eq!(
            order,
            vec![(11, 7), (11, 23), (7, 11), (7, 23), (23, 11), (23, 7)],
            "{model:?}"
        );
        for link in &network {
            let src = fixture
                .nodes
                .iter()
                .find(|node| node.id == link.source_id)
                .unwrap();
            let dst = fixture
                .nodes
                .iter()
                .find(|node| node.id == link.target_id)
                .unwrap();
            let (loss, rsl, snr, noise) = fixture.directed_reference(src, dst, model);
            let context = format!("{model:?} {} -> {}", src.id, dst.id);
            assert_close(link.path_loss_db, loss, &format!("{context} loss"));
            assert_close(link.rsl_dbm, rsl, &format!("{context} RSL"));
            assert_close(link.snr_db, snr, &format!("{context} SNR"));
            assert_close(
                link.receiver_noise
                    .as_ref()
                    .unwrap()
                    .effective_noise_floor_dbm,
                noise,
                &format!("{context} noise"),
            );
        }
        assert!(
            (network[0].snr_db - network[2].snr_db).abs() > 1.0,
            "fixture must exercise asymmetric budgets"
        );
        assert!(
            (network[0]
                .receiver_noise
                .as_ref()
                .unwrap()
                .effective_noise_floor_dbm
                - network[2]
                    .receiver_noise
                    .as_ref()
                    .unwrap()
                    .effective_noise_floor_dbm)
                .abs()
                > 1.0
        );
        let (repeat, hit) = fixture.solve(fixture.nodes.clone(), model, None, true);
        assert!(hit, "{model:?} repeat must reuse persisted results");
        assert_eq!(
            serde_json::to_value(&network).unwrap(),
            serde_json::to_value(&repeat).unwrap()
        );
        let (targeted, _) = fixture.solve(fixture.nodes.clone(), model, Some(7), false);
        let expected: Vec<_> = network
            .iter()
            .filter(|link| link.source_id == 7 || link.target_id == 7)
            .cloned()
            .collect();
        assert_eq!(
            targeted
                .iter()
                .map(|link| (link.source_id, link.target_id))
                .collect::<Vec<_>>(),
            vec![(11, 7), (7, 11), (7, 23), (23, 7)]
        );
        for (actual, expected) in targeted.iter().zip(expected) {
            assert_close(actual.path_loss_db, expected.path_loss_db, "targeted loss");
            assert_close(actual.snr_db, expected.snr_db, "targeted SNR");
        }
        // Force every formerly reversed path to become a fresh forward path in
        // another solve, independent of the network's unordered pair context.
        for (a, b) in [(1, 0), (2, 0), (2, 1)] {
            let (pair, hit) = fixture.solve(
                vec![fixture.nodes[a].clone(), fixture.nodes[b].clone()],
                model,
                None,
                false,
            );
            assert!(!hit);
            assert_eq!(pair.len(), 2);
            for actual in pair {
                let expected = network
                    .iter()
                    .find(|link| {
                        link.source_id == actual.source_id && link.target_id == actual.target_id
                    })
                    .unwrap();
                assert_close(
                    actual.path_loss_db,
                    expected.path_loss_db,
                    "independent reversed pair loss",
                );
                assert_close(
                    actual.snr_db,
                    expected.snr_db,
                    "independent reversed pair SNR",
                );
            }
        }
    }
}

#[test]
fn reversed_link_resamples_categorical_boundaries_in_its_own_direction() {
    let _offline = crate::engine::download_tracker::TestOfflineScope::new();
    let classes = (0..256)
        .flat_map(|_| (0..256).map(|column| if column < 55 { 42 } else { 24 }))
        .collect();
    let mut fixture = Fixture::with_rasters(
        RasterBounds {
            south: 47.0,
            north: 48.0,
            west: -123.0,
            east: -122.0,
        },
        classes,
    );
    // The southern terminal's ambient-noise circle crosses latitude 47;
    // provide that neighbouring tile so this fixture needs no acquisition.
    tiff::encoder::TiffEncoder::new(
        std::fs::File::create(fixture.landcover.cache_dir().join("nlcd_n46_w123.tif")).unwrap(),
    )
    .unwrap()
    .write_image::<tiff::encoder::colortype::Gray8>(256, 256, &vec![42; 256 * 256])
    .unwrap();
    fixture.nodes.truncate(2);
    fixture.nodes[0].lat = 47.0;
    fixture.nodes[0].lon = -122.790793006888;
    fixture.nodes[1].lat = 47.0623;
    fixture.nodes[1].lon = -122.78073356382635;
    let a = &fixture.nodes[0];
    let b = &fixture.nodes[1];
    let count = ((crate::engine::terrain::haversine_distance_m(a.lat, a.lon, b.lat, b.lon) / 30.0)
        .ceil() as usize)
        .clamp(10, 600);
    assert_eq!(count, 233);
    let forward = fixture
        .landcover
        .generate_class_profile_cached_worker(a.lat, a.lon, b.lat, b.lon, count, None, 0);
    let reverse = fixture
        .landcover
        .generate_class_profile_cached_worker(b.lat, b.lon, a.lat, a.lon, count, None, 0);
    // At exactly this cell edge the two interpolation directions differ by
    // floating-point rounding: forward column 55, reverse column 54. The
    // categorical difference is real even though coordinates nearly coincide.
    assert_eq!(forward[130], 24);
    assert_eq!(reverse[count - 1 - 130], 42);
    let blindly_reversed: Vec<_> = forward.into_iter().rev().collect();
    let mut numerically_sensitive = false;
    for model in [
        PropagationModel::ItmLongleyRice,
        PropagationModel::ItuRP1812Complete,
    ] {
        let (network, _) = fixture.solve(fixture.nodes.clone(), model, None, false);
        assert_eq!(network.len(), 2);
        let actual = network.iter().find(|link| link.source_id == b.id).unwrap();
        let (loss, rsl, snr, _) = fixture.directed_reference(b, a, model);
        let blind =
            fixture.directed_reference_with_classes(b, a, model, Some(blindly_reversed.clone()));
        numerically_sensitive |= (blind.0 - loss).abs() > 1e-8;
        assert_close(
            actual.path_loss_db,
            loss,
            &format!("{model:?} categorical-boundary reverse loss"),
        );
        assert_close(actual.rsl_dbm, rsl, "categorical-boundary reverse RSL");
        assert_close(actual.snr_db, snr, "categorical-boundary reverse SNR");
    }
    assert!(
        numerically_sensitive,
        "the categorical boundary must change at least one model's predicted loss"
    );
}
