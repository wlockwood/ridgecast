//! Session-scoped link styling, shared by the map and image export.

use super::LinkViewMode;
use super::background_cache::LatestCache;
use super::ui::score_color_fraction;
use crate::analysis::jobs::CancellationToken;
use crate::graph::connectivity::ConnectivityScores;
use crate::graph::models::{DirectedLink, NodeId, NodeProfile};
use crate::graph::routing::MeshNetwork;
use egui::Color32;
use std::collections::HashSet;
use std::sync::{Arc, Weak, mpsc};

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ModeSettings {
    pub min_distance_m: f64,
    pub max_distance_m: f64,
    pub min_margin_db: f64,
    pub relative: bool,
    pub smooth: bool,
    pub low: Color32,
    pub middle: Color32,
    pub high: Color32,
    pub marginal: Color32,
    pub color_min_db: f64,
    pub color_max_db: f64,
    pub distance_full_scale_m: f64,
    pub minimum_score: f64,
    pub score_full_scale: f64,
}

impl Default for ModeSettings {
    fn default() -> Self {
        Self {
            min_distance_m: 0.0,
            max_distance_m: 20_100_000.0,
            min_margin_db: -100.0,
            relative: true,
            smooth: false,
            low: Color32::from_rgb(200, 0, 0),
            middle: Color32::from_rgb(200, 200, 0),
            high: Color32::from_rgb(0, 200, 0),
            marginal: Color32::from_rgb(255, 100, 0),
            color_min_db: 0.0,
            color_max_db: 20.0,
            distance_full_scale_m: 50_000.0,
            minimum_score: 0.0,
            score_full_scale: 100.0,
        }
    }
}

impl ModeSettings {
    pub fn fortuity_defaults() -> Self {
        Self {
            min_distance_m: crate::app::units::UnitSystem::METERS_PER_MILE,
            max_distance_m: crate::graph::models::FORTUITY_FULL_DISTANCE_M,
            min_margin_db: 0.0,
            ..Self::default()
        }
    }

    pub fn accepts(&self, distance_m: f64, margin_db: f64, global_min_db: f64) -> bool {
        distance_m.is_finite()
            && margin_db.is_finite()
            && global_min_db.is_finite()
            && distance_m >= self.min_distance_m
            && distance_m <= self.max_distance_m
            && margin_db >= self.min_margin_db.max(global_min_db)
    }

