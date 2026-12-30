//! Immutable site, directed-link and completed RF inputs for the web export.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, Weak};

use serde::Serialize;

use crate::app::{LinkEvaluationIdentity, RidgeCastApp};
use crate::coverage_bands::{CoverageColorScale, STANDARD_COVERAGE_ALPHA, SignalBand};
use crate::engine::coverage_cache::CoverageCache;
use crate::engine::{disk_cache, itm_dsm, landcover, population, propagation, terrain};
use crate::export_job::ExportControl;
use crate::graph::models::{HeightReference, NodeId, NodeProfile, ResolvedNodeProfile};
use crate::graph::routing::{MeshNetwork, NodeListIdentity};
use crate::jobs::HexCell;

use super::super::coverage_report::CoverageRunMetadata;
use super::super::coverage_workspace::coverage_radio_is_eligible;
use super::coverage::cell_color;
use super::rf::{self, WebCoverageSettings};
use super::{WebMapExportError, WebMapOptions, failed};

pub(super) const MERCATOR_LATITUDE_LIMIT: f64 = 85.051_128_779_806_6;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum ExportScope {
    #[default]
    Visible,
    Selected,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CoverageStatus {
    Disabled,
    Absent,
    Mismatch,
    Included,
}

#[derive(Clone, PartialEq)]
pub(crate) struct WebMapSourceIdentity {
    document_epoch: u64,
    authored_revision: u64,
    topology_revision: u64,
    graph: NodeListIdentity,
    title: String,
    scope: ExportScope,
    selected: BTreeSet<NodeId>,
    initial_site: Option<NodeId>,
    coverage: Option<WebCoverageSettings>,
    frequency_bits: u64,
    managers: ProfileManagerIdentity,
    terrain_revision: u64,
    worldcover_revision: u64,
    aggregate_revision: AggregateRevision,
    population_source_identity: [u8; 32],
    ambient_noise: crate::engine::ambient_noise::AmbientNoiseConfig,
    propagation: propagation::PropagationSettings,
    land_cover: landcover::LandCoverConfig,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AggregateRevision {
    Off,
    Checking,
    Ready(AggregateData),
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct AggregateData {
    terrain: u64,
    terrain_deleted: u64,
    terrain_clear: u64,
    land_cover: usize,
    crop_generation: u64,
    land_cover_clear: u64,
    surface: u64,
    surface_clear: u64,
}

impl AggregateData {
    /// Counter reads only. `ready_data_revision` requests a worker refresh if
    /// needed. Include the disk generation for crops that were never decoded.
    fn ready(
        terrain: &terrain::TerrainManager,
        land: &Arc<landcover::LandCoverManager>,
    ) -> Option<Self> {
        use disk_cache::{CacheCategory, clear_revision, land_cover_crop_generation};
        let crop_generation = land_cover_crop_generation();
        let land_cover_clear = clear_revision(CacheCategory::LandCover);
        let land_cover = land.ready_data_revision()?;
        let data = Self {
            terrain: terrain.terrain_data_version(),
            terrain_deleted: terrain.scene_deletion_revision(),
            terrain_clear: clear_revision(CacheCategory::Terrain),
            land_cover,
            crop_generation,
            land_cover_clear,
            surface: itm_dsm::data_revision(),
            surface_clear: clear_revision(CacheCategory::LidarSurfaces),
        };
        (crop_generation == land_cover_crop_generation()
            && land_cover_clear == clear_revision(CacheCategory::LandCover))
        .then_some(data)
    }
}

#[derive(Clone)]
struct ProfileManagerIdentity {
    terrain: Weak<terrain::TerrainManager>,
    land_cover: Weak<landcover::LandCoverManager>,
    population: Weak<population::PopulationManager>,
}

impl PartialEq for ProfileManagerIdentity {
    fn eq(&self, other: &Self) -> bool {
        self.terrain.ptr_eq(&other.terrain)
            && self.land_cover.ptr_eq(&other.land_cover)
            && self.population.ptr_eq(&other.population)
    }
}

impl WebMapSourceIdentity {
    pub(super) fn from_app(app: &RidgeCastApp, options: &WebMapOptions) -> Self {
        let scope = options.scope;
        let aggregate_revision = if options.aggregate.is_some() {
            AggregateData::ready(&app.terrain_manager, &app.land_cover_manager)
                .map_or(AggregateRevision::Checking, AggregateRevision::Ready)
        } else {
            AggregateRevision::Off
        };
        Self {
            document_epoch: app.network_document.epoch,
            authored_revision: app.network_document.authored_revision(),
            topology_revision: app.mesh.topology_revision(),
            graph: app.mesh.node_list_identity(),
            title: app
                .current_network_path
                .as_deref()
                .and_then(std::path::Path::file_stem)
                .map(|stem| stem.to_string_lossy().into_owned())
                .unwrap_or_else(|| "Untitled network".to_owned()),
            scope,
            selected: match scope {
                ExportScope::Visible => BTreeSet::new(),
                ExportScope::Selected => app.selection.selected_nodes.iter().copied().collect(),
            },
            initial_site: if app.selection.selected_nodes.len() == 1 {
                app.selection.selected_nodes.iter().next().copied()
            } else {
                None
            },
            coverage: (options.include_coverage || options.aggregate.is_some())
                .then(|| WebCoverageSettings::from_app(app)),
            frequency_bits: app.mesh.frequency_mhz.to_bits(),
            managers: ProfileManagerIdentity {
                terrain: Arc::downgrade(&app.terrain_manager),
                land_cover: Arc::downgrade(&app.land_cover_manager),
                population: Arc::downgrade(&app.population_manager),
            },
            terrain_revision: app.terrain_manager.configuration_revision(),
            worldcover_revision: app.land_cover_manager.worldcover_configuration_revision(),
            aggregate_revision,
            population_source_identity: app.population_manager.source_identity(),
            ambient_noise: app.mesh.config.ambient_noise.clone(),
            propagation: app.radio_settings.propagation_settings.clone(),
            land_cover: app.land_cover_config.clone(),
        }
    }

    pub(super) fn checking_aggregate_sources(&self) -> bool {
        self.aggregate_revision == AggregateRevision::Checking
    }

    /// Retry limits follow authored RF inputs, independent of data arrivals,
    /// refreshed link results or display state.
    pub(super) fn same_aggregate_request(&self, other: &Self) -> bool {
        self.document_epoch == other.document_epoch
            && self.authored_revision == other.authored_revision
            && self.scope == other.scope
            && self.selected == other.selected
            && self.frequency_bits == other.frequency_bits
            && self.ambient_noise == other.ambient_noise
            && self.propagation == other.propagation
            && self.land_cover == other.land_cover
            && matches!((&self.coverage, &other.coverage), (Some(a), Some(b)) if a.same_aggregate_settings(b))
    }
}

pub(crate) struct WebMapCapture {
    identity: WebMapSourceIdentity,
    model: ModelInput,
    coverage_cache: Option<Arc<Mutex<CoverageCache>>>,
    pub(super) terrain: Arc<terrain::TerrainManager>,
    pub(super) land_cover: Arc<landcover::LandCoverManager>,
    pub(super) population: Arc<population::PopulationManager>,
    pub(super) download_generation: u64,
}

struct ModelInput {
    mesh: MeshNetwork,
    title: String,
    scope: ExportScope,
    selected: BTreeSet<NodeId>,
    initial_site: Option<NodeId>,
    fields: BTreeSet<String>,
    include_coverage: bool,
    coverage: Option<Arc<CoverageInput>>,
}

impl WebMapCapture {
    /// Shares immutable data with a worker. Traversal and validation happen on that worker.
    pub(crate) fn from_app(
        app: &RidgeCastApp,
        fields: BTreeSet<String>,
        identity: WebMapSourceIdentity,
        prepared_coverage: Option<Arc<CoverageInput>>,
    ) -> Self {
        let include_coverage = identity.coverage.is_some();
        Self {
            model: ModelInput {
                mesh: app.mesh.analysis_source_snapshot(),
                title: identity.title.clone(),
                scope: identity.scope,
                selected: identity.selected.clone(),
                initial_site: identity.initial_site,
                fields,
                include_coverage,
                coverage: prepared_coverage,
            },
            identity,
            coverage_cache: include_coverage.then(|| Arc::clone(&app.coverage_display.cache_mgr)),
            terrain: Arc::clone(&app.terrain_manager),
            land_cover: Arc::clone(&app.land_cover_manager),
            population: Arc::clone(&app.population_manager),
            download_generation: crate::engine::download_tracker::cancel_all_generation(),
        }
    }

    pub(super) fn prepare_coverage(
        &mut self,
        control: &ExportControl,
    ) -> Result<(), WebMapExportError> {
        let (Some(settings), Some(cache)) = (&self.identity.coverage, &self.coverage_cache) else {
            return Ok(());
        };
        if self.model.coverage.is_some() {
            return Ok(());
        }
        let nodes = self
            .model
            .coverage_nodes(control)
            .map_err(|message| failed(control, message))?;
        if !nodes.is_empty() {
            self.check_aggregate_data(control)?;
            let coverage = rf::calculate(self, settings, cache, nodes, control)?;
            // A cold solve can warm the caches. Its original generations can
            // no longer attest the cells, so the preview retries on a fresh key.
            self.check_aggregate_data(control)?;
            self.model.coverage = Some(Arc::new(coverage));
        }
        Ok(())
    }

    pub(super) fn prepared_coverage(&self) -> Option<Arc<CoverageInput>> {
        self.model.coverage.clone()
    }

    pub(super) fn frequency_mhz(&self) -> f64 {
        self.model.mesh.frequency_mhz
    }

    pub(super) fn includes_all_visible_sites(&self) -> bool {
        self.model.scope == ExportScope::Visible
    }

    pub(super) fn land_cover_settings(&self) -> &landcover::LandCoverConfig {
        &self.identity.land_cover
    }

    pub(super) fn propagation_settings(&self) -> &propagation::PropagationSettings {
        &self.identity.propagation
    }

    pub(super) fn ambient_noise_settings(
        &self,
    ) -> &crate::engine::ambient_noise::AmbientNoiseConfig {
        &self.model.mesh.config.ambient_noise
    }

    pub(crate) fn available_fields(&self) -> BTreeSet<String> {
        self.model
            .mesh
            .nodes()
            .filter(|node| self.model.in_scope(node) && valid_site_position(node))
            .flat_map(|node| node.attributes.keys().cloned())
            .collect()
    }

    pub(crate) fn coverage_status(&self) -> CoverageStatus {
        self.model.coverage_status()
    }

    pub(crate) fn coverage(&self) -> Option<&CoverageInput> {
        self.model.coverage()
    }

    pub(super) fn profile_identity(&self, pair: PairKey) -> Option<LinkEvaluationIdentity> {
        let identity = LinkEvaluationIdentity {
            document_epoch: self.identity.document_epoch,
            authored_revision: self.identity.authored_revision,
            propagation: self.identity.propagation.clone(),
            land_cover: self.identity.land_cover.clone(),
            ambient_noise: self.model.mesh.config.ambient_noise.clone(),
            frequency_mhz: self.model.mesh.frequency_mhz,
            source: self.model.mesh.resolve_node(pair.a)?,
            target: self.model.mesh.resolve_node(pair.b)?,
        };
        identity.has_schedulable_inputs().then_some(identity)
    }

    /// Worker only. Style, site labels, link recomputations and unrelated
    /// document edits can change revisions without changing the RF grid.
    pub(super) fn same_aggregate_inputs(
        &self,
        candidate: &Self,
        control: &ExportControl,
    ) -> Result<bool, String> {
        let (a, b) = (&self.identity, &candidate.identity);
        if a.document_epoch != b.document_epoch
            || a.scope != b.scope
            || a.frequency_bits != b.frequency_bits
            || a.managers != b.managers
            || a.terrain_revision != b.terrain_revision
            || a.worldcover_revision != b.worldcover_revision
            || a.aggregate_revision != b.aggregate_revision
            || a.population_source_identity != b.population_source_identity
            || a.ambient_noise != b.ambient_noise
            || a.propagation != b.propagation
            || a.land_cover != b.land_cover
            || !matches!((&a.coverage, &b.coverage), (Some(a), Some(b)) if a.same_aggregate_settings(b))
        {
            return Ok(false);
        }
        let (original, current) = (&self.model, &candidate.model);
        let mut count = 0;
        for node in original.mesh.nodes() {
            control.check()?;
            if !original.in_coverage_scope(node) {
                continue;
            }
            if !current
                .mesh
                .get_node(node.id)
                .is_some_and(|other| current.in_coverage_scope(other))
            {
                return Ok(false);
            }
            let (Some(mut previous), Some(mut next)) = (
                original.mesh.resolve_node(node.id),
                current.mesh.resolve_node(node.id),
            ) else {
                return Ok(false);
            };
            previous.name.clear();
            next.name.clear();
            if previous != next {
                return Ok(false);
            }
            count += 1usize;
        }
        let mut current_count = 0;
        for node in current.mesh.nodes() {
            control.check()?;
            current_count += usize::from(current.in_coverage_scope(node));
        }
        Ok(count == current_count)
    }

    /// Live caches may gain data. A settings edit invalidates a chart in preparation.
    pub(super) fn profile_settings_current(&self) -> bool {
        self.identity.terrain_revision.is_multiple_of(2)
            && self.identity.worldcover_revision.is_multiple_of(2)
            && self.terrain.configuration_revision() == self.identity.terrain_revision
            && self.land_cover.worldcover_configuration_revision()
                == self.identity.worldcover_revision
            && self.population.source_identity() == self.identity.population_source_identity
    }

    pub(super) fn check_aggregate_data(
        &self,
        control: &ExportControl,
    ) -> Result<(), WebMapExportError> {
        let current = match self.identity.aggregate_revision {
            AggregateRevision::Off => true,
            AggregateRevision::Checking => false,
            AggregateRevision::Ready(expected) => {
                self.profile_settings_current()
                    && AggregateData::ready(&self.terrain, &self.land_cover) == Some(expected)
            }
        };
        if !current {
            return Err(failed(
                control,
                "Coverage sources changed. Review the refreshed map before exporting again.".into(),
            ));
        }
        Ok(())
    }
}

impl ModelInput {
    fn in_scope(&self, node: &NodeProfile) -> bool {
        !node.hidden && (self.scope == ExportScope::Visible || self.selected.contains(&node.id))
    }

    fn in_coverage_scope(&self, node: &NodeProfile) -> bool {
        self.in_scope(node) && coverage_radio_is_eligible(node) && valid_site_position(node)
    }

    fn coverage_nodes(&self, control: &ExportControl) -> Result<Vec<ResolvedNodeProfile>, String> {
        let mut nodes = Vec::new();
        for node in self.mesh.nodes() {
            control.check()?;
            if self.in_coverage_scope(node)
                && let Some(resolved) = self.mesh.resolve_node(node.id)
            {
                nodes.push(resolved);
            }
        }
        nodes.sort_by_key(|node| node.id);
        Ok(nodes)
    }

    fn coverage_status(&self) -> CoverageStatus {
        if !self.include_coverage {
            return CoverageStatus::Disabled;
        }
        let Some(coverage) = &self.coverage else {
            return CoverageStatus::Absent;
        };
        if coverage.metadata.contributors.is_empty() {
            return CoverageStatus::Absent;
        }
        if coverage.metadata.contributors.len()
            == self
                .mesh
                .nodes()
                .filter(|node| self.in_coverage_scope(node))
                .count()
            && coverage.metadata.contributors.iter().all(|contributor| {
                self.mesh
                    .get_node(contributor.id)
                    .is_some_and(|node| self.in_coverage_scope(node))
            })
        {
            CoverageStatus::Included
        } else {
            CoverageStatus::Mismatch
        }
    }

    fn coverage(&self) -> Option<&CoverageInput> {
        self.coverage
            .as_deref()
            .filter(|_| self.coverage_status() == CoverageStatus::Included)
    }
}

pub(crate) struct CoverageInput {
    pub(super) metadata: CoverageRunMetadata,
    pub(super) cells: Vec<HexCell>,
    pub(super) fade_threshold_db: f64,
}

impl CoverageInput {
    pub(crate) fn cell_count(&self) -> usize {
        self.cells.len()
    }

    pub(crate) fn contributor_names(&self) -> impl Iterator<Item = &str> {
        self.metadata
            .contributors
            .iter()
            .map(|node| node.name.as_str())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
pub(crate) struct PairKey {
    pub(crate) a: NodeId,
    pub(crate) b: NodeId,
}

impl PairKey {
    pub(crate) fn new(source_id: NodeId, target_id: NodeId) -> Option<Self> {
        (source_id != target_id).then_some(Self {
            a: source_id.min(target_id),
            b: source_id.max(target_id),
        })
    }
}

#[derive(Serialize)]
pub(crate) struct WebMapModel {
    pub(crate) schema_version: u32,
    pub(crate) title: String,
    /// Southwest and northeast corners, `[longitude, latitude]`. East may exceed 180°.
    pub(crate) bounds: [[f64; 2]; 2],
    pub(crate) sites: Vec<WebSite>,
    pub(crate) pairs: Vec<WebPair>,
    pub(crate) initial_site: Option<NodeId>,
    pub(crate) coverage: Option<WebCoverageSummary>,
    pub(crate) notices: Vec<String>,
}

#[derive(Serialize)]
pub(crate) struct WebSite {
    pub(crate) id: NodeId,
    pub(crate) name: String,
    pub(crate) position: [f64; 2],
    pub(crate) kind: &'static str,
    pub(crate) enabled: bool,
    pub(crate) antenna_height_m: Option<f64>,
    pub(crate) height_reference: Option<&'static str>,
    pub(crate) tx_power_dbm: Option<f64>,
    pub(crate) rx_sensitivity_dbm: Option<f64>,
    pub(crate) antenna_gain_dbi: Option<f64>,
    pub(crate) fields: BTreeMap<String, String>,
}

#[derive(Serialize)]
pub(crate) struct WebPair {
    pub(crate) key: PairKey,
    pub(crate) lines: Vec<[[f64; 2]; 2]>,
    pub(crate) distance_m: f64,
    pub(crate) directions: Vec<WebDirection>,
}

#[derive(Serialize)]
pub(crate) struct WebDirection {
    pub(crate) source_id: NodeId,
    pub(crate) target_id: NodeId,
    pub(crate) path_loss_db: Option<f64>,
    pub(crate) snr_db: Option<f64>,
    pub(crate) rsl_dbm: Option<f64>,
    pub(crate) model: String,
}

#[derive(Serialize)]
pub(crate) struct WebCoverageSummary {
    pub(crate) description: String,
    pub(crate) direction_label: &'static str,
    pub(crate) grid_resolution_m: f64,
    pub(crate) unavailable_paths: usize,
    pub(crate) surface_fallback_radios: usize,
    pub(crate) visible_cells: usize,
    pub(crate) contributors: Vec<String>,
    pub(crate) legend: Vec<WebCoverageLegendEntry>,
    pub(crate) fade_legend: Vec<WebCoverageLegendEntry>,
}

#[derive(Serialize)]
pub(crate) struct WebCoverageLegendEntry {
    pub(crate) label: String,
    pub(crate) rgba: [u8; 4],
}

pub(crate) fn build_model(
    capture: &WebMapCapture,
    control: &ExportControl,
) -> Result<WebMapModel, String> {
    build_model_from(&capture.model, control)
}

fn build_model_from(input: &ModelInput, control: &ExportControl) -> Result<WebMapModel, String> {
    let mut sites = BTreeMap::new();
    let mut bounds = BoundsAccumulator::default();
    let mut rejected_sites = 0;
    for node in input.mesh.nodes().filter(|node| input.in_scope(node)) {
        control.check()?;
        if !valid_site_position(node) {
            rejected_sites += 1;
            continue;
        }
        let position = [node.lon, node.lat];
        bounds.add(position);
        let radio = (node.node_type != crate::graph::models::NodeType::Marker)
            .then(|| input.mesh.resolve_node(node.id))
            .flatten();
        sites.insert(
            node.id,
            WebSite {
                id: node.id,
                name: node.active_name(),
                position,
                kind: node.node_type.label(),
                enabled: node.enabled,
                antenna_height_m: radio
                    .as_ref()
                    .and_then(|radio| finite(radio.antenna_height_agl)),
                height_reference: radio.as_ref().map(|radio| {
                    match radio.antenna_height_reference {
                        HeightReference::Ground => "Above ground",
                        HeightReference::Surface => "Above surface",
                    }
                }),
                tx_power_dbm: radio.as_ref().and_then(|radio| finite(radio.tx_power_dbm)),
                rx_sensitivity_dbm: radio
                    .as_ref()
                    .and_then(|radio| finite(radio.rx_sensitivity_dbm)),
                antenna_gain_dbi: radio
                    .as_ref()
                    .and_then(|radio| finite(radio.antenna_gain_dbi)),
                fields: input
                    .fields
                    .iter()
                    .filter_map(|key| {
                        node.attributes
                            .get(key)
                            .map(|value| (key.clone(), value.clone()))
                    })
                    .collect(),
            },
        );
    }
    if sites.is_empty() {
        return Err(if rejected_sites == 0 {
            "The export scope has no visible sites.".into()
        } else {
            format!(
                "The export scope has no sites with coordinates supported by Web Mercator ({rejected_sites} rejected)."
            )
        });
    }
    let mut pairs = BTreeMap::new();
    for link in input.mesh.links() {
        control.check()?;
        let Some(key) = PairKey::new(link.source_id, link.target_id) else {
            continue;
        };
        let (Some(site_a), Some(site_b)) = (sites.get(&key.a), sites.get(&key.b)) else {
            continue;
        };
        let pair = pairs.entry(key).or_insert_with(|| WebPair {
            key,
            lines: pair_lines(site_a.position, site_b.position),
            distance_m: terrain::haversine_distance_m(
                site_a.position[1],
                site_a.position[0],
                site_b.position[1],
                site_b.position[0],
            ),
            directions: Vec::new(),
        });
        pair.directions.push(WebDirection {
            source_id: link.source_id,
            target_id: link.target_id,
            path_loss_db: finite(link.path_loss_db),
            snr_db: finite(link.snr_db),
            rsl_dbm: finite(link.rsl_dbm),
            model: link.provenance.badge(),
        });
    }
    let mut pairs: Vec<_> = pairs.into_values().collect();
    for pair in &mut pairs {
        pair.directions.sort_by_key(|direction| direction.source_id);
    }
    let mut notices = Vec::new();
    if rejected_sites > 0 {
        notices.push(format!(
            "Omitted {rejected_sites} sites with invalid longitude or latitude outside Web Mercator."
        ));
    }
    if input.coverage_status() == CoverageStatus::Mismatch {
        notices.push(
            "Coverage omitted because its completed RF run did not match the radios in the export."
                .into(),
        );
    }
    let coverage = if let Some(input) = input.coverage() {
        let metadata = &input.metadata;
        let mut owner_colors = BTreeMap::<NodeId, BTreeSet<[u8; 4]>>::new();
        let mut unavailable_colors = BTreeSet::new();
        for cell in &input.cells {
            control.check()?;
            if !cell_is_visible(cell)
                && !(cell.best_unit.is_some() && cell.snr_db >= input.fade_threshold_db)
            {
                continue;
            }
            if cell.unavailable_offline {
                unavailable_colors.insert(cell_color(cell));
            } else if cell.color_rgba.3 != 0
                && let Some(owner) = if metadata.contributors.len() == 1 {
                    metadata.contributors.first()
                } else {
                    cell.best_unit
                        .as_ref()
                        .and_then(|best| best.nodes.get(best.winner_index as usize))
                }
            {
                owner_colors
                    .entry(owner.id)
                    .or_default()
                    .insert(cell_color(cell));
            }
            for &(latitude, longitude) in &cell.polygon {
                if longitude.is_finite()
                    && (-MERCATOR_LATITUDE_LIMIT..=MERCATOR_LATITUDE_LIMIT).contains(&latitude)
                {
                    bounds.add([wrap_longitude(longitude), latitude]);
                }
            }
        }
        let mut legend = serving_legend(metadata, &owner_colors);
        legend.extend(
            unavailable_colors
                .into_iter()
                .map(|rgba| WebCoverageLegendEntry {
                    label: "Terrain unavailable".to_owned(),
                    rgba,
                }),
        );
        Some(WebCoverageSummary {
            description: metadata.description.clone(),
            direction_label: metadata.direction_label,
            grid_resolution_m: metadata.grid_resolution_m,
            unavailable_paths: metadata.outcome.unavailable_paths,
            surface_fallback_radios: metadata.outcome.surface_fallback_radios,
            visible_cells: metadata.outcome.visible_cells,
            contributors: input.contributor_names().map(str::to_owned).collect(),
            legend,
            fade_legend: fade_margin_legend(metadata.colors),
        })
    } else {
        None
    };
    Ok(WebMapModel {
        schema_version: 1,
        title: input.title.clone(),
        bounds: bounds.finish(),
        initial_site: input.initial_site.filter(|id| sites.contains_key(id)),
        sites: sites.into_values().collect(),
        pairs,
        coverage,
        notices,
    })
}

fn serving_legend(
    metadata: &CoverageRunMetadata,
    owner_colors: &BTreeMap<NodeId, BTreeSet<[u8; 4]>>,
) -> Vec<WebCoverageLegendEntry> {
    metadata
        .contributors
        .iter()
        .filter_map(|contributor| {
            let colors = owner_colors.get(&contributor.id)?;
            let rgba = *colors.first().filter(|_| colors.len() == 1)?;
            Some(WebCoverageLegendEntry {
                label: contributor.name.clone(),
                rgba,
            })
        })
        .collect()
}

fn fade_margin_legend(colors: CoverageColorScale) -> Vec<WebCoverageLegendEntry> {
    let labels = if colors.smooth {
        [
            format!("Good color at ≥ {:.1} dB", colors.good),
            format!("Fair color at {:.1} dB", colors.fair),
            format!("Marginal color at {:.1} dB", colors.marginal),
            format!("Poor color at ≤ {:.1} dB", colors.marginal - 10.0),
        ]
    } else {
        [
            format!("Good ≥ {:.1} dB", colors.good),
            format!("Fair ≥ {:.1} dB", colors.fair),
            format!("Marginal > {:.1} dB", colors.marginal),
            format!("Poor ≤ {:.1} dB", colors.marginal),
        ]
    };
    SignalBand::ALL
        .into_iter()
        .zip(labels)
        .map(|(band, label)| {
            let (red, green, blue) = band.rgb();
            WebCoverageLegendEntry {
                label,
                rgba: [red, green, blue, STANDARD_COVERAGE_ALPHA],
            }
        })
        .collect()
}

fn valid_site_position(node: &NodeProfile) -> bool {
    (-180.0..=180.0).contains(&node.lon)
        && (-MERCATOR_LATITUDE_LIMIT..=MERCATOR_LATITUDE_LIMIT).contains(&node.lat)
}

pub(super) fn finite(value: f64) -> Option<f64> {
    value.is_finite().then_some(value)
}

pub(super) fn cell_is_visible(cell: &HexCell) -> bool {
    cell.color_rgba.3 > 0 || cell.unavailable_offline
}

pub(super) fn wrap_longitude(longitude: f64) -> f64 {
    if (-180.0..180.0).contains(&longitude) {
        longitude
    } else {
        (longitude + 180.0).rem_euclid(360.0) - 180.0
    }
}

pub(super) fn crosses_antimeridian(a: f64, b: f64) -> bool {
    (a - b).abs() > 180.0
}

fn pair_lines(a: [f64; 2], b: [f64; 2]) -> Vec<[[f64; 2]; 2]> {
    if !crosses_antimeridian(a[0], b[0]) {
        return vec![[a, b]];
    }
    let edge = if a[0] > b[0] { 180.0 } else { -180.0 };
    let unwrapped_b = b[0] + edge * 2.0;
    let delta = unwrapped_b - a[0];
    if delta == 0.0 {
        return vec![[a, [a[0], b[1]]]];
    }
    // Draw a straight segment in the viewer's projected plane. Interpolating
    // latitude directly would kink the segment at the join at high latitude.
    let y_a = super::super::coverage_export::lat_to_world_y(a[1], 1.0);
    let y_b = super::super::coverage_export::lat_to_world_y(b[1], 1.0);
    let fraction = (edge - a[0]) / delta;
    let edge_y = y_a + fraction * (y_b - y_a);
    let lat = (std::f64::consts::PI * (1.0 - 2.0 * edge_y))
        .sinh()
        .atan()
        .to_degrees();
    let mut lines = Vec::with_capacity(2);
    if fraction > 0.0 {
        lines.push([a, [edge, lat]]);
    }
    if fraction < 1.0 {
        lines.push([[-edge, lat], b]);
    }
    lines
}

#[derive(Default)]
pub(super) struct BoundsAccumulator {
    longitudes: Vec<f64>,
    latitude: Option<(f64, f64)>,
}

impl BoundsAccumulator {
    pub(super) fn add(&mut self, [lon, lat]: [f64; 2]) {
        self.longitudes.push(wrap_longitude(lon));
        self.latitude = Some(self.latitude.map_or((lat, lat), |(south, north)| {
            (south.min(lat), north.max(lat))
        }));
    }

    pub(super) fn finish(mut self) -> [[f64; 2]; 2] {
        let (mut south, mut north) = self.latitude.expect("nonempty export geometry");
        self.longitudes.sort_unstable_by(f64::total_cmp);
        let lowest = self.longitudes[0];
        let highest = *self.longitudes.last().expect("nonempty export geometry");
        let (mut west, mut east, _) = self.longitudes.windows(2).fold(
            (lowest, highest, lowest + 360.0 - highest),
            |best, adjacent| {
                let gap = adjacent[1] - adjacent[0];
                if gap > best.2 {
                    (adjacent[1], adjacent[0] + 360.0, gap)
                } else {
                    best
                }
            },
        );
        const PADDING: f64 = 0.005;
        if west == east {
            west -= PADDING;
            east += PADDING;
        }
        if south == north {
            south = (south - PADDING).max(-MERCATOR_LATITUDE_LIMIT);
            north = (north + PADDING).min(MERCATOR_LATITUDE_LIMIT);
        }
        [[west, south], [east, north]]
    }
}

#[cfg(test)]
pub(super) fn coverage_fixture(cells: Vec<HexCell>, resolution: f64) -> CoverageInput {
    CoverageInput {
        cells,
        fade_threshold_db: 0.0,
        metadata: CoverageRunMetadata {
            version: 1,
            mode: crate::jobs::CoverageMode::TxCoverage,
            merge: crate::jobs::CoverageMergeMode::MaxFadeMargin,
            contributors: vec![crate::jobs::CoverageNodeSummary {
                id: 1,
                name: "Tower".into(),
            }]
            .into(),
            grid_resolution_m: resolution,
            outcome: crate::jobs::CoverageOutcome {
                visible_cells: 11,
                unavailable_paths: 5,
                surface_fallback_radios: 1,
                ..Default::default()
            },
            description: "Completed RF run".into(),
            direction_label: "Downlink (TX)",
            colors: crate::coverage_bands::CoverageColorScale {
                good: 20.0,
                fair: 10.0,
                marginal: 5.0,
                smooth: false,
            },
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::coverage_workspace::full_rf_source_is_current;
    use crate::graph::models::{DirectedLink, NodeType};

    fn input() -> ModelInput {
        ModelInput {
            mesh: MeshNetwork::new(),
            title: "Fixture".into(),
            scope: ExportScope::Visible,
            selected: BTreeSet::new(),
            initial_site: None,
            fields: BTreeSet::from(["public".into()]),
            include_coverage: true,
            coverage: None,
        }
    }

    fn node(id: NodeId, lon: f64, lat: f64) -> NodeProfile {
        NodeProfile {
            id,
            name: format!("Site {id}"),
            lon,
            lat,
            ..NodeProfile::default()
        }
    }

    fn link(source_id: NodeId, target_id: NodeId, snr_db: f64) -> DirectedLink {
        DirectedLink {
            source_id,
            target_id,
            snr_db,
            path_loss_db: 110.0,
            rsl_dbm: -92.0,
            receiver_noise: None,
            provenance: Default::default(),
        }
    }

    #[test]
    fn web_map_scope_excludes_hidden_and_outside_links() {
        let mut fixture = input();
        let mut tower = node(1, -122.0, 47.0);
        tower.attributes = BTreeMap::from([
            ("public".into(), "Share".into()),
            ("private".into(), "Keep".into()),
        ]);
        fixture.mesh.add_node(tower);
        fixture.mesh.add_node(node(2, -122.1, 47.0));
        fixture.mesh.add_node(NodeProfile {
            hidden: true,
            ..node(3, -122.0, 47.1)
        });
        fixture.mesh.add_node(node(4, -123.0, 47.1));
        for target in 2..=4 {
            fixture.mesh.add_link(link(1, target, 9.0));
        }
        let visible = build_model_from(&fixture, &ExportControl::default()).unwrap();
        assert_eq!(
            visible.sites.iter().map(|site| site.id).collect::<Vec<_>>(),
            [1, 2, 4]
        );
        assert_eq!(visible.pairs.len(), 2);
        fixture.scope = ExportScope::Selected;
        fixture.selected = BTreeSet::from([1, 2, 3]);
        let selected = build_model_from(&fixture, &ExportControl::default()).unwrap();
        assert_eq!(
            selected
                .sites
                .iter()
                .map(|site| site.id)
                .collect::<Vec<_>>(),
            [1, 2]
        );
        assert_eq!(
            selected.sites[0].fields,
            BTreeMap::from([("public".into(), "Share".into())])
        );
        assert_eq!(selected.pairs.len(), 1);
        assert_eq!(selected.pairs[0].key, PairKey { a: 1, b: 2 });
    }

    #[test]
    fn web_map_preserves_directed_records() {
        let mut fixture = input();
        for id in 1..=3 {
            fixture
                .mesh
                .add_node(node(id, -120.0 - f64::from(id), 45.0));
        }
        fixture.mesh.add_link(link(2, 1, 3.0));
        fixture.mesh.add_link(link(1, 3, f64::INFINITY));
        fixture.mesh.add_link(link(1, 2, 11.0));
        let model = build_model_from(&fixture, &ExportControl::default()).unwrap();
        let first = &model.pairs[0];
        assert_eq!(first.key, PairKey { a: 1, b: 2 });
        assert_eq!(
            first
                .directions
                .iter()
                .map(|d| (d.source_id, d.target_id, d.snr_db))
                .collect::<Vec<_>>(),
            [(1, 2, Some(11.0)), (2, 1, Some(3.0))]
        );
        let second = &model.pairs[1];
        assert_eq!(second.key, PairKey { a: 1, b: 3 });
        assert_eq!(second.directions.len(), 1);
        assert_eq!(second.directions[0].source_id, 1);
        assert_eq!(second.directions[0].snr_db, None);
    }

    #[test]
    fn web_map_coverage_follows_export_scope_and_keeps_the_initial_site() {
        let mut fixture = input();
        fixture.mesh.add_node(node(1, -123.0, 47.0));
        fixture.mesh.add_node(node(2, -123.1, 47.0));
        fixture.mesh.add_node(NodeProfile {
            enabled: false,
            ..node(3, -123.2, 47.0)
        });
        fixture.mesh.add_node(NodeProfile {
            node_type: NodeType::Marker,
            ..node(4, -123.3, 47.0)
        });
        fixture.mesh.add_node(NodeProfile {
            hidden: true,
            ..node(5, -123.4, 47.0)
        });
        let coverage_ids = |input: &ModelInput| {
            input
                .coverage_nodes(&ExportControl::default())
                .unwrap()
                .into_iter()
                .map(|radio| radio.id)
                .collect::<Vec<_>>()
        };
        assert_eq!(coverage_ids(&fixture), [1, 2]);
        fixture.selected.insert(1);
        fixture.initial_site = Some(1);
        assert_eq!(coverage_ids(&fixture), [1, 2]);
        assert_eq!(
            build_model_from(&fixture, &ExportControl::default())
                .unwrap()
                .initial_site,
            Some(1)
        );

        fixture.scope = ExportScope::Selected;
        fixture.selected = BTreeSet::from([1, 3, 4, 5]);
        assert_eq!(coverage_ids(&fixture), [1]);
        fixture.initial_site = Some(5);
        assert_eq!(
            build_model_from(&fixture, &ExportControl::default())
                .unwrap()
                .initial_site,
            None
        );
    }

    #[test]
    fn web_map_rejects_coverage_for_only_one_of_two_exported_radios() {
        let mut fixture = input();
        fixture.mesh.add_node(node(1, -123.0, 47.0));
        fixture.mesh.add_node(node(2, -123.1, 47.0));
        fixture.selected.insert(1);
        fixture.coverage = Some(Arc::new(coverage_fixture(Vec::new(), 50.0)));
        assert!(
            build_model_from(&fixture, &ExportControl::default())
                .unwrap()
                .coverage
                .is_none()
        );
    }

    #[test]
    fn web_map_accepts_only_matching_completed_coverage() {
        let mut fixture = input();
        fixture.mesh.add_node(node(1, -123.0, 47.0));
        assert!(!full_rf_source_is_current(7, 7, true, true));
        assert!(!full_rf_source_is_current(6, 7, true, false));
        assert!(!full_rf_source_is_current(7, 7, false, false));
        assert!(full_rf_source_is_current(7, 7, true, false));
        assert!(
            build_model_from(&fixture, &ExportControl::default())
                .unwrap()
                .coverage
                .is_none()
        );
        fixture.coverage = Some(Arc::new(coverage_fixture(Vec::new(), 50.0)));
        let model = build_model_from(&fixture, &ExportControl::default()).unwrap();
        let coverage = model.coverage.unwrap();
        assert_eq!(coverage.unavailable_paths, 5);
        assert_eq!(coverage.surface_fallback_radios, 1);
        assert_eq!(coverage.visible_cells, 11);
        assert_eq!(coverage.contributors, ["Tower"]);
        fixture.mesh.add_node(node(2, -123.1, 47.0));
        fixture.scope = ExportScope::Selected;
        fixture.selected = BTreeSet::from([2]);
        let model = build_model_from(&fixture, &ExportControl::default()).unwrap();
        assert!(model.coverage.is_none());
        assert!(model.notices[0].contains("did not match the radios"));
        fixture.scope = ExportScope::Visible;
        fixture.mesh.update_node(
            1,
            NodeProfile {
                hidden: true,
                ..node(1, -123.0, 47.0)
            },
        );
        let model = build_model_from(&fixture, &ExportControl::default()).unwrap();
        assert!(model.coverage.is_none());
    }

    #[test]
    fn web_map_validates_coordinates_and_bounds() {
        let mut fixture = input();
        fixture.mesh.add_node(node(1, 179.9, 51.0));
        fixture.mesh.add_node(node(2, f64::NAN, 1.0));
        fixture.mesh.add_node(node(3, -125.0, 94.0));
        let model = build_model_from(&fixture, &ExportControl::default()).unwrap();
        assert_eq!(model.sites[0].position, [179.9, 51.0]);
        assert_eq!(model.sites.len(), 1);
        assert!(model.bounds[0][0] < 179.9 && model.bounds[1][0] > 179.9);
        assert!(model.bounds[0][1] < 51.0 && model.bounds[1][1] > 51.0);
        assert!(model.notices[0].contains("Omitted 2 sites"));
        fixture.mesh.add_node(node(4, -179.9, 52.0));
        fixture.mesh.add_link(link(1, 4, 9.0));
        let model = build_model_from(&fixture, &ExportControl::default()).unwrap();
        assert_eq!(model.bounds, [[179.9, 51.0], [180.1, 52.0]]);
        assert_eq!(model.pairs[0].lines.len(), 2);
        assert_eq!(model.pairs[0].lines[0][1][0], 180.0);
        assert_eq!(model.pairs[0].lines[1][0][0], -180.0);
    }

    #[test]
    fn web_map_keeps_antipodal_link_distance_finite() {
        let mut fixture = input();
        fixture.mesh.add_node(node(1, 0.0, 0.0074));
        fixture.mesh.add_node(node(2, 180.0, -0.0074));
        fixture.mesh.add_link(link(1, 2, 0.0));
        let model = build_model_from(&fixture, &ExportControl::default()).unwrap();
        assert!((model.pairs[0].distance_m - std::f64::consts::PI * 6_371_000.0).abs() < 1.0);
    }
}
