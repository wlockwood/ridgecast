// Frozen copy of the original (pre-optimization) amateur-view implementation. Tests compare
// the worker-prepared `View`/palette against it for identical output; keep it unchanged.
#[derive(Clone, Copy)]
struct OriginalSiteScorePoint {
    lat: f64,
    lon: f64,
    score: f32,
}

struct OriginalSiteScoreTier {
    resolution_m: f64,
    lat_bucket_degrees: f64,
    buckets: std::collections::HashMap<(i32, i32), Vec<OriginalSiteScorePoint>>,
}

impl OriginalSiteScoreTier {
    fn longitude_bucket_degrees(&self, latitude_bucket: i32) -> f64 {
        let latitude = (latitude_bucket as f64 + 0.5) * self.lat_bucket_degrees;
        self.resolution_m / (111_320.0 * latitude.to_radians().cos().abs().max(0.01))
    }
}

pub(crate) struct OriginalSiteScoreLookup {
    tiers: Vec<OriginalSiteScoreTier>,
}

impl OriginalSiteScoreLookup {
    pub(crate) fn new(results: &[SiteFinderResult], overlays: &[SiteFinderResult]) -> Option<Self> {
        let mut tier_points = Vec::<(f64, Vec<OriginalSiteScorePoint>)>::new();
        for result in results.iter().chain(overlays.iter()) {
            if !result.resolution_m.is_finite()
                || result.resolution_m <= 0.0
                || !result.lat.is_finite()
                || !result.lon.is_finite()
                || !result.score.is_finite()
            {
                continue;
            }
            let tier = if let Some(tier) = tier_points
                .iter_mut()
                .find(|(resolution, _)| resolution.to_bits() == result.resolution_m.to_bits())
            {
                tier
            } else {
                tier_points.push((result.resolution_m, Vec::new()));
                tier_points.last_mut().unwrap()
            };
            tier.1.push(OriginalSiteScorePoint {
                lat: result.lat,
                lon: result.lon,
                score: result.score,
            });
        }
        if tier_points.is_empty() {
            return None;
        }
        let mut tiers = tier_points
            .into_iter()
            .map(|(resolution_m, points)| {
                let lat_bucket_degrees = resolution_m / 111_320.0;
                let longitude_bucket_degrees = |latitude_bucket: i32| {
                    let latitude = (latitude_bucket as f64 + 0.5) * lat_bucket_degrees;
                    resolution_m / (111_320.0 * latitude.to_radians().cos().abs().max(0.01))
                };
                let mut buckets =
                    std::collections::HashMap::<(i32, i32), Vec<OriginalSiteScorePoint>>::new();
                for point in points {
                    let latitude_bucket = (point.lat / lat_bucket_degrees).floor() as i32;
                    let longitude_bucket =
                        (point.lon / longitude_bucket_degrees(latitude_bucket)).floor() as i32;
                    buckets
                        .entry((longitude_bucket, latitude_bucket))
                        .or_default()
                        .push(point);
                }
                OriginalSiteScoreTier {
                    resolution_m,
                    lat_bucket_degrees,
                    buckets,
                }
            })
            .collect::<Vec<_>>();
        tiers.sort_by(|left, right| {
            left.resolution_m
                .partial_cmp(&right.resolution_m)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        Some(Self { tiers })
    }

    pub(crate) fn score(&self, lat: f64, lon: f64) -> Option<f32> {
        self.tiers.iter().find_map(|tier| {
            let latitude_bucket = (lat / tier.lat_bucket_degrees).floor() as i32;
            let mut nearest = None::<(f64, f32)>;
            for dy in -2..=2 {
                let candidate_latitude_bucket = latitude_bucket + dy;
                let longitude_bucket_degrees =
                    tier.longitude_bucket_degrees(candidate_latitude_bucket);
                let longitude_bucket = (lon / longitude_bucket_degrees).floor() as i32;
                for dx in -2..=2 {
                    let Some(points) = tier
                        .buckets
                        .get(&(longitude_bucket + dx, candidate_latitude_bucket))
                    else {
                        continue;
                    };
                    for point in points {
                        let distance = crate::engine::terrain::haversine_distance_m(
                            lat, lon, point.lat, point.lon,
                        );
                        if distance <= tier.resolution_m * 1.05
                            && nearest.is_none_or(|(best, _)| distance < best)
                        {
                            nearest = Some((distance, point.score));
                        }
                    }
                }
            }
            nearest.map(|(_, score)| score)
        })
    }
}

fn original_scores(
    markers: &[HamMarker],
    lookup: Option<&OriginalSiteScoreLookup>,
) -> (HashMap<Location, f32>, Vec<(f64, f64)>) {
    let loaded = markers
        .iter()
        .filter(|marker| marker.location_count == 1)
        .filter_map(|marker| {
            let location = (marker.lat.to_bits(), marker.lon.to_bits());
            lookup
                .and_then(|lookup| lookup.score(marker.lat, marker.lon))
                .map(|score| (location, score))
        })
        .collect::<HashMap<_, _>>();
    let mut desired: Vec<_> = markers
        .iter()
        .filter(|marker| marker.location_count == 1)
        .filter(|marker| !loaded.contains_key(&(marker.lat.to_bits(), marker.lon.to_bits())))
        .map(|marker| (marker.lat, marker.lon))
        .collect();
    let mut seen_locations = HashSet::with_capacity(desired.len());
    desired.retain(|(lat, lon)| seen_locations.insert((lat.to_bits(), lon.to_bits())));
    (loaded, desired)
}
fn original_links(
    markers: &[HamMarker],
    links: &[HamCandidateLink],
) -> (HashMap<Location, usize>, f32, f32) {
    let mut counts: HashMap<Location, usize> = HashMap::new();
    for link in links {
        let source_key = (link.source_lat.to_bits(), link.source_lon.to_bits());
        *counts.entry(source_key).or_insert(0) += 1;
        let target_key = (link.target_lat.to_bits(), link.target_lon.to_bits());
        *counts.entry(target_key).or_insert(0) += 1;
    }
    let mut min_count = usize::MAX;
    let mut max_count = 0usize;
    for marker in markers {
        let count = *counts
            .get(&(marker.lat.to_bits(), marker.lon.to_bits()))
            .unwrap_or(&0);
        min_count = min_count.min(count);
        max_count = max_count.max(count);
    }
    if min_count == usize::MAX {
        min_count = 0;
    }
    (counts, min_count as f32, max_count as f32)
}

fn original_site_finder_heat_color(
    score: f32,
    min_score: f32,
    max_score: f32,
    alpha: u8,
) -> egui::Color32 {
    let normalized = ((score - min_score) / (max_score - min_score)).clamp(0.0, 1.0);
    let (red, green) = if normalized < 0.5 {
        (255, (normalized * 2.0 * 255.0) as u8)
    } else {
        (((1.0 - normalized) * 2.0 * 255.0) as u8, 255)
    };
    egui::Color32::from_rgba_unmultiplied(red, green, 0, alpha)
}

fn original_ham_site_finder_color(score: f32) -> egui::Color32 {
    // One score contains 360 rays × 63 distance rings. Every ring contributes
    // from -0.1 (no link) through +1.0 (good link), so this absolute scale is
    // stable while results stream in and is shared by loaded and live scores.
    original_site_finder_heat_color(
        score,
        crate::engine::site_finder::SITE_SCORE_MIN,
        crate::engine::site_finder::SITE_SCORE_MAX,
        255,
    )
}

fn original_ham_license_class_color(operator_class: &str, grouped: bool) -> egui::Color32 {
    if grouped {
        return egui::Color32::from_rgb(105, 100, 165);
    }
    match operator_class.trim().to_ascii_uppercase().as_str() {
        "T" => egui::Color32::from_rgb(45, 145, 225),
        "G" => egui::Color32::from_rgb(50, 180, 95),
        "E" => egui::Color32::from_rgb(145, 85, 215),
        "A" => egui::Color32::from_rgb(230, 145, 55),
        "N" => egui::Color32::from_rgb(125, 135, 145),
        "P" => egui::Color32::from_rgb(35, 185, 195),
        _ => egui::Color32::from_rgb(115, 120, 130),
    }
}

struct OriginalPalette<'a> {
    mode: HamColorMode,
    loaded: &'a HashMap<Location, f32>,
    cached: &'a HashMap<Location, crate::engine::site_finder::SiteScoreBreakdown>,
    links: &'a Option<(HashMap<Location, usize>, f32, f32)>,
}
impl OriginalPalette<'_> {
    fn color(&self, marker: &HamMarker) -> egui::Color32 {
        match self.mode {
            crate::app::amateur_ui::HamColorMode::LicenseClass => original_ham_license_class_color(
                &marker.representative_operator_class,
                marker.license_count > 1,
            ),
            crate::app::amateur_ui::HamColorMode::SiteFinderScore => {
                if marker.location_count > 1 {
                    egui::Color32::from_rgb(105, 100, 165)
                } else {
                    self.loaded
                        .get(&(marker.lat.to_bits(), marker.lon.to_bits()))
                        .copied()
                        .or_else(|| {
                            self.cached
                                .get(&(marker.lat.to_bits(), marker.lon.to_bits()))
                                .map(|breakdown| breakdown.score)
                        })
                        .map(original_ham_site_finder_color)
                        .unwrap_or_else(|| egui::Color32::from_rgb(105, 115, 125))
                }
            }
            crate::app::amateur_ui::HamColorMode::LinkCount => {
                if let Some((counts, min_count, max_count)) = &self.links {
                    let count = *counts
                        .get(&(marker.lat.to_bits(), marker.lon.to_bits()))
                        .unwrap_or(&0) as f32;
                    original_site_finder_heat_color(count, *min_count, *max_count, 255)
                } else {
                    original_site_finder_heat_color(0.0, 0.0, 1.0, 255)
                }
            }
        }
    }
}