    pub fn ramp(&self, fraction: f64) -> Color32 {
        let t = if fraction.is_finite() {
            fraction.clamp(0.0, 1.0)
        } else {
            0.0
        };
        let (a, b, t) = if t <= 0.5 {
            (self.low, self.middle, t * 2.0)
        } else {
            (self.middle, self.high, (t - 0.5) * 2.0)
        };
        let mix = |a: u8, b: u8| (f64::from(a) + (f64::from(b) - f64::from(a)) * t).round() as u8;
        Color32::from_rgb(mix(a.r(), b.r()), mix(a.g(), b.g()), mix(a.b(), b.b()))
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct FortuityScale {
    pub distance_m: f64,
    pub margin_db: f64,
}

impl Default for FortuityScale {
    fn default() -> Self {
        Self {
            distance_m: crate::graph::models::FORTUITY_FULL_DISTANCE_M,
            margin_db: 30.0,
        }
    }
}

impl FortuityScale {
    /// A styling heuristic, not a propagation model or a reliability probability.
    /// Multiplying normalized *dB margins* is intentional; converting dB to linear
    /// power would define a different, exponentially margin-weighted ranking.
    pub fn score(self, distance_m: f64, margin_db: f64) -> f64 {
        if ![distance_m, margin_db, self.distance_m, self.margin_db]
            .iter()
            .all(|v| v.is_finite())
            || self.distance_m <= 0.0
            || self.margin_db <= 0.0
        {
            return 0.0;
        }
        (distance_m / self.distance_m).clamp(0.0, 1.0)
            * (margin_db / self.margin_db).clamp(0.0, 1.0)
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct ColorRange {
    min: f64,
    span: f64,
}

impl ColorRange {
    pub fn from_values(values: impl IntoIterator<Item = f64>) -> Self {
        let (min, max) = values
            .into_iter()
            .filter(|v| v.is_finite())
            .fold((f64::INFINITY, f64::NEG_INFINITY), |(min, max), value| {
                (min.min(value), max.max(value))
            });
        if !min.is_finite() {
            return Self {
                min: 0.0,
                span: 0.0,
            };
        }
        Self {
            min,
            span: if max > min { max - min } else { 1.0 },
        }
    }

    pub fn fraction(self, value: f64) -> f64 {
        if value.is_finite() && self.span > 0.0 {
            ((value - self.min) / self.span).clamp(0.0, 1.0)
        } else {
            0.0
        }
    }
}

struct CachedLinkDistances {
    identity: crate::graph::routing::NodeListIdentity,
    topology_revision: u64,
    distances_m: Arc<Vec<f64>>,
}

struct LinkStyleStamp {
    graph: crate::graph::routing::NodeListIdentity,
    topology_revision: u64,
    link_count: usize,
    threshold: u64,
    settings: ModeSettings,
    fortuity: Option<FortuityScale>,
    connectivity: Option<Weak<ConnectivityScores>>,
}

impl LinkStyleStamp {
    fn matches(&self, other: &Self) -> bool {
        self.same_filters(other)
            && self.graph == other.graph
            && self.topology_revision == other.topology_revision
            && match (&self.connectivity, &other.connectivity) {
                (Some(one), Some(other)) => one.ptr_eq(other),
                (None, None) => true,
                _ => false,
            }
    }

    fn same_filters(&self, other: &Self) -> bool {
        self.link_count == other.link_count
            && self.threshold == other.threshold
            && self.settings == other.settings
            && self.fortuity == other.fortuity
    }
}

#[derive(Default)]
struct StyledLinkCache {
    stamp: Option<LinkStyleStamp>,
    generation: u64,
    ready: Option<Arc<StyledLinks>>,
    worker: LatestCache<u64, StyledLinks>,
}

pub(crate) struct StyledLink {
    pub source_id: NodeId,
    pub target_id: NodeId,
    pub color: Color32,
}

pub(crate) struct StyledLinks {
    pub links: Vec<StyledLink>,
    pub range: ColorRange,
    distances_m: Arc<Vec<f64>>,
}

impl StyledLinks {
    pub(crate) fn in_paint_order<'a>(
        &'a self,
        selected: &'a HashSet<NodeId>,
    ) -> impl Iterator<Item = &'a StyledLink> {
        let touches_selection = |link: &&StyledLink| {
            selected.contains(&link.source_id) || selected.contains(&link.target_id)
        };
        self.links
            .iter()
            .filter(move |link| !touches_selection(link))
            .chain(
                self.links
                    .iter()
                    .take(if selected.is_empty() {
                        0
                    } else {
                        self.links.len()
                    })
                    .filter(touches_selection),
            )
    }
}

pub(crate) struct LinkDisplaySettings {
    pub fade_margin: ModeSettings,
    pub distance: ModeSettings,
    pub fortuity: ModeSettings,
    pub potential: ModeSettings,
    pub fortuity_scale: FortuityScale,
    pub window_open: bool,
    pub potential_section_open: bool,
    pub reset_sections: bool,
    pub hop_retention: f64,
    distance_cache: std::cell::RefCell<Option<CachedLinkDistances>>,
    style_cache: [std::cell::RefCell<StyledLinkCache>; 4],
    scene_style_cache: [std::cell::RefCell<StyledLinkCache>; 4],
}

impl Default for LinkDisplaySettings {
    fn default() -> Self {
        Self {
            fade_margin: ModeSettings::default(),
            distance: ModeSettings::default(),
            fortuity: ModeSettings::fortuity_defaults(),
            potential: ModeSettings::default(),
            fortuity_scale: FortuityScale::default(),
            window_open: false,
            potential_section_open: false,
            reset_sections: false,
            hop_retention: 0.5,
            distance_cache: std::cell::RefCell::new(None),
            style_cache: Default::default(),
            scene_style_cache: Default::default(),
        }
    }
}

pub(crate) struct DisplayLink<'a> {
    pub link: &'a DirectedLink,
    pub source: &'a NodeProfile,
    pub target: &'a NodeProfile,
    pub color: Color32,
}

pub(crate) struct DisplayLinks<'a> {
    pub links: Vec<DisplayLink<'a>>,
    pub range: ColorRange,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LinkStyleScene {
    Flat { moving_node: bool },
    Terrain,
}

struct LinkPreparation<'a> {
    cancel: &'a CancellationToken,
    canonical: bool,
}

impl LinkDisplaySettings {
    pub fn reset_mode(&mut self, mode: LinkViewMode) {
        match mode {
            LinkViewMode::FadeMargin => self.fade_margin = ModeSettings::default(),
            LinkViewMode::Distance => self.distance = ModeSettings::default(),
            LinkViewMode::Fortuity => {
                self.fortuity = ModeSettings::fortuity_defaults();
                self.fortuity_scale = FortuityScale::default();
            }
            LinkViewMode::ConnectivityPotential => {
                self.potential = ModeSettings::default();
                self.hop_retention = 0.5;
            }
            LinkViewMode::Hidden => {}
        }
    }

    pub fn mode(&self, mode: LinkViewMode) -> &ModeSettings {
        match mode {
            LinkViewMode::FadeMargin | LinkViewMode::Hidden => &self.fade_margin,
            LinkViewMode::Distance => &self.distance,
            LinkViewMode::Fortuity => &self.fortuity,
            LinkViewMode::ConnectivityPotential => &self.potential,
        }
    }

