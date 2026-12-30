//! Editable provider metadata. Reading the snapshot never touches the filesystem.
//!
//! Source bindings select registered discovery and numerical readers. Runtime
//! validation rejects unsupported adapter claims and preserves provenance.

use crate::engine::geodata_sources::MirrorEndpoint;
use crate::engine::propagation::DsmSource;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

const CHECKOUT_CATALOG_PATH: &str = "resources/sources/lidar_sources.json";
const EMBEDDED: &str = include_str!("../../../../../resources/sources/lidar_sources.json");
const MAX_BYTES: usize = 2 * 1024 * 1024;

/// Selection sentinel; individual source IDs remain canonical acquisition identities.
pub const AUTOMATIC_SOURCE_ID: &str = "automatic-regional-first";

/// Acquisition precedence, independent of the provider's coverage completeness.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceTier {
    Regional,
    National,
}

fn default_country() -> String {
    "US".into()
}

fn default_enabled() -> bool {
    true
}

/// Geographic scope used by the source browser; browsing never selects RF inputs.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum SourceFilter {
    #[default]
    All,
    National,
    State(String),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SourceCatalog {
    pub schema_version: u32,
    pub catalog_id: String,
    pub updated_on: String,
    pub default_source_id: String,
    pub sources: Vec<LidarSource>,
    #[serde(default)]
    pub states: Vec<SourceState>,
    /// Additive research metadata is retained without making it executable.
    #[serde(flatten, default)]
    pub extensions: serde_json::Map<String, serde_json::Value>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SourceState {
    #[serde(default = "default_country")]
    pub country: String,
    pub code: String,
    pub name: String,
    /// Conservative WGS84 envelope, never a sample acquisition's footprint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bbox: Option<[f64; 4]>,
    pub source_ids: Vec<String>,
    pub national_source_ids: Vec<String>,
    pub usgs_ept_example: serde_json::Value,
    #[serde(flatten, default)]
    pub extensions: serde_json::Map<String, serde_json::Value>,
}

impl SourceState {
    pub fn selector_id(&self) -> String {
        format!("{}-{}", self.country, self.code)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LidarSource {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier: Option<SourceTier>,
    /// Enables this provider in automatic acquisition; manual selection is separate.
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    /// Lower values run first within a tier; ties retain catalog order.
    #[serde(default)]
    pub routing_order: u32,
    pub name: String,
    pub provider: String,
    pub product: String,
    pub description: String,
    pub formats: Vec<String>,
    pub coverage: Coverage,
    pub discovery: Discovery,
    pub delivery: Delivery,
    pub access: Access,
    pub quality: Quality,
    pub ground: Ground,
    pub integration: Integration,
    pub verification: Verification,
    pub cautions: Vec<String>,
    #[serde(flatten, default)]
    pub extensions: serde_json::Map<String, serde_json::Value>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Coverage {
    pub countries: Vec<String>,
    pub regions: Vec<String>,
    pub bbox: Option<[f64; 4]>,
    pub notes: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Discovery {
    pub r#type: String,
    pub url: String,
    pub collections: Vec<String>,
    pub asset_keys: Vec<String>,
    pub parameters: serde_json::Map<String, serde_json::Value>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Delivery {
    pub host_group: String,
    pub independence: String,
    pub spatial_reads: String,
    pub mirrors: Vec<SourceMirror>,
    pub notes: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SourceMirror {
    pub id: String,
    pub label: String,
    pub url_template: String,
    pub enabled: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Access {
    pub cost: String,
    pub authentication: String,
    pub licensing: String,
    pub documentation_url: String,
    pub token_url: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Quality {
    pub resolution_m: Option<f64>,
    pub horizontal_crs: String,
    pub vertical_units: String,
    pub vertical_datum: String,
    pub acquisition_years: Option<[u16; 2]>,
    pub surface_semantics: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Ground {
    pub requirement: String,
    pub matching_source_id: Option<String>,
    pub notes: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Integration {
    pub status: String,
    pub adapter: Option<String>,
    pub reason: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Verification {
    pub checked_on: String,
    pub level: String,
    pub notes: String,
    pub evidence_urls: Vec<String>,
}

impl LidarSource {
    /// Products that can supply above-ground clutter; ground companions stay
    /// in the registry for dependency resolution rather than user selection.
    pub fn provides_surface_clutter(&self) -> bool {
        matches!(
            self.product.as_str(),
            "point_cloud" | "dsm" | "height_above_ground" | "mixed"
        )
    }

    pub fn acquisition_adapter(&self) -> Option<&'static str> {
        crate::engine::lidar::remote::discovery::adapter(self)
    }

    pub(crate) fn delivery_mirrors(&self) -> Vec<MirrorEndpoint> {
        self.delivery
            .mirrors
            .iter()
            .map(|mirror| MirrorEndpoint {
                enabled: mirror.enabled,
                label: mirror.label.clone(),
                url_template: mirror.url_template.clone(),
            })
            .collect()
    }

    pub fn native_provider(&self) -> Option<DsmSource> {
        if self.integration.status != "native" {
            return None;
        }
        match self.integration.adapter.as_deref() {
            Some("usgs_ept") => Some(DsmSource::Usgs3dep),
            Some("noaa_ept") => Some(DsmSource::NoaaDigitalCoast),
            _ => None,
        }
    }
}

impl SourceCatalog {
    pub fn parse(text: &str) -> Result<Self, String> {
        if text.len() > MAX_BYTES {
            return Err("LiDAR source catalog exceeds the 2 MiB limit".into());
        }
        let value: serde_json::Value = serde_json::from_str(text)
            .map_err(|error| format!("Invalid LiDAR source catalog JSON: {error}"))?;
        reject_signed_urls(&value)?;
        let catalog: Self = serde_json::from_value(value)
            .map_err(|error| format!("Invalid LiDAR source catalog fields: {error}"))?;
        catalog.validate()?;
        Ok(catalog)
    }

    pub fn source(&self, id: &str) -> Option<&LidarSource> {
        self.sources.iter().find(|source| source.id == id)
    }

    pub(crate) fn source_configuration_id(&self, id: &str) -> Option<[u8; 32]> {
        let source = self.source(id)?;
        let ground = source
            .ground
            .matching_source_id
            .as_deref()
            .and_then(|id| self.source(id));
        Some(crate::engine::coverage_cache::stable_digest(&(
            crate::engine::lidar::remote::PIPELINE_VERSION,
            &source.id,
            &source.product,
            &source.discovery,
            &source.quality,
            &source.ground,
            ground.map(|g| (&g.id, &g.discovery, &g.quality)),
        )))
    }

    /// Cache identity for the selected acquisition configuration. Keep shipped
    /// legacy roots compatible with existing persisted keys; presentation and
    /// delivery mirror edits do not change measured surface provenance.
    pub(crate) fn request_configuration_id(
        &self,
        provider: DsmSource,
        source_id: Option<&str>,
    ) -> Option<[u8; 32]> {
        if source_id == Some(AUTOMATIC_SOURCE_ID) {
            return Some(self.automatic_configuration_id());
        }
        if let Some(id) = source_id {
            return self.source_configuration_id(id);
        }
        let source = self.native_source(provider)?;
        let stock_root = match provider {
            DsmSource::Usgs3dep => {
                "https://raw.githubusercontent.com/hobuinc/usgs-lidar/master/boundaries/resources.geojson"
            }
            DsmSource::NoaaDigitalCoast => {
                "https://noaa-nos-coastal-lidar-pds.s3.amazonaws.com/entwine/stac/catalog.json"
            }
        };
        (source.discovery.url != stock_root).then(|| {
            crate::engine::coverage_cache::stable_digest(&(
                crate::engine::lidar::remote::PIPELINE_VERSION,
                &source.discovery.url,
            ))
        })
    }

    pub fn native_source(&self, provider: DsmSource) -> Option<&LidarSource> {
        self.sources
            .iter()
            .find(|source| source.native_provider() == Some(provider))
    }

    /// Explicit metadata takes precedence. Legacy national reference lists must
    /// precede region-label inference: national feeds can list sample states.
    pub fn source_tier(&self, source: &LidarSource) -> SourceTier {
        source.tier.unwrap_or_else(|| {
            if self
                .states
                .iter()
                .any(|state| state.national_source_ids.contains(&source.id))
                || source.coverage.regions.is_empty()
            {
                SourceTier::National
            } else {
                SourceTier::Regional
            }
        })
    }

    /// Bare postal codes retain their original US meaning.
    pub fn state(&self, selector: &str) -> Option<&SourceState> {
        let (country, code) = selector.split_once('-').unwrap_or(("US", selector));
        self.states
            .iter()
            .find(|state| state.country == country && state.code == code)
    }

    /// Eligible providers in deterministic regional-before-national order. A
    /// verified source footprint takes precedence over broad administrative
    /// envelopes. Missing or incomplete geography leaves the source eligible.
    pub fn automatic_candidates(&self, bounds: [f64; 4]) -> Vec<&LidarSource> {
        let mut sources: Vec<_> = self
            .sources
            .iter()
            .filter(|source| {
                source.enabled
                    && source.provides_surface_clutter()
                    && source.acquisition_adapter().is_some()
                    && self.source_intersects(source, bounds)
            })
            .collect();
        sources.sort_by_key(|source| (self.source_tier(source), source.routing_order));
        sources
    }

    fn source_intersects(&self, source: &LidarSource, bounds: [f64; 4]) -> bool {
        if !valid_bbox(bounds) {
            return true;
        }
        if let Some(bbox) = source.coverage.bbox {
            return bboxes_intersect(bbox, bounds);
        }
        // National coverage labels can be incomplete research examples.
        if self.source_tier(source) == SourceTier::National {
            // Only filter an explicitly US-only provider. Wide envelopes cover
            // all 50 states, border requests and US territories, including the
            // Aleutian Islands on both sides of the antimeridian. The envelopes
            // are routing hints, not evidence of measured coverage.
            if source.coverage.countries.len() == 1
                && source.coverage.countries[0].eq_ignore_ascii_case("US")
            {
                return US_NATIONAL_ROUTING_ENVELOPES
                    .iter()
                    .any(|envelope| bboxes_intersect(*envelope, bounds));
            }
            return true;
        }
        let belongs = |state: &&SourceState| {
            source.coverage.countries.is_empty()
                || source.coverage.countries.contains(&state.country)
        };
        let mut regions: Vec<_> = self
            .states
            .iter()
            .filter(belongs)
            .filter(|state| state.source_ids.contains(&source.id))
            .collect();
        for label in &source.coverage.regions {
            let matches: Vec<_> = self
                .states
                .iter()
                .filter(belongs)
                .filter(|state| {
                    let label = label.trim();
                    label.eq_ignore_ascii_case(&state.code)
                        || label.eq_ignore_ascii_case(&state.selector_id())
                        || label.eq_ignore_ascii_case(&state.name)
                })
                .collect();
            if matches.is_empty() {
                return true;
            }
            regions.extend(matches);
        }
        regions.is_empty()
            || regions
                .iter()
                .any(|state| state.bbox.is_none_or(|bbox| bboxes_intersect(bbox, bounds)))
    }

    fn automatic_configuration_id(&self) -> [u8; 32] {
        let sources: Vec<_> = self
            .sources
            .iter()
            .map(|source| {
                (
                    &source.id,
                    self.source_tier(source),
                    source.enabled,
                    source.routing_order,
                    (
                        &source.coverage.countries,
                        &source.coverage.regions,
                        source.coverage.bbox,
                    ),
                    (&source.integration.status, &source.integration.adapter),
                    (&source.access.cost, &source.access.authentication),
                    self.source_configuration_id(&source.id),
                )
            })
            .collect();
        let regions: Vec<_> = self
            .states
            .iter()
            .map(|state| {
                (
                    &state.country,
                    &state.code,
                    state.bbox,
                    &state.source_ids,
                    &state.national_source_ids,
                )
            })
            .collect();
        crate::engine::coverage_cache::stable_digest(&(
            crate::engine::lidar::remote::PIPELINE_VERSION,
            AUTOMATIC_SOURCE_ID,
            sources,
            regions,
        ))
    }

    /// Filters metadata in catalog order. State membership describes discovery
    /// relevance, not statewide coverage or an available native adapter.
    pub fn sources_for_state(
        &self,
        code: Option<&str>,
        include_national: bool,
    ) -> Vec<&LidarSource> {
        let Some(code) = code else {
            return self.sources.iter().collect();
        };
        let Some(state) = self.state(code) else {
            return Vec::new();
        };
        self.sources
            .iter()
            .filter(|source| {
                state.source_ids.contains(&source.id)
                    || (include_national && state.national_source_ids.contains(&source.id))
            })
            .collect()
    }

    pub fn sources_for_filter(
        &self,
        filter: &SourceFilter,
        include_national: bool,
    ) -> Vec<&LidarSource> {
        let candidates = match filter {
            SourceFilter::All => self.sources_for_state(None, include_national),
            SourceFilter::National => self
                .sources
                .iter()
                .filter(|source| self.source_tier(source) == SourceTier::National)
                .collect(),
            SourceFilter::State(code) => self.sources_for_state(Some(code), include_national),
        };
        candidates
            .into_iter()
            .filter(|source| source.provides_surface_clutter())
            .collect()
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.schema_version != 1 {
            return Err("Unsupported LiDAR source catalog schema_version (expected 1)".into());
        }
        if !safe_id(&self.catalog_id) || self.sources.is_empty() {
            return Err("Catalog requires a safe catalog_id and at least one source".into());
        }
        let mut ids = HashSet::new();
        let mut adapters = HashSet::new();
        for source in &self.sources {
            if !safe_id(&source.id)
                || source.id == AUTOMATIC_SOURCE_ID
                || !ids.insert(source.id.as_str())
            {
                return Err(format!("Unsafe or duplicate source id: {}", source.id));
            }
            source.validate()?;
            if let Some(provider) = source.native_provider()
                && !adapters.insert(provider)
            {
                return Err(format!("Duplicate native adapter on {}", source.id));
            }
        }
        let mut state_codes = HashSet::new();
        for state in &self.states {
            if state.country.len() != 2
                || !state.country.bytes().all(|byte| byte.is_ascii_uppercase())
                || state.code.is_empty()
                || state.code.len() > 3
                || !state
                    .code
                    .bytes()
                    .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit())
                || !state_codes.insert((state.country.as_str(), state.code.as_str()))
                || state.name.trim().is_empty()
                || !state.usgs_ept_example.is_object()
                || state.bbox.is_some_and(|bbox| !valid_bbox(bbox))
            {
                return Err("State/province records require country-scoped uppercase codes, valid envelopes, names and example objects".into());
            }
            let mut references = HashSet::new();
            for id in state.source_ids.iter().chain(&state.national_source_ids) {
                if !ids.contains(id.as_str()) || !references.insert(id.as_str()) {
                    return Err(format!(
                        "State {} has an unknown or duplicate source reference: {id}",
                        state.code
                    ));
                }
            }
        }
        if self
            .source(&self.default_source_id)
            .and_then(LidarSource::acquisition_adapter)
            .is_none()
        {
            return Err("default_source_id must identify a registered acquisition source".into());
        }
        for source in &self.sources {
            if let Some(id) = &source.ground.matching_source_id {
                let paired = self
                    .source(id)
                    .ok_or_else(|| format!("{} has dangling ground reference: {id}", source.id))?;
                if id == &source.id {
                    return Err(format!("{} cannot be its own ground companion", source.id));
                }
                if source.ground.requirement == "paired_dtm"
                    && !matches!(paired.product.as_str(), "dtm" | "mixed")
                {
                    return Err(format!("{} requires a DTM companion", source.id));
                }
            }
        }
        // Unknown metadata is accepted, but cannot hide a credential-bearing URL.
        let value = serde_json::to_value(self).map_err(|error| error.to_string())?;
        reject_signed_urls(&value)?;
        Ok(())
    }
}

const US_NATIONAL_ROUTING_ENVELOPES: [[f64; 4]; 4] = [
    [-180.0, 15.0, -60.0, 75.0],
    [170.0, 45.0, 180.0, 75.0],
    [-180.0, -16.0, -150.0, 31.0],
    [140.0, -15.0, 180.0, 31.0],
];

fn valid_bbox([west, south, east, north]: [f64; 4]) -> bool {
    [west, south, east, north].iter().all(|v| v.is_finite())
        && (-180.0..=180.0).contains(&west)
        && (-180.0..=180.0).contains(&east)
        && (-90.0..=90.0).contains(&south)
        && (-90.0..=90.0).contains(&north)
        && south <= north
}

fn bboxes_intersect(a: [f64; 4], b: [f64; 4]) -> bool {
    if !valid_bbox(a) || !valid_bbox(b) {
        return true;
    }
    if a[1] > b[3] || b[1] > a[3] {
        return false;
    }
    let spans = |[west, _, east, _]: [f64; 4]| {
        if west <= east {
            [(west, east), (west, east)]
        } else {
            [(west, 180.0), (-180.0, east)]
        }
    };
    spans(a)
        .iter()
        .any(|(aw, ae)| spans(b).iter().any(|(bw, be)| aw <= be && bw <= ae))
}

fn safe_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        && !value.starts_with('-')
        && !value.ends_with('-')
}

fn member(value: &str, allowed: &[&str], field: &str) -> Result<(), String> {
    if allowed.contains(&value) {
        Ok(())
    } else {
        Err(format!("Unsupported {field}: {value}"))
    }
}

impl LidarSource {
    fn validate(&self) -> Result<(), String> {
        if self.name.trim().is_empty()
            || self.provider.trim().is_empty()
            || (self.native_provider().is_some() && self.formats.is_empty())
            || self.formats.iter().any(|value| value.trim().is_empty())
        {
            return Err(format!("{} requires name, provider and formats", self.id));
        }
        member(
            &self.product,
            &["point_cloud", "dsm", "dtm", "height_above_ground", "mixed"],
            "product",
        )?;
        member(
            &self.integration.status,
            &[
                "native",
                "manual_import",
                "adapter_required",
                "discovery_only",
                "excluded",
            ],
            "integration status",
        )?;
        member(
            &self.delivery.independence,
            &["independent_host", "same_backend", "unknown"],
            "delivery independence",
        )?;
        member(
            &self.delivery.spatial_reads,
            &[
                "range_verified",
                "format_capable",
                "service_crop",
                "unknown",
            ],
            "spatial reads",
        )?;
        member(
            &self.access.cost,
            &["free", "requester_pays", "mixed"],
            "access cost",
        )?;
        member(
            &self.access.authentication,
            &[
                "none",
                "anonymous_sas",
                "free_account",
                "api_key",
                "mixed",
                "unknown",
            ],
            "authentication",
        )?;
        member(
            &self.ground.requirement,
            &[
                "point_classification",
                "paired_dtm",
                "already_normalized",
                "not_applicable",
            ],
            "ground requirement",
        )?;
        member(
            &self.verification.level,
            &["range_read", "metadata", "documentation", "unverified"],
            "verification level",
        )?;
        member(
            &self.discovery.r#type,
            &[
                "usgs_boundaries_geojson",
                "s3_prefix",
                "http_directory",
                "stac_api",
                "stac_catalog",
                "static_stac",
                "web_catalog",
                "rest_api",
                "custom_json",
                "direct_raster",
                "arcgis_image_server",
                "portal",
                "s3_compatible",
                "arcgis_map_server",
                "ftp_directory",
            ],
            "discovery type",
        )?;
        if self.integration.status == "native"
            && (self.native_provider().is_none()
                && (self.acquisition_adapter().is_none()
                    || self.acquisition_adapter() != self.integration.adapter.as_deref())
                || !self.provides_surface_clutter())
        {
            return Err(format!(
                "{} has an unsupported native adapter/product",
                self.id
            ));
        }
        if self.integration.status != "native" && self.integration.adapter.is_some() {
            return Err(format!("{} has an adapter without native support", self.id));
        }
        if let Some(provider) = self.native_provider() {
            let expected = match provider {
                DsmSource::Usgs3dep => "usgs_boundaries_geojson",
                DsmSource::NoaaDigitalCoast => "stac_catalog",
            };
            if self.discovery.r#type != expected || self.delivery.mirrors.is_empty() {
                return Err(format!(
                    "{} has an unsupported native discovery type or no mirrors",
                    self.id
                ));
            }
        }
        if self.access.cost != "free" && self.native_provider().is_some() {
            return Err(format!("{} cannot enable paid native delivery", self.id));
        }
        if self.coverage.bbox.is_some_and(|bbox| !valid_bbox(bbox)) {
            return Err(format!("{} has an invalid geographic bbox", self.id));
        }
        if self
            .quality
            .resolution_m
            .is_some_and(|value| !value.is_finite() || value <= 0.0)
            || self
                .quality
                .acquisition_years
                .is_some_and(|[start, end]| start > end)
        {
            return Err(format!(
                "{} has invalid resolution or acquisition years",
                self.id
            ));
        }
        let ftp_documented = self.native_provider().is_none()
            && matches!(
                self.integration.status.as_str(),
                "discovery_only" | "excluded" | "adapter_required"
            )
            && self
                .cautions
                .iter()
                .chain([&self.description, &self.discovery.r#type])
                .any(|text| text.to_ascii_lowercase().contains("ftp"));
        validate_url(&self.discovery.url, ftp_documented)?;
        validate_url(&self.access.documentation_url, ftp_documented)?;
        for url in &self.verification.evidence_urls {
            validate_url(url, ftp_documented)?;
        }
        if let Some(url) = &self.access.token_url {
            validate_url(url, false)?;
        }
        if self.delivery.mirrors.len() > 16 {
            return Err(format!("{} exceeds the 16 delivery mirror limit", self.id));
        }
        let mut mirrors = HashSet::new();
        for mirror in &self.delivery.mirrors {
            if mirror.label.len() > 512 || mirror.url_template.len() > 16 * 1024 {
                return Err(format!("{} has an oversized delivery mirror", self.id));
            }
            if !safe_id(&mirror.id) || !mirrors.insert(&mirror.id) {
                return Err(format!("{} has an unsafe or duplicate mirror id", self.id));
            }
            if mirror.url_template != "{url}" {
                validate_url(&mirror.url_template, false)?;
            }
            if self.native_provider().is_some() && !mirror.url_template.contains("{path}") {
                return Err(format!("{} native mirror requires {{path}}", self.id));
            }
            if self.native_provider() == Some(DsmSource::Usgs3dep)
                && !mirror.url_template.contains("{dataset}")
            {
                return Err(format!("{} USGS mirror requires {{dataset}}", self.id));
            }
        }
        validate_parameter_urls(
            &serde_json::Value::Object(self.discovery.parameters.clone()),
            ftp_documented,
        )?;
        Ok(())
    }
}

fn validate_parameter_urls(value: &serde_json::Value, allow_ftp: bool) -> Result<(), String> {
    match value {
        serde_json::Value::String(text) if text.contains("://") => validate_url(text, allow_ftp),
        serde_json::Value::Array(values) => {
            for value in values {
                validate_parameter_urls(value, allow_ftp)?;
            }
            Ok(())
        }
        serde_json::Value::Object(values) => {
            for value in values.values() {
                validate_parameter_urls(value, allow_ftp)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

fn validate_url(text: &str, allow_ftp: bool) -> Result<(), String> {
    let url = reqwest::Url::parse(text).map_err(|_| "Invalid catalog URL".to_string())?;
    if (url.scheme() != "https" && !(allow_ftp && url.scheme() == "ftp"))
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err("Catalog URLs require HTTPS without embedded credentials; documented FTP references are catalog-only".into());
    }
    for (key, _) in url.query_pairs() {
        let key = key.to_ascii_lowercase();
        if matches!(
            key.as_str(),
            "sig"
                | "signature"
                | "token"
                | "access_token"
                | "api_key"
                | "apikey"
                | "key"
                | "credential"
                | "sas"
                | "sv"
                | "sp"
                | "st"
                | "se"
                | "sr"
        ) || key.starts_with("x-amz-")
            || key.starts_with("x-goog-")
        {
            return Err("Catalog URLs must be unsigned and contain no saved credentials".into());
        }
    }
    Ok(())
}

fn reject_signed_urls(value: &serde_json::Value) -> Result<(), String> {
    match value {
        serde_json::Value::String(text)
            if text.split_once("://").is_some_and(|(scheme, _)| {
                !scheme.is_empty() && scheme.bytes().all(|byte| byte.is_ascii_alphabetic())
            }) =>
        {
            validate_url(text, text.to_ascii_lowercase().starts_with("ftp://"))
        }
        serde_json::Value::Array(values) => {
            for value in values {
                reject_signed_urls(value)?;
            }
            Ok(())
        }
        serde_json::Value::Object(values) => {
            for value in values.values() {
                reject_signed_urls(value)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

#[derive(Clone, Debug)]
pub struct CatalogSnapshot {
    pub catalog: Arc<SourceCatalog>,
    pub origin: Option<PathBuf>,
    pub warning: Option<String>,
    pub loading: bool,
}

struct State {
    snapshot: Arc<CatalogSnapshot>,
    initialized: bool,
    initial_load_complete: bool,
    generation: u64,
}

fn state() -> &'static Mutex<State> {
    static STATE: OnceLock<Mutex<State>> = OnceLock::new();
    STATE.get_or_init(|| {
        // The first caller can be the UI. Parse even the embedded catalog on
        // a worker: a user-extended catalog can contain up to 2 MiB of metadata.
        let catalog = SourceCatalog {
            schema_version: 1,
            catalog_id: "ridgecast-us-lidar".into(),
            updated_on: String::new(),
            default_source_id: String::new(),
            sources: Vec::new(),
            states: Vec::new(),
            extensions: serde_json::Map::new(),
        };
        Mutex::new(State {
            snapshot: Arc::new(CatalogSnapshot {
                catalog: Arc::new(catalog),
                origin: None,
                warning: None,
                loading: false,
            }),
            initialized: false,
            initial_load_complete: false,
            generation: 0,
        })
    })
}

/// Callers hold `cache::TEST_ROOT_GUARD`, matching the other global LiDAR
/// fixtures. No file or application configuration is read or modified.
#[cfg(test)]
pub(crate) struct TestCatalogRestore(Option<State>);

#[cfg(test)]
impl TestCatalogRestore {
    pub(crate) fn replace(catalog: SourceCatalog) -> Self {
        let mut current = state().lock().unwrap_or_else(|error| error.into_inner());
        let generation = current.generation.wrapping_add(1);
        Self(Some(std::mem::replace(
            &mut *current,
            State {
                snapshot: Arc::new(CatalogSnapshot {
                    catalog: Arc::new(catalog),
                    origin: None,
                    warning: None,
                    loading: false,
                }),
                initialized: true,
                initial_load_complete: true,
                generation,
            },
        )))
    }
}

#[cfg(test)]
impl Drop for TestCatalogRestore {
    fn drop(&mut self) {
        if let Some(mut previous) = self.0.take() {
            let mut current = state().lock().unwrap_or_else(|error| error.into_inner());
            // Neither fixture-era nor earlier asynchronous publications may
            // overwrite the restored snapshot. A pending initial load can be
            // retried by the next worker through begin_initial_load.
            previous.generation = current.generation.wrapping_add(1);
            *current = previous;
        }
    }
}

/// Fast in-memory read suitable for UI code. Initialization performs no disk I/O.
pub fn snapshot() -> Arc<CatalogSnapshot> {
    state()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .snapshot
        .clone()
}

pub fn initialize_async(on_complete: impl FnOnce() + Send + 'static) {
    start_load(false, on_complete);
}

pub fn reload_async(on_complete: impl FnOnce() + Send + 'static) {
    start_load(true, on_complete);
}

/// Loads the initial external catalog before the first acquisition proceeds.
///
/// Worker-only: performs bounded synchronous disk I/O. UI callers must use
/// `initialize_async` and `snapshot`. An already pending initial async load may
/// read the same small file concurrently. Subsequent acquisitions reuse the
/// completed initial load, including its last-good fallback on invalid input.
pub fn ensure_loaded_on_worker() {
    loop {
        let generation = {
            let mut state = state().lock().unwrap_or_else(|error| error.into_inner());
            match begin_initial_load(&mut state) {
                Some(generation) => generation,
                None => return,
            }
        };
        publish(generation, load_override());
        // A newer requested reload can supersede this read. Check completion
        // again so the first acquisition cannot race ahead of that request.
    }
}

fn begin_initial_load(state: &mut State) -> Option<u64> {
    if state.initial_load_complete {
        return None;
    }
    if !state.initialized {
        state.initialized = true;
        state.generation = state.generation.wrapping_add(1);
        state.snapshot = Arc::new(CatalogSnapshot {
            loading: true,
            ..(*state.snapshot).clone()
        });
    }
    Some(state.generation)
}

fn start_load(force: bool, on_complete: impl FnOnce() + Send + 'static) {
    let generation = {
        let mut state = state().lock().unwrap_or_else(|error| error.into_inner());
        if state.initialized && !force {
            return;
        }
        state.initialized = true;
        state.generation = state.generation.wrapping_add(1);
        state.snapshot = Arc::new(CatalogSnapshot {
            loading: true,
            ..(*state.snapshot).clone()
        });
        state.generation
    };
    type Completion = Box<dyn FnOnce() + Send>;
    let completion: Arc<Mutex<Option<Completion>>> =
        Arc::new(Mutex::new(Some(Box::new(on_complete))));
    let worker_completion = completion.clone();
    let result = std::thread::Builder::new()
        .name("ridgecast-lidar-sources".into())
        .spawn(move || {
            publish(generation, load_override());
            if let Some(callback) = worker_completion
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .take()
            {
                callback();
            }
        });
    if let Err(error) = result {
        {
            let mut state = state().lock().unwrap_or_else(|error| error.into_inner());
            let initial_load_complete = state.initial_load_complete;
            apply_loaded(
                &mut state,
                generation,
                Err(format!("Cannot start LiDAR catalog loader: {error}")),
            );
            // No file was read. A first acquisition must still perform its
            // initial load synchronously on its worker.
            state.initial_load_complete = initial_load_complete;
        }
        if let Some(callback) = completion
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take()
        {
            callback();
        }
    }
}

fn publish(generation: u64, result: Result<(SourceCatalog, Option<PathBuf>), String>) {
    // Invalid initial overrides still have bundled defaults. Decode outside the
    // snapshot lock so source browsing never waits for JSON parsing.
    let fallback = result
        .as_ref()
        .err()
        .and_then(|_| SourceCatalog::parse(EMBEDDED).ok());
    let mut state = state().lock().unwrap_or_else(|error| error.into_inner());
    if state.generation == generation
        && state.snapshot.catalog.sources.is_empty()
        && let Some(catalog) = fallback
    {
        state.snapshot = Arc::new(CatalogSnapshot {
            catalog: Arc::new(catalog),
            ..(*state.snapshot).clone()
        });
    }
    apply_loaded(&mut state, generation, result);
}

fn apply_loaded(
    state: &mut State,
    generation: u64,
    result: Result<(SourceCatalog, Option<PathBuf>), String>,
) {
    if state.generation != generation {
        return;
    }
    state.initial_load_complete = true;
    state.snapshot = Arc::new(match result {
        Ok((catalog, origin)) => CatalogSnapshot {
            catalog: Arc::new(catalog),
            origin,
            warning: None,
            loading: false,
        },
        Err(error) => CatalogSnapshot {
            warning: Some(format!(
                "LiDAR catalog override rejected; keeping the last valid catalog. {error}"
            )),
            loading: false,
            ..(*state.snapshot).clone()
        },
    });
}

fn load_override() -> Result<(SourceCatalog, Option<PathBuf>), String> {
    let mut paths = Vec::new();
    if let Ok(executable) = std::env::current_exe()
        && let Some(directory) = executable.parent()
    {
        paths.push(directory.join("lidar_sources.json"));
    }
    if cfg!(debug_assertions) {
        let checkout = PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../.."))
            .join(CHECKOUT_CATALOG_PATH);
        if !paths.contains(&checkout) {
            paths.push(checkout);
        }
    }
    for path in paths {
        match read_catalog(&path) {
            Ok(Some(catalog)) => return Ok((catalog, Some(path))),
            Ok(None) => {}
            Err(error) => return Err(format!("{}: {error}", path.display())),
        }
    }
    SourceCatalog::parse(EMBEDDED).map(|catalog| (catalog, None))
}

fn read_catalog(path: &Path) -> Result<Option<SourceCatalog>, String> {
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.to_string()),
    };
    let mut bytes = Vec::new();
    file.take((MAX_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|error| error.to_string())?;
    if bytes.len() > MAX_BYTES {
        return Err("Catalog exceeds the 2 MiB limit".into());
    }
    let text = std::str::from_utf8(&bytes).map_err(|error| error.to_string())?;
    SourceCatalog::parse(text).map(Some)
}

pub fn native_discovery_url(provider: DsmSource) -> String {
    snapshot().catalog.native_source(provider).map(|source| source.discovery.url.clone()).unwrap_or_else(|| match provider {
        DsmSource::Usgs3dep => "https://raw.githubusercontent.com/hobuinc/usgs-lidar/master/boundaries/resources.geojson".into(),
        DsmSource::NoaaDigitalCoast => "https://noaa-nos-coastal-lidar-pds.s3.amazonaws.com/entwine/stac/catalog.json".into(),
    })
}

pub fn default_mirrors(provider: DsmSource) -> Vec<MirrorEndpoint> {
    snapshot()
        .catalog
        .native_source(provider)
        .map(|source| {
            source
                .delivery
                .mirrors
                .iter()
                .map(|mirror| MirrorEndpoint {
                    enabled: mirror.enabled,
                    label: mirror.label.clone(),
                    url_template: mirror.url_template.clone(),
                })
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edited(edit: impl FnOnce(&mut serde_json::Value)) -> Result<SourceCatalog, String> {
        let mut value: serde_json::Value = serde_json::from_str(EMBEDDED).unwrap();
        edit(&mut value);
        SourceCatalog::parse(&value.to_string())
    }

    #[test]
    fn builtin_catalog_retains_legacy_providers_and_registers_new_readers() {
        let catalog = SourceCatalog::parse(EMBEDDED).unwrap();
        assert_eq!(
            catalog
                .sources
                .iter()
                .filter(|source| source.native_provider().is_some())
                .count(),
            2
        );
        assert!(catalog.native_source(DsmSource::Usgs3dep).is_some());
        assert!(catalog.native_source(DsmSource::NoaaDigitalCoast).is_some());
        for id in [
            "microsoft-3dep-copc",
            "microsoft-3dep-dsm",
            "ia-geotree-dsm-2020",
            "de-noaa-4969",
            "wa-dnr-pointcloud",
            "ny-gis-clearinghouse-pointcloud",
        ] {
            assert!(
                catalog.source(id).unwrap().acquisition_adapter().is_some(),
                "{id} is still disconnected from acquisition"
            );
        }
        let report: Vec<_> = catalog.sources.iter().filter(|source|source.provides_surface_clutter()).map(|source|serde_json::json!({
            "id": source.id, "adapter": source.acquisition_adapter(),
            "blocked_reason": crate::engine::lidar::remote::discovery::unsupported_reason(source),
        })).collect();
        if let Ok(path) = std::env::var("RIDGECAST_LIDAR_SOURCE_REPORT") {
            std::fs::write(path, serde_json::to_vec_pretty(&report).unwrap()).unwrap();
        }
    }

    #[test]
    fn legacy_cache_revision_changes_only_for_nondefault_discovery() {
        let mut catalog = SourceCatalog::parse(EMBEDDED).unwrap();
        for provider in [DsmSource::Usgs3dep, DsmSource::NoaaDigitalCoast] {
            assert_eq!(catalog.request_configuration_id(provider, None), None);
        }
        let source = catalog
            .sources
            .iter_mut()
            .find(|s| s.id == "usgs-3dep-ept")
            .unwrap();
        source.name.push_str(" renamed");
        source.delivery.mirrors.reverse();
        assert_eq!(
            catalog.request_configuration_id(DsmSource::Usgs3dep, None),
            None
        );
        catalog
            .sources
            .iter_mut()
            .find(|s| s.id == "usgs-3dep-ept")
            .unwrap()
            .discovery
            .url = "https://example.org/other-surveys.geojson".into();
        assert!(
            catalog
                .request_configuration_id(DsmSource::Usgs3dep, None)
                .is_some()
        );
        assert_eq!(
            catalog.request_configuration_id(DsmSource::NoaaDigitalCoast, None),
            None
        );
    }

    #[test]
    fn rejects_invalid_version_duplicates_pairs_and_default() {
        assert!(edited(|value| value["schema_version"] = 2.into()).is_err());
        assert!(
            edited(|value| value["sources"][1]["id"] = value["sources"][0]["id"].clone()).is_err()
        );
        assert!(
            edited(
                |value| value["sources"][0]["ground"]["matching_source_id"] =
                    "missing-companion".into()
            )
            .is_err()
        );
        assert!(edited(|value| value["default_source_id"] = "missing-source".into()).is_err());
        assert!(edited(|value| value["default_source_id"] = "microsoft-3dep-dsm".into()).is_ok());
    }

    #[test]
    fn rejects_credentials_and_insecure_native_delivery() {
        assert!(
            edited(|value| value["sources"][0]["discovery"]["url"] =
                "https://example.org/data?sig=temporary-secret".into())
            .is_err()
        );
        assert!(
            edited(
                |value| value["sources"][0]["delivery"]["mirrors"][0]["url_template"] =
                    "http://example.org/{dataset}/{path}".into()
            )
            .is_err()
        );
        assert!(
            edited(
                |value| value["sources"][0]["discovery"]["parameters"]["nested"] =
                    serde_json::json!({"asset": "https://example.org/file?X-Amz-Signature=secret"})
            )
            .is_err()
        );
    }

    #[test]
    fn source_configuration_identity_tracks_data_not_display_or_mirror_order() {
        let mut catalog = SourceCatalog::parse(EMBEDDED).unwrap();
        let source = "microsoft-3dep-copc";
        let original = catalog.source_configuration_id(source).unwrap();
        let entry = catalog.sources.iter_mut().find(|s| s.id == source).unwrap();
        entry.name.push_str(" renamed");
        entry.delivery.mirrors.reverse();
        assert_eq!(original, catalog.source_configuration_id(source).unwrap());
        catalog
            .sources
            .iter_mut()
            .find(|s| s.id == source)
            .unwrap()
            .discovery
            .collections
            .push("another-survey".into());
        assert_ne!(original, catalog.source_configuration_id(source).unwrap());
    }

    #[test]
    fn rejects_oversized_catalog_before_parsing() {
        assert!(SourceCatalog::parse(&" ".repeat(MAX_BYTES + 1)).is_err());
    }

    #[test]
    fn explicit_tier_overrides_legacy_national_inference() {
        let catalog = edited(|value| {
            value["sources"][0]["tier"] = "regional".into();
        })
        .unwrap();
        assert!(
            !catalog
                .sources_for_filter(&SourceFilter::National, false)
                .iter()
                .any(|source| source.id == "usgs-3dep-ept")
        );
    }

    #[test]
    fn legacy_catalog_defaults_and_national_reference_inference_are_preserved() {
        let catalog = edited(|value| {
            for source in value["sources"].as_array_mut().unwrap() {
                for field in ["tier", "enabled", "routing_order"] {
                    source.as_object_mut().unwrap().remove(field);
                }
            }
            for state in value["states"].as_array_mut().unwrap() {
                state.as_object_mut().unwrap().remove("country");
                state.as_object_mut().unwrap().remove("bbox");
            }
        })
        .unwrap();
        let source = catalog.source("usgs-3dep-ept").unwrap();
        assert!(!source.coverage.regions.is_empty());
        assert_eq!(catalog.source_tier(source), SourceTier::National);
        assert!(
            catalog
                .sources
                .iter()
                .all(|source| source.enabled && source.routing_order == 0)
        );
        assert!(
            catalog
                .states
                .iter()
                .all(|state| state.country == "US" && state.bbox.is_none())
        );
        assert_eq!(catalog.state("WA").unwrap().selector_id(), "US-WA");
        assert_eq!(catalog.state("US-WA").unwrap().code, "WA");
    }

    #[test]
    fn province_namespace_allows_country_scoped_codes_and_legacy_us_filters() {
        let catalog = edited(|value| {
            value["states"] = serde_json::json!([
                {"country":"US", "code":"CA", "name":"California", "source_ids":["wa-dnr-pointcloud"], "national_source_ids":[], "usgs_ept_example":{}},
                {"country":"CA", "code":"CA", "name":"Example province", "source_ids":["microsoft-3dep-copc"], "national_source_ids":[], "usgs_ept_example":{}}
            ]);
        })
        .unwrap();
        assert_eq!(
            catalog.sources_for_state(Some("CA"), false)[0].id,
            "wa-dnr-pointcloud"
        );
        assert_eq!(
            catalog.sources_for_state(Some("CA-CA"), false)[0].id,
            "microsoft-3dep-copc"
        );
    }

    #[test]
    fn automatic_request_identity_binds_routing_and_all_source_configurations() {
        let mut catalog = SourceCatalog::parse(EMBEDDED).unwrap();
        let identity = catalog
            .request_configuration_id(DsmSource::Usgs3dep, Some("automatic-regional-first"))
            .expect("automatic routing requires an aggregate cache identity");
        catalog.sources[0]
            .discovery
            .collections
            .push("new-survey".into());
        assert_ne!(
            Some(identity),
            catalog.request_configuration_id(DsmSource::Usgs3dep, Some("automatic-regional-first"))
        );
    }

    #[test]
    fn automatic_candidates_prune_known_regions_and_order_tiers_before_priority() {
        let mut catalog = SourceCatalog::parse(EMBEDDED).unwrap();
        catalog.sources.retain(|source| {
            matches!(
                source.id.as_str(),
                "usgs-3dep-ept" | "wa-dnr-pointcloud" | "ny-gis-clearinghouse-pointcloud"
            )
        });
        catalog
            .states
            .retain(|state| matches!(state.code.as_str(), "WA" | "NY"));
        for state in &mut catalog.states {
            state.bbox = Some(if state.code == "WA" {
                [-125.0, 45.0, -116.0, 50.0]
            } else {
                [-80.0, 40.0, -71.0, 46.0]
            });
        }
        let national = catalog
            .sources
            .iter_mut()
            .find(|source| source.id == "usgs-3dep-ept")
            .unwrap();
        national.tier = Some(SourceTier::National);
        national.routing_order = 0;
        for regional in catalog
            .sources
            .iter_mut()
            .filter(|source| source.id != "usgs-3dep-ept")
        {
            regional.tier = Some(SourceTier::Regional);
            regional.routing_order = 99;
            regional.coverage.bbox = None;
        }
        let ids = |catalog: &SourceCatalog| {
            catalog
                .automatic_candidates([-123.0, 47.0, -122.0, 48.0])
                .iter()
                .map(|source| source.id.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(ids(&catalog), ["wa-dnr-pointcloud", "usgs-3dep-ept"]);
        catalog
            .sources
            .iter_mut()
            .find(|source| source.id == "wa-dnr-pointcloud")
            .unwrap()
            .enabled = false;
        assert_eq!(ids(&catalog), ["usgs-3dep-ept"]);
        catalog
            .states
            .iter_mut()
            .find(|state| state.code == "NY")
            .unwrap()
            .bbox = None;
        assert_eq!(
            ids(&catalog),
            ["ny-gis-clearinghouse-pointcloud", "usgs-3dep-ept"]
        );
    }

    #[test]
    fn us_national_envelopes_prune_europe_japan_but_keep_borders_and_islands() {
        let catalog = SourceCatalog::parse(EMBEDDED).unwrap();
        let mut source = catalog.source("usgs-3dep-ept").unwrap().clone();
        source.tier = Some(SourceTier::National);
        source.coverage.bbox = None;
        source.coverage.countries = vec!["US".into()];
        for bounds in [
            [-123., 47., -122., 48.],
            [-124., 48.9, -123., 49.2],
            [-172., 52., -169., 55.],
            [171., 52., 179., 55.],
            [179., 51., -179., 53.],
            [-160., 18., -154., 23.],
            [144., 13., 146., 16.],
            [-171., -15., -169., -13.],
        ] {
            assert!(catalog.source_intersects(&source, bounds), "{bounds:?}");
        }
        assert!(!catalog.source_intersects(&source, [139., 35., 140., 36.]));
        assert!(!catalog.source_intersects(&source, [2., 48., 3., 49.]));
        source.coverage.countries.clear();
        assert!(catalog.source_intersects(&source, [139., 35., 140., 36.]));
        source.coverage.countries = vec!["US".into(), "JP".into()];
        assert!(catalog.source_intersects(&source, [139., 35., 140., 36.]));
    }

    #[test]
    fn human_region_names_use_the_same_geography_as_qualified_codes() {
        let catalog = SourceCatalog::parse(EMBEDDED).unwrap();
        let selected = |bounds| {
            catalog
                .automatic_candidates(bounds)
                .iter()
                .any(|source| source.id == "opentopography-washington-original")
        };
        assert!(selected([-123.0, 47.0, -122.0, 48.0]));
        assert!(!selected([-75.0, 42.0, -74.0, 43.0]));
        let mut catalog = catalog;
        let source = catalog
            .sources
            .iter_mut()
            .find(|source| source.id == "opentopography-washington-original")
            .unwrap();
        source.coverage.regions = vec![" washington ".into()];
        assert!(
            !catalog
                .automatic_candidates([-75.0, 42.0, -74.0, 43.0])
                .iter()
                .any(|source| source.id == "opentopography-washington-original")
        );
        catalog
            .sources
            .iter_mut()
            .find(|source| source.id == "opentopography-washington-original")
            .unwrap()
            .coverage
            .regions
            .push("Unmapped neighboring region".into());
        assert!(
            catalog
                .automatic_candidates([-75.0, 42.0, -74.0, 43.0])
                .iter()
                .any(|source| source.id == "opentopography-washington-original")
        );
    }

    #[test]
    fn shipped_alaska_envelope_retains_candidates_on_both_sides_of_dateline() {
        let catalog = SourceCatalog::parse(EMBEDDED).unwrap();
        let alaska = catalog.state("US-AK").unwrap();
        let providers: Vec<_> = alaska
            .source_ids
            .iter()
            .filter_map(|id| catalog.source(id))
            .filter(|source| {
                source.provides_surface_clutter() && source.acquisition_adapter().is_some()
            })
            .collect();
        assert!(!providers.is_empty());
        for bounds in [
            [173.0, 52.0, 174.0, 53.0],
            [-179.0, 52.0, -178.0, 53.0],
            [-151.0, 64.0, -150.0, 65.0],
        ] {
            let candidates = catalog.automatic_candidates(bounds);
            for source in &providers {
                assert!(
                    candidates.iter().any(|candidate| candidate.id == source.id),
                    "Alaska candidate {} was pruned for {bounds:?}",
                    source.id
                );
            }
        }
    }

    #[test]
    fn automatic_identity_tracks_tiers_order_envelopes_and_companions_not_mirrors() {
        let catalog = SourceCatalog::parse(EMBEDDED).unwrap();
        let identity = |catalog: &SourceCatalog| {
            catalog
                .request_configuration_id(DsmSource::Usgs3dep, Some(AUTOMATIC_SOURCE_ID))
                .unwrap()
        };
        let original = identity(&catalog);
        let mutations: [fn(&mut SourceCatalog); 6] = [
            |c| c.sources[0].enabled = !c.sources[0].enabled,
            |c| c.sources[0].routing_order += 1,
            |c| c.sources[0].tier = Some(SourceTier::Regional),
            |c| c.sources[0].coverage.bbox = Some([-125.0, 45.0, -116.0, 50.0]),
            |c| c.states[0].bbox = Some([-125.0, 45.0, -116.0, 50.0]),
            |c| {
                c.sources
                    .iter_mut()
                    .find(|source| source.product == "dtm")
                    .unwrap()
                    .discovery
                    .url
                    .push_str("?survey=other")
            },
        ];
        for mutate in mutations {
            let mut changed = catalog.clone();
            mutate(&mut changed);
            assert_ne!(original, identity(&changed));
        }
        let mut changed = catalog;
        changed.sources[0].name.push_str(" renamed");
        changed.sources[0].description.push_str(" revised");
        changed.sources[0].coverage.notes.push_str(" revised");
        changed.sources[0].delivery.mirrors.reverse();
        assert_eq!(original, identity(&changed));
    }

    #[test]
    fn automatic_candidates_exclude_ground_and_blocked_entries_and_keep_unknown_geography() {
        let mut catalog = SourceCatalog::parse(EMBEDDED).unwrap();
        catalog.states.clear();
        let selected = catalog.automatic_candidates([-123.0, 47.0, -122.0, 48.0]);
        assert!(
            selected
                .iter()
                .any(|source| source.id == "wa-dnr-pointcloud")
        );
        assert!(
            selected
                .iter()
                .all(|source| source.provides_surface_clutter()
                    && source.acquisition_adapter().is_some())
        );
        assert!(
            !selected
                .iter()
                .any(|source| source.id == "usa-lidar-frontend")
        );
    }

    #[test]
    fn conservative_envelopes_support_antimeridian_and_unknown_bounds() {
        assert!(bboxes_intersect(
            [170.0, 50.0, -130.0, 72.0],
            [-175.0, 54.0, -174.0, 55.0]
        ));
        assert!(bboxes_intersect(
            [170.0, 50.0, -130.0, 72.0],
            [175.0, 54.0, 176.0, 55.0]
        ));
        assert!(!bboxes_intersect(
            [170.0, 50.0, -130.0, 72.0],
            [-100.0, 54.0, -99.0, 55.0]
        ));
        assert!(bboxes_intersect(
            [-125.0, 45.0, -116.0, 50.0],
            [f64::NAN, 0.0, 1.0, 1.0]
        ));
    }

    #[test]
    fn state_filter_keeps_catalog_order_and_separates_national_entries() {
        let mut catalog = SourceCatalog::parse(EMBEDDED).unwrap();
        let national = catalog.sources[0].id.clone();
        let regional = catalog.sources[1].id.clone();
        catalog.states = vec![SourceState {
            country: "US".into(),
            code: "WA".into(),
            name: "Washington".into(),
            bbox: None,
            source_ids: vec![regional.clone()],
            national_source_ids: vec![national.clone()],
            usgs_ept_example: serde_json::json!({"project": "research-example"}),
            extensions: serde_json::Map::new(),
        }];
        catalog.validate().unwrap();
        let selected = catalog.sources_for_state(Some("WA"), false);
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].id, regional);
        let with_national = catalog.sources_for_state(Some("WA"), true);
        assert_eq!(with_national.len(), 2);
        assert_eq!(with_national[0].id, national);
        assert_eq!(with_national[1].id, regional);
        assert_eq!(
            catalog.sources_for_state(None, false).len(),
            catalog.sources.len()
        );
        assert!(catalog.sources_for_state(Some("ZZ"), true).is_empty());
    }

    #[test]
    fn national_filter_includes_shared_and_unscoped_sources_without_regional_surveys() {
        let catalog = SourceCatalog::parse(EMBEDDED).unwrap();
        let ids = |include_national| {
            catalog
                .sources_for_filter(&SourceFilter::National, include_national)
                .iter()
                .map(|source| source.id.as_str())
                .collect::<Vec<_>>()
        };
        let selected = ids(false);
        // Shared national feeds can carry state-specific research examples.
        assert!(selected.contains(&"usgs-3dep-ept"));
        assert!(selected.contains(&"microsoft-3dep-copc"));
        // National catalog entries need not be in the state handoff's shared list.
        assert!(selected.contains(&"neon-point-cloud"));
        assert!(!selected.contains(&"wa-dnr-pointcloud"));
        assert!(!selected.contains(&"ca-ot-tahoe-point-cloud"));
        assert_eq!(
            selected,
            ids(true),
            "the state-only toggle must not affect national mode"
        );
        let positions: Vec<_> = selected
            .iter()
            .map(|id| {
                catalog
                    .sources
                    .iter()
                    .position(|source| source.id == *id)
                    .unwrap()
            })
            .collect();
        assert!(
            positions.windows(2).all(|pair| pair[0] < pair[1]),
            "catalog order is preserved without duplicates"
        );
    }

    #[test]
    fn national_filter_works_without_optional_state_inventory() {
        let mut catalog = SourceCatalog::parse(EMBEDDED).unwrap();
        catalog.states.clear();
        let selected = catalog.sources_for_filter(&SourceFilter::National, false);
        assert!(
            selected
                .iter()
                .any(|source| source.id == "neon-point-cloud")
        );
        assert!(
            !selected
                .iter()
                .any(|source| source.id == "wa-dnr-pointcloud")
        );
        assert_eq!(
            catalog.sources_for_filter(&SourceFilter::All, false).len(),
            catalog
                .sources
                .iter()
                .filter(|source| source.provides_surface_clutter())
                .count()
        );
    }

    #[test]
    fn clutter_picker_excludes_ground_only_sources_in_every_scope() {
        let catalog = SourceCatalog::parse(EMBEDDED).unwrap();
        for filter in [
            SourceFilter::All,
            SourceFilter::National,
            SourceFilter::State("WA".into()),
            SourceFilter::State("IA".into()),
        ] {
            for include_national in [false, true] {
                let selected = catalog.sources_for_filter(&filter, include_national);
                assert!(!selected.is_empty());
                assert!(
                    selected.iter().all(|source| source.product != "dtm"),
                    "ground-only product offered in {filter:?}"
                );
            }
        }
        let selected = catalog.sources_for_filter(&SourceFilter::All, false);
        assert!(selected.iter().any(|source| source.id == "usgs-3dep-ept"));
        assert!(
            selected
                .iter()
                .any(|source| source.id == "microsoft-3dep-dsm")
        );
        assert!(selected.iter().any(|source| source.id == "neon-elevation"));
        // Preserve companion metadata for computing DSM-relative clutter, without
        // offering it as an independent clutter source or replacing terrain.
        let ground_id = catalog
            .source("microsoft-3dep-dsm")
            .unwrap()
            .ground
            .matching_source_id
            .as_deref()
            .unwrap();
        assert_eq!(catalog.source(ground_id).unwrap().product, "dtm");
        assert!(!selected.iter().any(|source| source.id == ground_id));
    }

    #[test]
    fn state_validation_rejects_unknown_duplicate_and_invalid_references() {
        let state = serde_json::json!({
            "code": "WA", "name": "Washington", "source_ids": ["usgs-3dep-ept"],
            "national_source_ids": [], "usgs_ept_example": {}
        });
        assert!(
            edited(|value| value["states"] = serde_json::json!([state.clone(), state.clone()]))
                .is_err()
        );
        assert!(
            edited(|value| {
                value["states"] = serde_json::json!([state.clone()]);
                value["states"][0]["source_ids"] = serde_json::json!(["missing-source"]);
            })
            .is_err()
        );
        assert!(
            edited(|value| {
                value["states"] = serde_json::json!([state.clone()]);
                value["states"][0]["national_source_ids"] = serde_json::json!(["usgs-3dep-ept"]);
            })
            .is_err()
        );
        assert!(
            edited(|value| {
                value["states"] = serde_json::json!([state]);
                value["states"][0]["code"] = "wa".into();
            })
            .is_err()
        );
    }

    #[test]
    fn states_are_optional_and_research_extensions_roundtrip() {
        let without_states = edited(|value| {
            value.as_object_mut().unwrap().remove("states");
        })
        .unwrap();
        assert!(without_states.states.is_empty());
        let catalog = edited(|value| {
            value["research_handoff"] = serde_json::json!({"scope": "partial"});
            value["sources"][0]["research_handoff"] = serde_json::json!({"note": "retained"});
            value["states"] = serde_json::json!([{
                "code": "WA", "name": "Washington", "source_ids": [], "national_source_ids": [],
                "usgs_ept_example": {"unknown_example_field": {"count": 42}},
                "unknown_state_field": true
            }]);
        })
        .unwrap();
        let value = serde_json::to_value(catalog).unwrap();
        assert_eq!(value["research_handoff"]["scope"], "partial");
        assert_eq!(value["sources"][0]["research_handoff"]["note"], "retained");
        assert_eq!(value["states"][0]["unknown_state_field"], true);
        assert_eq!(
            value["states"][0]["usgs_ept_example"]["unknown_example_field"]["count"],
            42
        );
    }

    #[test]
    fn stale_load_is_ignored_and_invalid_reload_preserves_last_good() {
        let catalog = Arc::new(SourceCatalog::parse(EMBEDDED).unwrap());
        let origin = Some(PathBuf::from("last-good.json"));
        let mut state = State {
            snapshot: Arc::new(CatalogSnapshot {
                catalog: catalog.clone(),
                origin: origin.clone(),
                warning: None,
                loading: true,
            }),
            initialized: true,
            initial_load_complete: false,
            generation: 2,
        };
        apply_loaded(&mut state, 1, Err("old failure".into()));
        assert!(state.snapshot.loading);
        assert!(state.snapshot.warning.is_none());
        assert_eq!(begin_initial_load(&mut state), Some(2));
        apply_loaded(&mut state, 2, Err("invalid edited file".into()));
        assert!(!state.snapshot.loading);
        assert!(
            state
                .snapshot
                .warning
                .as_deref()
                .unwrap()
                .contains("invalid edited file")
        );
        assert!(Arc::ptr_eq(&state.snapshot.catalog, &catalog));
        assert_eq!(state.snapshot.origin, origin);
        assert!(state.initial_load_complete);
        assert_eq!(begin_initial_load(&mut state), None);
    }
}
