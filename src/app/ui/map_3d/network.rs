//! The network's existing display state adapted to the 3D inspection pane.

use std::collections::{HashMap, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::{Arc, mpsc};

use egui::{Align2, Color32, FontId, Pos2, Rect, Stroke, vec2};

use crate::analysis::jobs::CancellationToken;
use crate::app::background_cache::LatestCache;
use crate::app::graph_colors::{EffectivePalette, GraphColorKey};
use crate::app::ui::map::{DirectionHighlight, link_strokes};
use crate::app::{LinkViewMode, NodeNameView, RidgeCastApp};
use crate::engine::landcover::{LandCoverConfig, LandCoverManager};
use crate::engine::propagation::{PropagationModel, PropagationSettings};
use crate::engine::terrain::{SceneElevation, SceneTerrainSampler, TerrainManager};
use crate::graph::models::{HeightReference, NodeId, NodeProfile, NodeType};
use crate::graph::routing::MeshNetwork;
use crate::map::scene_3d::camera::{SceneFrame, SceneRay, geo_to_world};
use crate::map::scene_3d::network::{
    AntennaElevations, HeightEvidence, SceneTarget, StrokeGeometry, StrokePicks, World,
    antenna_elevations, distance_along,
};
use crate::map::scene_3d::render::SceneMesh;
use crate::map::scene_3d::terrain::{GeoPoint, TerrainCache};

const MAX_CANDIDATE_SITES: usize = 1024;
const MAX_CANDIDATE_LINKS: usize = 3072;
const MAX_LABEL_ATTEMPTS: usize = 128;

#[derive(Clone, Copy, PartialEq)]
struct NetworkRegion {
    focus: World,
    radius_m: f64,
    orientation: [[i8; 3]; 2],
    relief_factor: f64,
}

impl NetworkRegion {
    fn new(frame: &SceneFrame, dense: bool) -> Self {
        // Snap in Earth-centred metres so the cache works across the date line.
        // A full cell of padding covers the shift to the nearest cell centre.
        let radius = frame.view_radius_m();
        let step = (radius.log2().floor() - 5.0).exp2().max(100.0);
        let zoom_step = step * 8.0;
        let center = geo_to_world(frame.anchor.center, frame.target_elevation_m);
        let focus = center.map(|v| (v / step).round() * step);
        // Refresh the visible-first ordering on substantial rotations only
        // when the network could exceed the worker's budgets.
        let orientation = if dense {
            frame
                .view_axes()
                .map(|axis| axis.map(|v| (v * 8.0).round() as i8))
        } else {
            [[0; 3]; 2]
        };
        Self {
            focus,
            // Allow for relief before the worker has resolved antenna heights.
            radius_m: (radius / zoom_step).ceil() * zoom_step + step + 1000.0,
            orientation,
            relief_factor: if dense { frame.relief_factor } else { 1.0 },
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
struct NetworkKey {
    document: u64,
    revision: u64,
    graph_revision: u64,
    graph: usize,
    terrain: (usize, u64),
    surface: u64,
    land_cover: usize,
    settings_revision: u64,
    region: NetworkRegion,
    neighbor: Option<NodeId>,
    threshold: f64,
    link_style: usize,
}

#[derive(Clone, Copy)]
struct CompactSite {
    point: GeoPoint,
    mount: Option<SiteMount>,
}

#[derive(Clone, Copy)]
struct SiteMount {
    heights: AntennaElevations,
    ground: World,
    base: World,
    antenna: World,
}

struct SiteMarker {
    world: World,
    evidence: HeightEvidence,
    reference_only: bool,
}

struct CachedSiteMarkers {
    compact: Arc<CompactNetwork>,
    terrain: u64,
    sites: HashMap<NodeId, SiteMarker>,
}

struct CompactLink {
    source: NodeId,
    target: NodeId,
    color: Color32,
}

struct CompactNetwork {
    site_order: Vec<NodeId>,
    sites: HashMap<NodeId, CompactSite>,
    links: Vec<CompactLink>,
    heights_pending: bool,
}

#[derive(Default)]
pub(super) struct NetworkCache {
    worker: LatestCache<NetworkKey, CompactNetwork>,
    retained: Option<(NetworkKey, Arc<CompactNetwork>)>,
    painted: Option<CachedNetworkFrame>,
    markers: Option<CachedSiteMarkers>,
    next_revision: u64,
    config: Option<(LandCoverConfig, PropagationSettings)>,
    config_revision: u64,
    retry: Option<std::time::Instant>,
}

impl Drop for NetworkCache {
    fn drop(&mut self) {
        let retained = self.retained.take();
        let frame = self.painted.take();
        let markers = self.markers.take();
        if retained.is_some() || frame.is_some() || markers.is_some() {
            rayon::spawn(move || drop((retained, frame, markers)));
        }
    }
}

impl NetworkCache {
    fn site_markers(
        &mut self,
        compact: &Arc<CompactNetwork>,
        terrain: &TerrainCache,
    ) -> &HashMap<NodeId, SiteMarker> {
        let terrain_generation = terrain.generation();
        let markers = self.markers.get_or_insert_with(|| CachedSiteMarkers {
            compact: Arc::clone(compact),
            terrain: terrain_generation,
            sites: HashMap::new(),
        });
        if markers.terrain != terrain_generation || !Arc::ptr_eq(&markers.compact, compact) {
            markers.compact = Arc::clone(compact);
            markers.terrain = terrain_generation;
            markers.sites.clear();
        }
        if markers.sites.is_empty() {
            markers.sites.extend(compact.site_order.iter().map(|&id| {
                let site = &compact.sites[&id];
                let (elevation, evidence) = site
                    .mount
                    .as_ref()
                    .map_or((0.0, HeightEvidence::Unavailable), |mount| {
                        (mount.heights.antenna, mount.heights.evidence)
                    });
                let drawn_surface = terrain.elevation(site.point);
                let reference_only = drawn_surface.is_some_and(|height| height + 0.1 > elevation)
                    || site.mount.is_none();
                let world = if let Some(mount) = site.mount.as_ref().filter(|_| !reference_only) {
                    mount.antenna
                } else {
                    geo_to_world(site.point, drawn_surface.unwrap_or(elevation) + 1.0)
                };
                (
                    id,
                    SiteMarker {
                        world,
                        evidence,
                        reference_only,
                    },
                )
            }));
        }
        &markers.sites
    }
}

struct CachedNetworkFrame {
    compact: Arc<CompactNetwork>,
    camera: SceneFrame,
    terrain: u64,
    style: u64,
    frame: Arc<NetworkFrame>,
}

struct NetworkWork {
    frame: SceneFrame,
    previous: Option<Arc<CompactNetwork>>,
    mesh: MeshNetwork,
    styled: Option<Arc<crate::app::link_display::StyledLinks>>,
    terrain: Arc<TerrainManager>,
    land_cover: Arc<LandCoverManager>,
    clutter: LandCoverConfig,
    propagation: PropagationSettings,
}

struct SiteIcon {
    id: NodeId,
    position: Pos2,
    color: Color32,
    radius: f32,
    selected: bool,
    group: Option<Color32>,
    annotation: Option<&'static str>,
    label: Option<String>,
    evidence: HeightEvidence,
    reference_only: bool,
}

struct IconCandidate {
    id: NodeId,
    position: Pos2,
    color: Color32,
    ray: SceneRay,
    distance: f64,
}

#[derive(Default)]
pub(super) struct NetworkFrame {
    pub(super) meshes: Vec<SceneMesh>,
    pub(super) ready: bool,
    pub(super) pick_targets: Arc<[SceneTarget]>,
    revision: u64,
    icons: Vec<SiteIcon>,
    strokes: StrokePicks,
}

impl NetworkFrame {
    pub(super) fn pick(
        &self,
        frame: &SceneFrame,
        terrain: &TerrainCache,
        position: Pos2,
    ) -> Option<SceneTarget> {
        if let Some(icon) = self.pick_icon(position) {
            return Some(icon);
        }
        self.strokes
            .pick(frame, position, |ray| terrain.occlusion_distance(ray))
    }

    pub(super) fn pick_icon(&self, position: Pos2) -> Option<SceneTarget> {
        self.icons
            .iter()
            .find(|icon| position.distance_sq(icon.position) <= (icon.radius + 1.5).powi(2))
            .map(|icon| SceneTarget::Node(icon.id))
    }

    pub(super) fn pick_revision(&self) -> u64 {
        self.revision
    }

    pub(super) fn paint(&self, ui: &egui::Ui, frame: &SceneFrame, hover: Option<SceneTarget>) {
        let painter = ui.painter().with_clip_rect(frame.rect);
        for icon in self.icons.iter().rev() {
            let annotation = icon.annotation.is_some();
            painter.circle_filled(icon.position, icon.radius, icon.color);
            let outline = if annotation || hover == Some(SceneTarget::Node(icon.id)) {
                Color32::WHITE
            } else {
                Color32::BLACK
            };
            painter.circle_stroke(
                icon.position,
                icon.radius + 1.0,
                Stroke::new(if icon.selected { 2.5 } else { 1.0 }, outline),
            );
            if let Some(group) = icon.group {
                painter.circle_stroke(icon.position, icon.radius + 3.0, Stroke::new(2.0, group));
            }
            if let Some(symbol) = icon.annotation {
                painter.text(
                    icon.position,
                    Align2::CENTER_CENTER,
                    symbol,
                    FontId::proportional(10.0),
                    Color32::WHITE,
                );
            }
        }
        let mut labels = Vec::<Rect>::with_capacity(self.icons.len().min(MAX_LABEL_ATTEMPTS));
        let is_hovered = |icon: &SiteIcon| hover == Some(SceneTarget::Node(icon.id));
        let order = self
            .icons
            .iter()
            .find(|icon| is_hovered(icon))
            .into_iter()
            .chain(
                self.icons
                    .iter()
                    .filter(|icon| icon.selected && !is_hovered(icon)),
            )
            .chain(
                self.icons
                    .iter()
                    .filter(|icon| !icon.selected && !is_hovered(icon)),
            );
        for icon in order.take(MAX_LABEL_ATTEMPTS) {
            let Some(label) = &icon.label else { continue };
            let galley =
                painter.layout_no_wrap(label.clone(), FontId::proportional(12.0), Color32::WHITE);
            let area =
                Rect::from_center_size(icon.position + vec2(0.0, icon.radius + 9.0), galley.size())
                    .expand(2.0);
            if !frame.rect.contains_rect(area)
                || labels.iter().any(|shown| shown.intersects(area))
                || self.icons.iter().any(|other| {
                    other.id != icon.id
                        && area.distance_sq_to_pos(other.position) <= other.radius.powi(2)
                })
            {
                continue;
            }
            painter.rect_filled(area, 2.0, Color32::from_black_alpha(190));
            painter.galley(area.min + vec2(2.0, 2.0), galley, Color32::WHITE);
            labels.push(area);
        }
    }
}

pub(super) fn build(
    app: &mut RidgeCastApp,
    frame: &SceneFrame,
    planning_frame: &SceneFrame,
    ctx: &egui::Context,
) -> Arc<NetworkFrame> {
    let icon_view = app.effective_node_icon_view();
    let merge = app.effective_coverage_merge_mode();
    let palette = EffectivePalette::resolve(icon_view, merge);
    let link_mode = app.effective_link_view_mode();
    let connectivity = app.connectivity_scores(link_mode == LinkViewMode::ConnectivityPotential);
    let styled = app.link_display.styled_links_3d(
        &app.mesh,
        link_mode,
        app.global_snr_threshold,
        connectivity.as_ref(),
        ctx,
    );
    let compact = update_network(app, planning_frame, styled, ctx);
    let Some(compact) = compact else {
        return Arc::default();
    };
    let mesh = &app.mesh;
    let selected = &app.selection.selected_nodes;
    let hop_key =
        crate::app::hop_distance::active_source(icon_view, merge, selected).map(|source| {
            crate::app::hop_distance::HopKey::new(
                mesh,
                &app.network_document,
                source,
                app.global_snr_threshold,
            )
        });
    let hop = app
        .graph_display
        .hop_distance_cache
        .frame(hop_key, mesh, ctx);
    let graph_key = GraphColorKey::for_frame(
        mesh,
        &app.network_document,
        palette,
        selected,
        app.global_snr_threshold,
    );
    let graph = app
        .graph_display
        .graph_color_cache
        .frame(graph_key, mesh, ctx);
    let mut scores = HashMap::new();
    if palette == EffectivePalette::SiteFinder {
        for &id in &compact.site_order {
            if let Some(score) = app
                .graph_display
                .site_score_cache
                .get(icon_view.is_population(), id)
                .filter(|score| score.calculation.is_some())
            {
                scores.insert(id, score.score);
            }
        }
    }
    let score_range = scores
        .values()
        .fold((f32::INFINITY, f32::NEG_INFINITY), |(min, max), score| {
            (min.min(*score), max.max(*score))
        });
    let owner_palette = if palette == EffectivePalette::Owners {
        app.active_best_unit_palette()
    } else {
        Vec::new()
    };
    let mut pending_owners: Vec<_> = if palette == EffectivePalette::Owners {
        selected
            .iter()
            .copied()
            .filter(|id| {
                mesh.get_node(*id)
                    .is_some_and(|node| node.enabled && !node.hidden)
            })
            .collect()
    } else {
        Vec::new()
    };
    pending_owners.sort_unstable();
    let node_color = |node: &NodeProfile| {
        if !node.enabled {
            return Color32::from_gray(100);
        }
        match palette {
            EffectivePalette::Owners => crate::app::ui::map::best_unit_node_color(
                &app.coverage_display.best_unit_node_colors,
                &owner_palette,
                &pending_owners,
                node.id,
            )
            .map_or(Color32::from_gray(160), |color| {
                Color32::from_rgb(color.r(), color.g(), color.b())
            }),
            EffectivePalette::SiteFinder => {
                scores
                    .get(&node.id)
                    .map_or(Color32::from_gray(140), |&score| {
                        crate::app::ui::score_color(crate::app::ui::map::site_score_shade(
                            score,
                            score_range.0,
                            score_range.1,
                        ))
                    })
            }
            EffectivePalette::HopDistance => hop.color(node.id),
            EffectivePalette::Connectivity => graph.color(node.id),
            EffectivePalette::HarmonicConnectivity => connectivity
                .as_ref()
                .and_then(|score| score.normalized_node(node.id))
                .map_or(Color32::from_gray(140), crate::app::ui::score_color),
        }
    };
    let terrain = &app.map_3d.terrain;
    let is_emphasized = |link: &CompactLink| {
        selected.contains(&link.source)
            || selected.contains(&link.target)
            || app.link_inspection.selected_link == Some((link.source, link.target))
    };
    let colors: Vec<_> = compact
        .site_order
        .iter()
        .filter_map(|&id| mesh.get_node(id).map(|node| (id, node_color(node))))
        .collect();
    let mut style = DefaultHasher::new();
    (app.node_name_view as u8).hash(&mut style);
    app.shortname.hash(&mut style);
    for &(id, color) in &colors {
        (id, color.to_array(), selected.contains(&id)).hash(&mut style);
    }
    // Selection can dim every link even when the selected node is off screen.
    selected.is_empty().hash(&mut style);
    app.link_inspection.selected_link.hash(&mut style);
    for link in &compact.links {
        (
            selected.contains(&link.source),
            selected.contains(&link.target),
        )
            .hash(&mut style);
    }
    let style = style.finish();
    if let Some(cached) = &app.map_3d.network.painted
        && Arc::ptr_eq(&cached.compact, &compact)
        && cached.camera == *frame
        && cached.terrain == terrain.generation()
        && cached.style == style
    {
        return cached.frame.clone();
    }
    let mut geometry = StrokeGeometry::new(frame);
    let mut candidates = Vec::with_capacity(colors.len());
    let markers = app.map_3d.network.site_markers(&compact, terrain);
    for link in compact
        .links
        .iter()
        .filter(|link| !is_emphasized(link))
        .chain(compact.links.iter().filter(|link| is_emphasized(link)))
    {
        let source = &compact.sites[&link.source];
        let target = &compact.sites[&link.target];
        let (Some(a), Some(b)) = (&source.mount, &target.mount) else {
            continue;
        };
        let pair = (link.source, link.target);
        // The directed inspection card has no flat-map evaluation stripe in 3D.
        let highlight = if app.link_inspection.selected_link == Some(pair) {
            DirectionHighlight::Bold
        } else {
            DirectionHighlight::None
        };
        geometry.add_link(
            frame,
            [a.antenna, b.antenna],
            [link.source, link.target].map(|id| if selected.contains(&id) { 9.0 } else { 7.0 }),
            link_strokes(selected, pair, link.color, highlight),
            SceneTarget::Link {
                source: link.source,
                target: link.target,
            },
        );
    }
    for (id, color) in colors {
        let site = &compact.sites[&id];
        if let Some(mount) = &site.mount {
            let pick = Some(SceneTarget::Node(id));
            if mount.heights.mount > mount.heights.ground {
                geometry.add(
                    frame,
                    [mount.ground, mount.base],
                    Stroke::new(1.0, Color32::from_gray(145)),
                    None,
                );
            }
            geometry.add(
                frame,
                [mount.base, mount.antenna],
                Stroke::new(if selected.contains(&id) { 3.0 } else { 1.5 }, color),
                pick,
            );
        }
        let marker = &markers[&id];
        let Some(position) = frame.project(marker.world) else {
            continue;
        };
        let Some(mut ray) = frame.ray(position) else {
            continue;
        };
        let distance = distance_along(ray, marker.world);
        // A hit behind the icon cannot occlude it.
        ray.max_distance_m = ray.max_distance_m.min(distance);
        candidates.push(IconCandidate {
            id,
            position,
            color,
            ray,
            distance,
        });
    }
    let nearest_first = |a: &IconCandidate, b: &IconCandidate| {
        a.distance
            .total_cmp(&b.distance)
            .then_with(|| a.id.cmp(&b.id))
    };
    candidates.sort_unstable_by(nearest_first);
    let icons = candidates
        .into_iter()
        .filter_map(|candidate| {
            if terrain
                .occlusion_distance(candidate.ray)
                .is_some_and(|hit| hit + 0.05 < candidate.distance)
            {
                return None;
            }
            let id = candidate.id;
            let node = mesh.get_node(id)?;
            let marker = &markers[&id];
            let is_selected = selected.contains(&id);
            let annotation = (node.node_type == NodeType::Marker)
                .then(|| node.marker_icon.map_or("•", |icon| icon.icon_text()));
            let group = node
                .groups
                .iter()
                .find_map(|id| mesh.get_group(id).and_then(|group| group.color))
                .map(|[r, g, b, a]| Color32::from_rgba_unmultiplied(r, g, b, a));
            Some(SiteIcon {
                id,
                position: candidate.position,
                color: if annotation.is_some() {
                    Color32::from_gray(40)
                } else {
                    candidate.color
                },
                radius: if is_selected { 8.0 } else { 6.0 },
                selected: is_selected,
                group,
                annotation,
                label: match app.node_name_view {
                    NodeNameView::IconOnly => None,
                    NodeNameView::FullNames => Some(node.active_name().to_string()),
                    _ => Some(node.short_string(&app.shortname)),
                },
                evidence: marker.evidence,
                reference_only: marker.reference_only,
            })
        })
        .collect();
    let (mesh, strokes, pick_targets) = geometry.finish();
    // Every rebuilt frame owns its pick table and triangle geometry. Cached frames retain
    // their revision so asynchronous GPU picks can be accepted without hashing all vertices.
    app.map_3d.network.next_revision = app.map_3d.network.next_revision.wrapping_add(1);
    let built = Arc::new(NetworkFrame {
        meshes: mesh.into_iter().collect(),
        ready: true,
        pick_targets,
        revision: app.map_3d.network.next_revision,
        icons,
        strokes,
    });
    let previous = app.map_3d.network.painted.replace(CachedNetworkFrame {
        compact,
        camera: frame.clone(),
        terrain: terrain.generation(),
        style,
        frame: built.clone(),
    });
    if let Some(previous) = previous {
        rayon::spawn(move || drop(previous));
    }
    built
}

fn update_network(
    app: &mut RidgeCastApp,
    frame: &SceneFrame,
    styled: Option<Arc<crate::app::link_display::StyledLinks>>,
    ctx: &egui::Context,
) -> Option<Arc<CompactNetwork>> {
    let cache = &mut app.map_3d.network;
    if cache.config.as_ref().is_none_or(|(land, propagation)| {
        *land != app.land_cover_config || *propagation != app.radio_settings.propagation_settings
    }) {
        cache.config = Some((
            app.land_cover_config.clone(),
            app.radio_settings.propagation_settings.clone(),
        ));
        cache.config_revision = cache.config_revision.wrapping_add(1);
    }
    let region = NetworkRegion::new(
        frame,
        app.mesh.node_count() > MAX_CANDIDATE_SITES || app.mesh.link_count() > MAX_CANDIDATE_LINKS,
    );
    let key = NetworkKey {
        document: app.network_document.epoch,
        revision: app.network_document.revision,
        graph_revision: app.mesh.topology_revision(),
        graph: app.mesh.node_count(),
        terrain: (
            Arc::as_ptr(&app.terrain_manager) as usize,
            app.terrain_manager.terrain_data_version(),
        ),
        surface: crate::engine::itm_dsm::data_revision(),
        land_cover: app.land_cover_manager.data_revision(),
        settings_revision: cache.config_revision,
        region,
        neighbor: app.neighbor_filter,
        threshold: app.global_snr_threshold,
        link_style: styled
            .as_ref()
            .map_or(0, |styled| Arc::as_ptr(styled) as usize),
    };
    if cache
        .retry
        .is_some_and(|time| std::time::Instant::now() >= time)
    {
        cache.worker.update_with(None, |_, _| unreachable!());
        cache.retry = None;
    }
    let ready = cache.worker.update_with(Some(key), |key, cancel| {
        // Camera motion alone cannot change an antenna's height. Reuse only
        // settled samples from exactly the same network and elevation inputs.
        let previous = cache.retained.as_ref().and_then(|(old, network)| {
            let same_inputs = NetworkKey {
                region: key.region,
                ..*old
            } == key;
            (same_inputs && !network.heights_pending).then(|| network.clone())
        });
        let worker = NetworkWork {
            frame: frame.clone(),
            previous,
            mesh: app.mesh.analysis_source_snapshot(),
            styled,
            terrain: app.terrain_manager.clone(),
            land_cover: app.land_cover_manager.clone(),
            clutter: app.land_cover_config.clone(),
            propagation: app.radio_settings.propagation_settings.clone(),
        };
        let (tx, rx) = mpsc::channel();
        let wake = crate::app::repaint_wake(ctx);
        std::thread::spawn(move || {
            let result = worker.build(key, cancel);
            if tx.send(result).is_ok() {
                wake.notify();
            }
        });
        rx
    });
    if ready.as_ref().is_some_and(|ready| ready.heights_pending) && cache.retry.is_none() {
        let delay = std::time::Duration::from_millis(500);
        cache.retry = Some(std::time::Instant::now() + delay);
        ctx.request_repaint_after(delay);
    }
    if let Some(ready) = ready {
        if cache
            .retained
            .as_ref()
            .is_none_or(|(old, retained)| *old != key || !Arc::ptr_eq(retained, &ready))
            && let Some(old) = cache.retained.replace((key, ready.clone()))
        {
            rayon::spawn(move || drop(old));
        }
        Some(ready)
    } else {
        cache
            .retained
            .as_ref()
            .filter(|(old, _)| {
                let mut compatible = *old;
                compatible.terrain.1 = key.terrain.1;
                compatible.surface = key.surface;
                compatible.land_cover = key.land_cover;
                compatible.region = key.region;
                compatible == key
            })
            .map(|(_, network)| network.clone())
    }
}

impl NetworkWork {
    fn build(self, key: NetworkKey, cancel: CancellationToken) -> Option<CompactNetwork> {
        let NetworkRegion {
            focus, radius_m, ..
        } = key.region;
        let radius_sq = radius_m * radius_m;
        let mut neighbors = HashSet::new();
        if let Some(center) = key.neighbor {
            for (i, link) in self.mesh.links().enumerate() {
                if i.is_multiple_of(1024) && cancel.is_canceled() {
                    return None;
                }
                if link.snr_db >= key.threshold {
                    if link.source_id == center {
                        neighbors.insert(link.target_id);
                    }
                    if link.target_id == center {
                        neighbors.insert(link.source_id);
                    }
                }
            }
            neighbors.insert(center);
        }
        let visible = |node: &NodeProfile| {
            !node.hidden
                && (-90.0..=90.0).contains(&node.lat)
                && node.lon.is_finite()
                && key.neighbor.is_none_or(|_| neighbors.contains(&node.id))
        };
        // Rank in-view sites and crossing links ahead of the surrounding
        // prefetch area. Use the target height until we have sampled the sites.
        let mut positions = HashMap::new();
        let mut candidates = Vec::new();
        for (i, node) in self.mesh.nodes().enumerate() {
            if i.is_multiple_of(1024) && cancel.is_canceled() {
                return None;
            }
            if !visible(node) {
                continue;
            }
            let world = geo_to_world(
                GeoPoint {
                    lat: node.lat,
                    lon: node.lon,
                },
                self.frame.target_elevation_m,
            );
            if self.styled.is_some() && node.node_type != NodeType::Marker {
                positions.insert(node.id, world);
            }
            let distance = squared_distance(focus, world);
            if distance <= radius_sq {
                candidates.push((self.frame.project(world).is_none(), distance, node.id));
            }
        }
        let rank = |a: &(bool, f64, NodeId), b: &(bool, f64, NodeId)| {
            a.0.cmp(&b.0)
                .then_with(|| a.1.total_cmp(&b.1))
                .then_with(|| a.2.cmp(&b.2))
        };
        if candidates.len() > MAX_CANDIDATE_SITES {
            candidates.select_nth_unstable_by(MAX_CANDIDATE_SITES, rank);
            candidates.truncate(MAX_CANDIDATE_SITES);
        }
        candidates.sort_unstable_by(rank);
        let site_order: Vec<_> = candidates.into_iter().map(|(_, _, id)| id).collect();
        let mut sites = HashMap::new();
        let mut sampler = self.terrain.scene_sampler(1.0);
        for &id in &site_order {
            if cancel.is_canceled() {
                return None;
            }
            sites.insert(id, self.site(id, &mut sampler)?);
        }
        let mut links = Vec::new();
        if let Some(styled) = &self.styled {
            let mut eligible = Vec::new();
            for (i, display) in styled.links.iter().enumerate().rev() {
                if i.is_multiple_of(1024) && cancel.is_canceled() {
                    return None;
                }
                let source = display.source_id;
                let target = display.target_id;
                if source == target {
                    continue;
                }
                let (Some(&src), Some(&dst)) = (positions.get(&source), positions.get(&target))
                else {
                    continue;
                };
                let distance = squared_distance_to_segment(focus, src, dst);
                if distance <= radius_sq {
                    let outside = styled.links.len() > MAX_CANDIDATE_LINKS
                        && self.frame.clip_segment([src, dst]).is_none();
                    eligible.push((outside, distance, i, display));
                }
            }
            if eligible.len() > MAX_CANDIDATE_LINKS {
                eligible.select_nth_unstable_by(MAX_CANDIDATE_LINKS, |a, b| {
                    a.0.cmp(&b.0)
                        .then_with(|| a.1.total_cmp(&b.1))
                        .then_with(|| a.2.cmp(&b.2))
                });
                eligible.truncate(MAX_CANDIDATE_LINKS);
            }
            eligible.sort_unstable_by_key(|&(_, _, i, _)| i);
            for (_, _, _, display) in eligible {
                if cancel.is_canceled() {
                    return None;
                }
                for id in [display.source_id, display.target_id] {
                    if let std::collections::hash_map::Entry::Vacant(entry) = sites.entry(id) {
                        entry.insert(self.site(id, &mut sampler)?);
                    }
                }
                links.push(CompactLink {
                    source: display.source_id,
                    target: display.target_id,
                    color: display.color,
                });
            }
        }
        Some(CompactNetwork {
            site_order,
            sites,
            links,
            heights_pending: sampler.has_pending(),
        })
    }

    fn site(&self, id: NodeId, sampler: &mut SceneTerrainSampler<'_>) -> Option<CompactSite> {
        if let Some(site) = self.previous.as_ref().and_then(|old| old.sites.get(&id))
            && site.mount.is_some()
        {
            return Some(*site);
        }
        let node = self.mesh.get_node(id)?;
        let point = GeoPoint {
            lat: node.lat,
            lon: node.lon,
        };
        let heights = self
            .mesh
            .resolve_node(id)
            .filter(|node| node.node_type != NodeType::Marker)
            .and_then(|radio| {
                let ground = match sampler.sample_site(point.lat, point.lon) {
                    SceneElevation::Measured(height) => (height, HeightEvidence::MeasuredGround),
                    SceneElevation::AssumedOcean(height) => (height, HeightEvidence::AssumedOcean),
                    _ => return None,
                };
                let surface = (radio.antenna_height_reference == HeightReference::Surface)
                    .then(|| self.surface_at(point, ground.1))
                    .flatten();
                antenna_elevations(&radio, ground, surface)
            });
        let mount = heights.map(|heights| SiteMount {
            heights,
            ground: geo_to_world(point, heights.ground),
            base: geo_to_world(point, heights.mount),
            antenna: geo_to_world(point, heights.antenna),
        });
        Some(CompactSite { point, mount })
    }

    fn surface_at(&self, point: GeoPoint, ground: HeightEvidence) -> Option<(f64, HeightEvidence)> {
        let class = self
            .land_cover
            .loaded_tile_for_point(point.lat, point.lon)
            .map(|tile| tile.get_pixel(point.lat, point.lon));
        if self.propagation.model == PropagationModel::ItmLongleyRice
            && self.propagation.itm_dsm.enabled()
            && !matches!(class, Some(11 | 12))
            && let Some(surface) = crate::engine::itm_dsm::cached_surface_at_with_settings(
                point.lat,
                point.lon,
                &self.propagation,
            )
            .filter(|surface| surface.policy_usable())
        {
            return Some((surface.obstruction_height_m, HeightEvidence::CachedSurface));
        }
        if self.clutter.enabled {
            return class.filter(|class| *class != 0).map(|class| {
                (
                    self.clutter.clutter_height(class),
                    HeightEvidence::LandCover,
                )
            });
        }
        if ground == HeightEvidence::AssumedOcean || !self.propagation.itm_dsm.enabled() {
            return Some((0.0, ground));
        }
        None
    }
}

fn squared_distance(a: World, b: World) -> f64 {
    let [x, y, z] = std::array::from_fn(|axis| a[axis] - b[axis]);
    x * x + y * y + z * z
}

fn squared_distance_to_segment(point: World, a: World, b: World) -> f64 {
    let delta: World = std::array::from_fn(|axis| b[axis] - a[axis]);
    let magnitude = squared_distance(a, b);
    if magnitude == 0.0 {
        return squared_distance(point, a);
    }
    let t = ((0..3)
        .map(|axis| (point[axis] - a[axis]) * delta[axis])
        .sum::<f64>()
        / magnitude)
        .clamp(0.0, 1.0);
    squared_distance(point, std::array::from_fn(|axis| a[axis] + delta[axis] * t))
}

pub(super) fn show_hover(
    app: &RidgeCastApp,
    ui: &mut egui::Ui,
    target: SceneTarget,
    frame: &NetworkFrame,
) {
    let id = egui::Id::new("network_hover_3d");
    crate::app::ui::map::show_tooltip_at_pointer(
        ui.ctx(),
        egui::LayerId::new(egui::Order::Tooltip, id),
        id.with("card"),
        |ui| match target {
            SceneTarget::Node(id) => {
                if let Some(node) = app.mesh.get_node(id) {
                    super::super::detail_rows::layout(ui, 320.0);
                    super::super::node_tooltip::identity(
                        ui,
                        &app.mesh,
                        node,
                        &app.shortname,
                        app.unit_system,
                        app.coverage_settings.range_m,
                    );
                    if node.node_type != NodeType::Marker
                        && let Some(icon) = frame.icons.iter().find(|icon| icon.id == id)
                    {
                        ui.label(icon.evidence.label());
                        if icon.reference_only {
                            ui.weak("Marker shows the site's approximate map position.");
                        }
                    }
                }
            }
            SceneTarget::Link { source, target } => {
                if let (Some(src), Some(dst), Some(link)) = (
                    app.mesh.get_node(source),
                    app.mesh.get_node(target),
                    app.mesh.directed_link(source, target),
                ) {
                    ui.strong(format!("{} → {}", src.active_name(), dst.active_name()));
                    ui.label(format!("Fade margin {:.1} dB", link.snr_db));
                }
            }
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::link_display::LinkDisplaySettings;
    use crate::graph::models::DirectedLink;
    use crate::map::scene_3d::camera::{MAX_TILT_DEG, SceneCamera, ViewAnchor};

    #[test]
    fn overhead_rotation_refreshes_dense_network_priority_only() {
        let mut camera = SceneCamera::new(ViewAnchor {
            center: GeoPoint { lat: 0.0, lon: 0.0 },
            zoom: 10.0,
        });
        camera.tilt_deg = 0.0;
        let rect = Rect::from_min_size(Pos2::ZERO, vec2(1200.0, 600.0));
        let north = camera.frame(rect, 1.0, [1200, 600], 0).unwrap();
        camera.bearing_deg = 90.0;
        let east = camera.frame(rect, 1.0, [1200, 600], 0).unwrap();
        assert!(NetworkRegion::new(&north, true) != NetworkRegion::new(&east, true));
        assert!(NetworkRegion::new(&north, false) == NetworkRegion::new(&east, false));
    }

    #[test]
    fn regional_network_includes_visible_sites_across_the_date_line() {
        let mut camera = SceneCamera::new(ViewAnchor {
            center: GeoPoint {
                lat: 0.0,
                lon: 179.0,
            },
            zoom: 5.0,
        });
        camera.tilt_deg = MAX_TILT_DEG;
        camera.bearing_deg = 90.0;
        let rect = Rect::from_min_size(Pos2::ZERO, vec2(1920.0, 1080.0));
        let frame = camera.frame(rect, 1.0, [1920, 1080], 0).unwrap();
        let region = NetworkRegion::new(&frame, false);
        let ends = [-1.0, 1.0].map(|lat| geo_to_world(GeoPoint { lat, lon: -171.0 }, 0.0));
        for site in ends {
            assert!(frame.project(site).is_some());
            assert!(squared_distance(region.focus, site) <= region.radius_m.powi(2));
        }
        assert!(
            squared_distance_to_segment(region.focus, ends[0], ends[1]) <= region.radius_m.powi(2)
        );
    }

    #[test]
    fn distant_visible_pair_survives_a_full_budget_of_nearer_offscreen_sites() {
        let mut camera = SceneCamera::new(ViewAnchor {
            center: GeoPoint { lat: 0.0, lon: 0.0 },
            zoom: 14.0,
        });
        camera.tilt_deg = MAX_TILT_DEG;
        let rect = Rect::from_min_size(Pos2::ZERO, vec2(1920.0, 1080.0));
        let frame = camera.frame(rect, 1.0, [1920, 1080], 0).unwrap();
        let mut mesh = MeshNetwork::new();
        for (id, lon) in [(1, -0.1), (2, 0.1)] {
            mesh.add_node(NodeProfile {
                id,
                lat: 0.53,
                lon,
                ..Default::default()
            });
        }
        for i in 0..MAX_CANDIDATE_SITES {
            mesh.add_node(NodeProfile {
                id: i as NodeId + 3,
                lat: -0.1,
                lon: 0.0,
                node_type: NodeType::Marker,
                ..Default::default()
            });
        }
        mesh.add_link(DirectedLink {
            source_id: 1,
            target_id: 2,
            snr_db: 15.0,
            path_loss_db: 100.0,
            rsl_dbm: -90.0,
            receiver_noise: None,
            provenance: Default::default(),
        });
        let styled = LinkDisplaySettings::default().styled_links_3d(
            &mesh,
            LinkViewMode::FadeMargin,
            0.0,
            None,
            &egui::Context::default(),
        );
        let key = NetworkKey {
            document: 0,
            revision: 0,
            graph_revision: mesh.topology_revision(),
            graph: mesh.node_count(),
            terrain: (0, 0),
            surface: 0,
            land_cover: 0,
            settings_revision: 0,
            region: NetworkRegion::new(&frame, true),
            neighbor: None,
            threshold: 0.0,
            link_style: 0,
        };
        let root = tempfile::tempdir().unwrap();
        let worker = NetworkWork {
            frame,
            previous: None,
            mesh,
            styled,
            terrain: Arc::new(TerrainManager::with_config_prepared(
                Some(root.path().join("terrain")),
                Default::default(),
            )),
            land_cover: Arc::new(LandCoverManager::new(Some(root.path().join("cover")))),
            clutter: Default::default(),
            propagation: Default::default(),
        };
        let network = worker.build(key, CancellationToken::new()).unwrap();
        assert!(network.site_order.contains(&1) && network.site_order.contains(&2));
        assert_eq!(network.links.len(), 1);
    }
}