    fn ensure_distance_cache(&self, mesh: &MeshNetwork, cancel: &CancellationToken) -> bool {
        let identity = mesh.node_list_identity();
        let topology_revision = mesh.topology_revision();
        let link_count = mesh.link_count();
        let mut cache = self.distance_cache.borrow_mut();
        let valid = cache.as_ref().is_some_and(|cached| {
            cached.identity == identity
                && cached.topology_revision == topology_revision
                && cached.distances_m.len() == link_count
        });
        if valid {
            return true;
        }
        let mut distances_m = Vec::with_capacity(link_count);
        for (index, link) in mesh.links().enumerate() {
            if index.is_multiple_of(1024) && cancel.is_canceled() {
                return false;
            }
            distances_m.push(
                match (mesh.get_node(link.source_id), mesh.get_node(link.target_id)) {
                    (Some(source), Some(target)) => crate::engine::terrain::haversine_distance_m(
                        source.lat, source.lon, target.lat, target.lon,
                    ),
                    _ => f64::NAN,
                },
            );
        }
        *cache = Some(CachedLinkDistances {
            identity,
            topology_revision,
            distances_m: Arc::new(distances_m),
        });
        true
    }

    pub fn color(
        &self,
        mode: LinkViewMode,
        distance_m: f64,
        margin_db: f64,
        range: ColorRange,
    ) -> Color32 {
        let settings = self.mode(mode);
        match mode {
            LinkViewMode::ConnectivityPotential => egui::Color32::from_gray(140),
            LinkViewMode::FadeMargin | LinkViewMode::Hidden => {
                let t = ((margin_db - settings.color_min_db)
                    / (settings.color_max_db - settings.color_min_db).max(0.001))
                .clamp(0.0, 1.0);
                if settings.smooth {
                    settings.ramp(t)
                } else if t >= 1.0 {
                    settings.high
                } else if t >= 0.5 {
                    settings.middle
                } else if t > 0.0 {
                    settings.marginal
                } else {
                    settings.low
                }
            }
            LinkViewMode::Distance => {
                let t = if settings.relative {
                    range.fraction(distance_m)
                } else {
                    distance_m / settings.distance_full_scale_m.max(1.0)
                };
                settings.ramp(t)
            }
            LinkViewMode::Fortuity => {
                let score = self.fortuity_scale.score(distance_m, margin_db);
                let t = if settings.relative {
                    range.fraction(score)
                } else {
                    score
                };
                settings.ramp(score_color_fraction(t))
            }
        }
    }

    pub fn potential_color(&self, score: Option<f64>, range: ColorRange) -> Color32 {
        let Some(score) = score else {
            return Color32::from_gray(140);
        };
        let t = if self.potential.relative {
            range.fraction(score)
        } else {
            score / self.potential.score_full_scale.max(1.0)
        };
        self.potential.ramp(score_color_fraction(t))
    }

    /// Shares an ordered style snapshot between map rendering and settings. Large rebuilds
    /// run on a worker, with at most one worker per mode and no graph retained on a cache hit.
    pub(crate) fn styled_links(
        &self,
        mesh: &MeshNetwork,
        mode: LinkViewMode,
        threshold: f64,
        connectivity: Option<&Arc<ConnectivityScores>>,
        moving_node: bool,
        ctx: &egui::Context,
    ) -> Option<Arc<StyledLinks>> {
        self.styled_links_for_scene(
            mesh,
            mode,
            threshold,
            connectivity,
            LinkStyleScene::Flat { moving_node },
            ctx,
        )
    }

    pub(crate) fn styled_links_3d(
        &self,
        mesh: &MeshNetwork,
        mode: LinkViewMode,
        threshold: f64,
        connectivity: Option<&Arc<ConnectivityScores>>,
        ctx: &egui::Context,
    ) -> Option<Arc<StyledLinks>> {
        self.styled_links_for_scene(
            mesh,
            mode,
            threshold,
            connectivity,
            LinkStyleScene::Terrain,
            ctx,
        )
    }

    fn styled_links_for_scene(
        &self,
        mesh: &MeshNetwork,
        mode: LinkViewMode,
        threshold: f64,
        connectivity: Option<&Arc<ConnectivityScores>>,
        scene: LinkStyleScene,
        ctx: &egui::Context,
    ) -> Option<Arc<StyledLinks>> {
        if mode == LinkViewMode::Hidden {
            return None;
        }
        // Limit inline cold-start work so the first small-network map draws immediately.
        const INLINE_LINK_LIMIT: usize = 512;
        let connectivity = connectivity.filter(|_| mode == LinkViewMode::ConnectivityPotential);
        let stamp = LinkStyleStamp {
            graph: mesh.node_list_identity(),
            topology_revision: mesh.topology_revision(),
            link_count: mesh.link_count(),
            threshold: threshold.to_bits(),
            settings: self.mode(mode).clone(),
            fortuity: (mode == LinkViewMode::Fortuity).then_some(self.fortuity_scale),
            connectivity: connectivity.map(Arc::downgrade),
        };
        let canonical = scene == LinkStyleScene::Terrain;
        let cache = if canonical {
            &self.scene_style_cache
        } else {
            &self.style_cache
        };
        let mut entry = cache[mode as usize].borrow_mut();
        let same = entry
            .stamp
            .as_ref()
            .is_some_and(|current| current.matches(&stamp));
        if same && entry.ready.is_some() {
            return entry.ready.clone();
        }
        if matches!(scene, LinkStyleScene::Flat { moving_node: true }) {
            // Motion changes the topology revision every frame. Keep the last matching
            // display while endpoints are projected at their new positions and pause workers
            // so a drag doesn't repeatedly trigger a full graph copy-on-write.
            entry
                .worker
                .update_with(None, |_, _| unreachable!("no requested cache key"));
            let retained = entry.ready.clone().filter(|_| {
                entry
                    .stamp
                    .as_ref()
                    .is_some_and(|previous| previous.same_filters(&stamp))
            });
            if retained.is_some() || stamp.link_count > INLINE_LINK_LIMIT {
                return retained;
            }
        }
        if !same {
            if let Some(previous) = entry.ready.take() {
                rayon::spawn(move || drop(previous));
            }
            entry.stamp = Some(stamp);
            entry.generation = entry.generation.wrapping_add(1);
        }
        if mesh.link_count() <= INLINE_LINK_LIMIT {
            entry
                .worker
                .update_with(None, |_, _| unreachable!("no requested cache key"));
            entry.ready = self
                .capture_styles(
                    mesh,
                    mode,
                    threshold,
                    connectivity.map(Arc::as_ref),
                    LinkPreparation {
                        cancel: &CancellationToken::default(),
                        canonical,
                    },
                )
                .map(Arc::new);
            return entry.ready.clone();
        }

        let generation = entry.generation;
        let result = entry.worker.update_with(Some(generation), |_, cancel| {
            let source = mesh.node_list_source();
            let settings = self.mode(mode).clone();
            let fortuity_scale = self.fortuity_scale;
            let connectivity = connectivity.cloned();
            let wake = super::repaint_wake(ctx);
            let cached_distances = self
                .distance_cache
                .borrow()
                .as_ref()
                .filter(|cache| {
                    cache.identity == mesh.node_list_identity()
                        && cache.topology_revision == mesh.topology_revision()
                })
                .map(|cache| cache.distances_m.clone());
            let (tx, rx) = mpsc::channel();
            std::thread::spawn(move || {
                let snapshot = source.into_mesh();
                let mut style = LinkDisplaySettings::default();
                *match mode {
                    LinkViewMode::FadeMargin => &mut style.fade_margin,
                    LinkViewMode::Distance => &mut style.distance,
                    LinkViewMode::Fortuity => &mut style.fortuity,
                    LinkViewMode::ConnectivityPotential => &mut style.potential,
                    LinkViewMode::Hidden => {
                        unreachable!("hidden mode is handled before preparing style")
                    }
                } = settings;
                style.fortuity_scale = fortuity_scale;
                if let Some(distances_m) = cached_distances {
                    *style.distance_cache.get_mut() = Some(CachedLinkDistances {
                        identity: snapshot.node_list_identity(),
                        topology_revision: snapshot.topology_revision(),
                        distances_m,
                    });
                }
                let result = style.capture_styles(
                    &snapshot,
                    mode,
                    threshold,
                    connectivity.as_deref(),
                    LinkPreparation {
                        cancel: &cancel,
                        canonical,
                    },
                );
                drop(snapshot);
                let _ = tx.send(result);
                wake.notify();
            });
            rx
        });
        if let Some(result) = result {
            let retired = self.distance_cache.replace(Some(CachedLinkDistances {
                identity: mesh.node_list_identity(),
                topology_revision: mesh.topology_revision(),
                distances_m: result.distances_m.clone(),
            }));
            if let Some(retired) = retired {
                rayon::spawn(move || drop(retired));
            }
            entry.ready = Some(result);
        }
        entry.ready.clone()
    }

    fn capture_styles(
        &self,
        mesh: &MeshNetwork,
        mode: LinkViewMode,
        threshold: f64,
        connectivity: Option<&ConnectivityScores>,
        options: LinkPreparation<'_>,
    ) -> Option<StyledLinks> {
        let prepared = self.prepare_cancellable(
            mesh,
            mode,
            threshold,
            &HashSet::new(),
            connectivity,
            options,
        )?;
        let distances_m = self.distance_cache.borrow().as_ref()?.distances_m.clone();
        let links = prepared
            .links
            .into_iter()
            .map(|link| StyledLink {
                source_id: link.link.source_id,
                target_id: link.link.target_id,
                color: link.color,
            })
            .collect();
        Some(StyledLinks {
            links,
            range: prepared.range,
            distances_m,
        })
    }

    /// Compute each metric once. Partition in linear time so every selected-node
    /// link (and its halo) is painted after all unrelated links, including export.
    pub fn prepare<'a>(
        &self,
        mesh: &'a MeshNetwork,
        mode: LinkViewMode,
        threshold: f64,
        selected: &HashSet<NodeId>,
        connectivity: Option<&ConnectivityScores>,
    ) -> DisplayLinks<'a> {
        self.prepare_cancellable(
            mesh,
            mode,
            threshold,
            selected,
            connectivity,
            LinkPreparation {
                cancel: &CancellationToken::default(),
                canonical: false,
            },
        )
        .expect("an unset cancellation token cannot cancel link preparation")
    }

    fn prepare_cancellable<'a>(
        &self,
        mesh: &'a MeshNetwork,
        mode: LinkViewMode,
        threshold: f64,
        selected: &HashSet<NodeId>,
        connectivity: Option<&ConnectivityScores>,
        options: LinkPreparation<'_>,
    ) -> Option<DisplayLinks<'a>> {
        let LinkPreparation { cancel, canonical } = options;
        if mode == LinkViewMode::Hidden {
            return Some(DisplayLinks {
                links: Vec::new(),
                range: ColorRange::from_values([]),
            });
        }
        if !self.ensure_distance_cache(mesh, cancel) {
            return None;
        }
        let distance_cache = self.distance_cache.borrow();
        let cached_distances = distance_cache
            .as_ref()
            .expect("distance cache populated for current mesh");
        let settings = self.mode(mode);
        let mut latest_by_pair = std::collections::HashMap::new();
        if canonical {
            for (index, link) in mesh.links().enumerate() {
                if index.is_multiple_of(1024) && cancel.is_canceled() {
                    return None;
                }
                latest_by_pair.insert((link.source_id, link.target_id), link);
            }
        }
        let eligible: Vec<_> = mesh
            .links()
            .zip(cached_distances.distances_m.iter().copied())
            .enumerate()
            .take_while(|(index, _)| !index.is_multiple_of(1024) || !cancel.is_canceled())
            .map(|(_, entry)| entry)
            .filter_map(|(link, distance)| {
                if canonical
                    && !std::ptr::eq(latest_by_pair[&(link.source_id, link.target_id)], link)
                {
                    return None;
                }
                let source = mesh.get_node(link.source_id)?;
                let target = mesh.get_node(link.target_id)?;
                if source.hidden || target.hidden {
                    return None;
                }
                if mode == LinkViewMode::ConnectivityPotential
                    && let Some(scores) = connectivity
                    && scores.link(link.source_id, link.target_id)?.score < settings.minimum_score
                {
                    return None;
                }
                let accepts = if mode == LinkViewMode::ConnectivityPotential {
                    distance.is_finite()
                        && link.snr_db.is_finite()
                        && threshold.is_finite()
                        && link.snr_db >= threshold
                } else {
                    settings.accepts(distance, link.snr_db, threshold)
                };
                accepts.then_some((link, source, target, distance))
            })
            .collect();
        if cancel.is_canceled() {
            return None;
        }
        let range = ColorRange::from_values(eligible.iter().map(|(link, _, _, distance)| {
            if mode == LinkViewMode::ConnectivityPotential {
                connectivity
                    .and_then(|scores| scores.link(link.source_id, link.target_id))
                    .map_or(f64::NAN, |value| value.score)
            } else if mode == LinkViewMode::Fortuity {
                self.fortuity_scale.score(*distance, link.snr_db)
            } else {
                *distance
            }
        }));
        let mut ordinary = Vec::with_capacity(eligible.len());
        let mut highlighted = Vec::new();
        for (index, (link, source, target, distance)) in eligible.into_iter().enumerate() {
            if index.is_multiple_of(1024) && cancel.is_canceled() {
                return None;
            }
            let item = DisplayLink {
                link,
                source,
                target,
                color: if mode == LinkViewMode::ConnectivityPotential {
                    self.potential_color(
                        connectivity
                            .and_then(|scores| scores.link(link.source_id, link.target_id))
                            .map(|value| value.score),
                        range,
                    )
                } else {
                    self.color(mode, distance, link.snr_db, range)
                },
            };
            if selected.contains(&link.source_id) || selected.contains(&link.target_id) {
                highlighted.push(item);
            } else {
                ordinary.push(item);
            }
        }
        ordinary.extend(highlighted);
        Some(DisplayLinks {
            links: ordinary,
            range,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn network() -> MeshNetwork {
        let mut mesh = MeshNetwork::new();
        for (id, lat, hidden) in [
            (1, 0.0, false),
            (2, 0.1, false),
            (3, 0.2, false),
            (4, 20.0, true),
        ] {
            mesh.add_node(NodeProfile {
                id,
                lat,
                hidden,
                ..Default::default()
            });
        }
        for (source_id, target_id, snr_db) in [
            (1, 2, 15.0),
            (2, 1, 20.0),
            (2, 3, 10.0),
            (3, 2, f64::NAN),
            (1, 4, 100.0),
        ] {
            mesh.add_link(DirectedLink {
                source_id,
                target_id,
                snr_db,
                path_loss_db: 100.0,
                rsl_dbm: -90.0,
                receiver_noise: None,
                provenance: Default::default(),
            });
        }
        mesh
    }

    #[test]
    fn terrain_styling_filters_the_last_record_in_each_direction() {
        let mut mesh = network();
        let replacement = DirectedLink {
            snr_db: -5.0,
            ..mesh.directed_link(1, 2).unwrap().clone()
        };
        mesh.add_link(replacement);
        let display = LinkDisplaySettings::default();
        let ctx = egui::Context::default();
        let flat = display
            .styled_links(&mesh, LinkViewMode::FadeMargin, 0.0, None, false, &ctx)
            .unwrap();
        let terrain = display
            .styled_links_3d(&mesh, LinkViewMode::FadeMargin, 0.0, None, &ctx)
            .unwrap();
        let contains = |links: &StyledLinks, source, target| {
            links
                .links
                .iter()
                .any(|link| link.source_id == source && link.target_id == target)
        };
        assert!(contains(&flat, 1, 2));
        assert!(!contains(&terrain, 1, 2));
        assert!(contains(&terrain, 2, 1));
    }

    #[test]
    fn fortuity_default_filters_are_one_to_five_hundred_miles_with_nonnegative_margin() {
        let mut display = LinkDisplaySettings::default();
        let mile = crate::app::units::UnitSystem::METERS_PER_MILE;
        assert_eq!(display.fortuity.min_distance_m, mile);
        assert_eq!(display.fortuity.max_distance_m, 500.0 * mile);
        assert_eq!(display.fortuity.min_margin_db, 0.0);
        assert_eq!(display.fortuity_scale.distance_m, 500.0 * mile);
        assert_eq!(display.fortuity_scale.margin_db, 30.0);
        display.fortuity.min_distance_m = 0.0;
        display.reset_mode(LinkViewMode::Fortuity);
        assert_eq!(display.fortuity.min_distance_m, mile);
    }

    #[test]
    fn selected_node_links_draw_last_for_either_direction_and_multiple_nodes() {
        let mesh = network();
        let display = LinkDisplaySettings::default();
        let selected = HashSet::from([1]);
        let links = display
            .prepare(&mesh, LinkViewMode::Distance, 0.0, &selected, None)
            .links;
        assert_eq!(links.len(), 3);
        assert_eq!((links[0].link.source_id, links[0].link.target_id), (2, 3));
        assert!(
            links[1..]
                .iter()
                .all(|item| item.link.source_id == 1 || item.link.target_id == 1)
        );
        // Selecting either endpoint promotes an incident link; selecting several
        // nodes promotes their union rather than only links inside the selection.
        for selected in [HashSet::new(), HashSet::from([3]), HashSet::from([1, 3])] {
            let links = display
                .prepare(&mesh, LinkViewMode::Distance, 0.0, &selected, None)
                .links;
            let priority: Vec<_> = links
                .iter()
                .map(|item| {
                    selected.contains(&item.link.source_id)
                        || selected.contains(&item.link.target_id)
                })
                .collect();
            assert!(priority.windows(2).all(|pair| pair[0] <= pair[1]));
        }
    }

    #[test]
    fn hidden_and_invalid_links_do_not_skew_relative_colors_or_allow_picking() {
        let mesh = network();
        let mut display = LinkDisplaySettings::default();
        let selected = HashSet::new();
        assert!(
            display
                .prepare(&mesh, LinkViewMode::Hidden, 0.0, &selected, None)
                .links
                .is_empty()
        );
        let visible = display.prepare(&mesh, LinkViewMode::Fortuity, 0.0, &selected, None);
        assert_eq!(visible.links.len(), 3);
        assert_eq!(
            visible
                .range
                .fraction(display.fortuity_scale.score(11119.492664455875, 20.0)),
            1.0
        );
        display.fortuity.min_margin_db = 16.0;
        let filtered = display.prepare(&mesh, LinkViewMode::Fortuity, 0.0, &selected, None);
        assert_eq!(filtered.links.len(), 1);
        assert_eq!(filtered.links[0].link.snr_db, 20.0);
        assert_eq!(filtered.links[0].color, display.fortuity.low);
        assert_eq!(
            display
                .prepare(&mesh, LinkViewMode::Distance, 0.0, &selected, None)
                .links
                .len(),
            3
        );
    }

    #[test]
    fn default_fortuity_matches_the_public_heuristic_including_extremes() {
        let scale = FortuityScale::default();
        for distance in [
            0.0,
            -10.0,
            5_000.0,
            25_000.0,
            50_000.0,
            1e300,
            f64::NAN,
            f64::INFINITY,
        ] {
            for margin in [-10.0, 0.0, 15.0, 30.0, 1e300, f64::NAN, f64::INFINITY] {
                assert_eq!(
                    scale.score(distance, margin),
                    crate::graph::models::calculate_terrain_fortuity(distance, margin)
                );
            }
        }
    }

    #[test]
    fn fixed_scales_and_custom_palettes_remain_stable_when_network_range_changes() {
        let mut display = LinkDisplaySettings::default();
        let range = ColorRange::from_values([0.1, 0.9]);
        for margin in [-1.0, 0.0, 1.0, 10.0, 19.99, 20.0, 30.0] {
            assert_eq!(
                display.color(LinkViewMode::FadeMargin, 0.0, margin, range),
                crate::app::ui::snr_color(margin)
            );
        }
        display.fortuity.relative = false;
        display.fortuity.middle = Color32::BLUE;
        assert_eq!(
            display.color(
                LinkViewMode::Fortuity,
                display.fortuity_scale.distance_m / 2.0,
                30.0,
                range
            ),
            Color32::BLUE
        );
        assert_eq!(
            display.color(
                LinkViewMode::Fortuity,
                display.fortuity_scale.distance_m / 2.0,
                30.0,
                ColorRange::from_values([])
            ),
            Color32::BLUE
        );
        display.distance.relative = false;
        assert_eq!(
            display.color(LinkViewMode::Distance, 50_000.0, 0.0, range),
            display.distance.high
        );
    }

    #[test]
    fn link_score_colors_expand_the_ends_and_compress_the_middle() {
        let mut display = LinkDisplaySettings::default();
        let range = ColorRange::from_values([0.25, 0.75]);
        let full_distance = display.fortuity_scale.distance_m;
        let full_margin = display.fortuity_scale.margin_db;

        for relative in [false, true] {
            display.fortuity.relative = relative;
            display.potential.relative = relative;
            for (fraction, expected) in [
                (0.0, display.fortuity.low),
                (0.25, Color32::from_rgb(200, 138, 0)),
                (0.5, display.fortuity.middle),
                (0.75, Color32::from_rgb(138, 200, 0)),
                (1.0, display.fortuity.high),
            ] {
                let score = if relative {
                    0.25 + fraction * 0.5
                } else {
                    fraction
                };
                assert_eq!(
                    display.color(
                        LinkViewMode::Fortuity,
                        full_distance,
                        full_margin * score,
                        range
                    ),
                    expected
                );
                let potential = if relative {
                    score
                } else {
                    score * display.potential.score_full_scale
                };
                assert_eq!(display.potential_color(Some(potential), range), expected);
            }
        }
    }

    #[test]
    fn filters_are_inclusive_and_reject_invalid_metrics() {
        let settings = ModeSettings {
            min_distance_m: 1_000.0,
            max_distance_m: 5_000.0,
            min_margin_db: 10.0,
            ..Default::default()
        };
        assert!(settings.accepts(1_000.0, 10.0, 0.0));
        assert!(settings.accepts(5_000.0, 30.0, 0.0));
        assert!(!settings.accepts(999.0, 30.0, 0.0));
        assert!(!settings.accepts(5_001.0, 30.0, 0.0));
        assert!(!settings.accepts(2_000.0, 9.99, 0.0));
        assert!(!settings.accepts(2_000.0, 10.0, 15.0));
        for invalid in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert!(!settings.accepts(invalid, 30.0, 0.0));
            assert!(!settings.accepts(2_000.0, invalid, 0.0));
        }
    }

    #[test]
    fn potential_view_uses_only_cached_scores_and_filters_ready_logical_pairs() {
        let mesh = network();
        let mut display = LinkDisplaySettings::default();
        let selected = HashSet::new();
        let pending = display.prepare(
            &mesh,
            LinkViewMode::ConnectivityPotential,
            0.0,
            &selected,
            None,
        );
        assert!(
            pending
                .links
                .iter()
                .all(|item| item.color == Color32::from_gray(140))
        );
        let scores = crate::graph::connectivity::compute(&mesh, 0.0, 0.5, true, &|| false).unwrap();
        let ready = display.prepare(
            &mesh,
            LinkViewMode::ConnectivityPotential,
            0.0,
            &selected,
            Some(&scores),
        );
        assert_eq!(
            ready.links.len(),
            2,
            "only the reciprocal 1-2 pair is viable"
        );
        display.potential.min_distance_m = 1e9;
        display.potential.max_distance_m = 0.0;
        display.potential.min_margin_db = 200.0;
        assert_eq!(
            display
                .prepare(
                    &mesh,
                    LinkViewMode::ConnectivityPotential,
                    0.0,
                    &selected,
                    Some(&scores)
                )
                .links
                .len(),
            2
        );
        display.potential.minimum_score = 2.0;
        assert!(
            display
                .prepare(
                    &mesh,
                    LinkViewMode::ConnectivityPotential,
                    0.0,
                    &selected,
                    Some(&scores)
                )
                .links
                .is_empty()
        );
        assert_eq!(
            display
                .prepare(&mesh, LinkViewMode::Distance, 0.0, &selected, None)
                .links
                .len(),
            3
        );
    }

    #[test]
    fn fortuity_is_bounded_monotonic_and_has_configurable_references() {
        let scale = FortuityScale::default();
        assert_eq!(scale.score(scale.distance_m / 2.0, 15.0), 0.25);
        assert_eq!(scale.score(scale.distance_m * 2.0, 60.0), 1.0);
        for invalid in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -1.0] {
            assert_eq!(scale.score(invalid, 30.0), 0.0);
            assert_eq!(scale.score(50_000.0, invalid), 0.0);
        }
        let custom = FortuityScale {
            distance_m: 100_000.0,
            margin_db: 60.0,
        };
        assert_eq!(custom.score(50_000.0, 30.0), 0.25);
        for distance in [0.0, 100.0, 10_000.0, 50_000.0, 100_000.0] {
            for margin in [0.0, 1.0, 15.0, 30.0, 60.0] {
                assert!(
                    scale.score(distance, margin) <= scale.score(distance + 100.0, margin + 1.0)
                );
            }
        }
        assert_eq!(
            FortuityScale {
                distance_m: 0.0,
                margin_db: 0.0
            }
            .score(1.0, 1.0),
            0.0
        );
    }

    #[test]
    fn relative_range_is_finite_for_empty_and_flat_networks() {
        assert_eq!(ColorRange::from_values([]).fraction(1.0), 0.0);
        assert_eq!(ColorRange::from_values([0.25, 0.25]).fraction(0.25), 0.0);
        let range = ColorRange::from_values([f64::NAN, 0.25, 0.75, f64::INFINITY]);
        assert_eq!(range.fraction(0.25), 0.0);
        assert_eq!(range.fraction(0.5), 0.5);
        assert_eq!(range.fraction(0.75), 1.0);
    }

    #[test]
    fn link_distance_cache_reuses_entries_across_modes_and_invalidates_on_topology_change() {
        let mut mesh = MeshNetwork::new();
        mesh.add_node(crate::graph::models::NodeProfile {
            id: 1,
            lat: 45.0,
            lon: -120.0,
            ..Default::default()
        });
        mesh.add_node(crate::graph::models::NodeProfile {
            id: 2,
            lat: 45.1,
            lon: -120.1,
            ..Default::default()
        });
        mesh.add_link(crate::graph::models::DirectedLink {
            source_id: 1,
            target_id: 2,
            snr_db: 20.0,
            path_loss_db: 100.0,
            rsl_dbm: -80.0,
            receiver_noise: None,
            provenance: Default::default(),
        });
        let display = LinkDisplaySettings::default();
        let selected = HashSet::new();

        assert!(display.distance_cache.borrow().is_none());
        let first = display.prepare(&mesh, LinkViewMode::Distance, 0.0, &selected, None);
        assert_eq!(first.links.len(), 1);
        let first_ptr = display
            .distance_cache
            .borrow()
            .as_ref()
            .unwrap()
            .distances_m
            .as_ptr();
        let expected_distance =
            crate::engine::terrain::haversine_distance_m(45.0, -120.0, 45.1, -120.1);
        assert!(
            (display
                .distance_cache
                .borrow()
                .as_ref()
                .unwrap()
                .distances_m[0]
                - expected_distance)
                .abs()
                < 1e-6
        );

        let second = display.prepare(&mesh, LinkViewMode::Fortuity, 0.0, &selected, None);
        assert_eq!(second.links.len(), 1);
        let second_ptr = display
            .distance_cache
            .borrow()
            .as_ref()
            .unwrap()
            .distances_m
            .as_ptr();
        assert_eq!(
            first_ptr, second_ptr,
            "switching link view modes must reuse cached distances without rebuilding"
        );

        let mut moved = mesh.get_node(2).unwrap().clone();
        moved.lat = 45.2;
        mesh.update_node(2, moved);
        let third = display.prepare(&mesh, LinkViewMode::Distance, 0.0, &selected, None);
        assert_eq!(third.links.len(), 1);
        let updated_distance =
            crate::engine::terrain::haversine_distance_m(45.0, -120.0, 45.2, -120.1);
        assert!(
            (display
                .distance_cache
                .borrow()
                .as_ref()
                .unwrap()
                .distances_m[0]
                - updated_distance)
                .abs()
                < 1e-6
        );
    }

    #[test]
    fn cached_link_style_reuses_colors_through_selection_and_drag() {
        let mut mesh = network();
        let display = LinkDisplaySettings::default();
        let ctx = egui::Context::default();
        let mode = LinkViewMode::Distance;
        let styled = |mesh: &MeshNetwork, threshold, moving| {
            display
                .styled_links(mesh, mode, threshold, None, moving, &ctx)
                .unwrap()
        };
        let initial = styled(&mesh, 0.0, false);
        assert!(Arc::ptr_eq(&initial, &styled(&mesh, 0.0, false)));
        let selected = HashSet::from([3]);
        let expected = display.prepare(&mesh, mode, 0.0, &selected, None);
        let keys = |link: &StyledLink| (link.source_id, link.target_id, link.color);
        assert_eq!(
            initial
                .in_paint_order(&selected)
                .map(keys)
                .collect::<Vec<_>>(),
            expected
                .links
                .iter()
                .map(|entry| (entry.link.source_id, entry.link.target_id, entry.color))
                .collect::<Vec<_>>()
        );

        let mut moved = mesh.get_node(2).unwrap().clone();
        moved.lat = 4.0;
        mesh.update_node(2, moved);
        assert!(Arc::ptr_eq(&initial, &styled(&mesh, 0.0, true)));
        let finished = styled(&mesh, 0.0, false);
        assert!(!Arc::ptr_eq(&initial, &finished));
        assert!(!Arc::ptr_eq(&finished, &styled(&mesh, 10.0, false)));
    }

    #[test]
    fn large_style_releases_its_graph_capture_after_building() {
        let mut mesh = network();
        let link = mesh.links().next().unwrap().clone();
        for _ in 0..512 {
            mesh.add_link(link.clone());
        }
        let display = LinkDisplaySettings::default();
        let ctx = egui::Context::default();
        let prepare =
            || display.styled_links(&mesh, LinkViewMode::FadeMargin, -30.0, None, false, &ctx);
        assert!(prepare().is_none(), "large graphs begin a background build");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let ready = loop {
            if let Some(ready) = prepare() {
                break ready;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "style worker did not finish"
            );
            std::thread::sleep(std::time::Duration::from_millis(1));
        };
        assert!(ready.links.len() >= 512);
        assert_eq!(mesh.node_list_storage_probe().0, 1);
        assert!(Arc::ptr_eq(&ready, &prepare().unwrap()));
    }
}
