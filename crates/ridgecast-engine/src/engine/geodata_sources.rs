//! User-configurable endpoint preferences for downloaded geodata.
//!
//! Providers keep validation local to their own format, while this module owns
//! the common persisted ordering and enablement state shown in Settings.

use serde::{Deserialize, Serialize};

/// A same-format endpoint tried in order after earlier enabled entries fail.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MirrorEndpoint {
    pub enabled: bool,
    pub label: String,
    pub url_template: String,
}

impl MirrorEndpoint {
    pub fn new(label: impl Into<String>, url_template: impl Into<String>) -> Self {
        Self {
            enabled: true,
            label: label.into(),
            url_template: url_template.into(),
        }
    }

    /// Renders a provider-specific URL template such as `{tile}` or `{cog}`.
    ///
    /// Yields nothing for an endpoint that is not HTTPS; see
    /// [`is_transport_secure`].
    pub fn render(&self, replacements: &[(&str, &str)]) -> Option<String> {
        if !self.enabled || self.url_template.trim().is_empty() {
            return None;
        }
        let mut url = self.url_template.trim().to_string();
        for (placeholder, value) in replacements {
            url = url.replace(placeholder, value);
        }
        if !is_transport_secure(&url) {
            eprintln!(
                "[Geodata] Skipping mirror {:?}: only https:// endpoints are used",
                self.label
            );
            return None;
        }
        Some(url)
    }
}

/// Whether an endpoint will be fetched over TLS.
///
/// Endpoints reach us from a settings field and from a config file the user can
/// receive from someone else, so nothing guarantees the scheme. Everything
/// these mirrors serve is fed straight into a parser -- and, for the population
/// GitHub layout, into an archive extractor -- with no signature to check
/// afterwards, so a plaintext endpoint hands an on-path attacker the contents
/// of every terrain tile and population raster the app will act on. Refusing
/// the fetch is the only check available at this layer.
///
/// Compared case-insensitively because a scheme is case-insensitive and users
/// type `HTTPS://` often enough to matter.
pub fn is_transport_secure(url: &str) -> bool {
    url.trim_start()
        .get(..8)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("https://"))
}

impl Default for MirrorEndpoint {
    fn default() -> Self {
        Self::new("Mirror", "https://example.invalid/{tile}")
    }
}

/// Shipped 3DEP 1/3 arc-second mirrors, in the order they are tried. `{tile}` is the tile name.
pub fn default_us3dep_s3_mirrors() -> Vec<MirrorEndpoint> {
    vec![
        MirrorEndpoint::new(
            "AWS us-east-1 (The National Map)",
            "https://prd-tnm.s3.amazonaws.com/StagedProducts/Elevation/13/TIFF/current/{tile}/USGS_13_{tile}.tif",
        ),
        MirrorEndpoint::new(
            "USGS delivery host",
            "https://rockyweb.usgs.gov/vdelivery/Datasets/Staged/Elevation/13/TIFF/current/{tile}/USGS_13_{tile}.tif",
        ),
        MirrorEndpoint::new(
            "AWS us-west-2",
            "https://prd-tnm.s3.us-west-2.amazonaws.com/StagedProducts/Elevation/13/TIFF/current/{tile}/USGS_13_{tile}.tif",
        ),
    ]
}

/// Shipped Copernicus GLO-30 mirrors, in the order they are tried. `{cog}` and `{cop30}` are
/// the two tile-name spellings that different hosts use.
pub fn default_glo30_mirrors() -> Vec<MirrorEndpoint> {
    vec![
        MirrorEndpoint::new(
            "AWS Open Data (us-east-1)",
            "https://copernicus-dem-30m.s3.amazonaws.com/{cog}/{cog}.tif",
        ),
        MirrorEndpoint::new(
            "AWS Open Data (eu-central-1)",
            "https://copernicus-dem-30m.s3.eu-central-1.amazonaws.com/{cog}/{cog}.tif",
        ),
        MirrorEndpoint::new(
            "OpenTopography",
            "https://opentopography.s3.sdsc.edu/raster/COP30/COP30_hh/{cop30}.tif",
        ),
    ]
}

/// Wire layout expected from a population source.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PopulationSourceLayout {
    /// `{base}/{iso3}_ppp_2020_UNadj_constrained.tif`
    #[default]
    FlatTiff,
    /// `{base}/{ISO3}/{iso3}_ppp_2020_UNadj_constrained.tif`
    WorldPopDirectory,
    /// `{base}/{iso3}/{iso3}_ppp_2020_UNadj_constrained.tif`
    SourceCooperativeDirectory,
    /// GitHub Release assets stored under `{base}`.
    GitHubRelease,
}

impl PopulationSourceLayout {
    pub fn label(self) -> &'static str {
        match self {
            Self::FlatTiff => "Flat GeoTIFF",
            Self::WorldPopDirectory => "WorldPop country directory",
            Self::SourceCooperativeDirectory => "Source Cooperative country directory",
            Self::GitHubRelease => "GitHub Release assets",
        }
    }
}

/// A country population endpoint and its expected archive layout.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PopulationSource {
    pub enabled: bool,
    pub label: String,
    pub base_url: String,
    pub layout: PopulationSourceLayout,
    /// Enables the `.7z.001`, `.7z.002`, ... release-asset reconstruction path.
    pub multipart_7z: bool,
}

impl PopulationSource {
    pub fn new(
        label: impl Into<String>,
        base_url: impl Into<String>,
        layout: PopulationSourceLayout,
        multipart_7z: bool,
    ) -> Self {
        Self {
            enabled: true,
            label: label.into(),
            base_url: base_url.into(),
            layout,
            multipart_7z,
        }
    }

    /// Upgrade the former built-in unconstrained upstream, preserving user
    /// ordering, labels, and enablement. Custom endpoints keep their layout.
    pub fn migrate_legacy_worldpop(mut self) -> Self {
        if self.base_url.trim_end_matches('/')
            == "https://data.worldpop.org/GIS/Population/Global_2000_2020/2020"
        {
            self.base_url = "https://data.source.coop/wfp/wp-pop-icunadj".into();
            self.layout = PopulationSourceLayout::SourceCooperativeDirectory;
            self.multipart_7z = false;
        }
        self
    }
}

impl Default for PopulationSource {
    fn default() -> Self {
        Self::new(
            "Population mirror",
            "https://example.invalid",
            PopulationSourceLayout::FlatTiff,
            false,
        )
    }
}

/// Shipped population sources, listed in preference order.
pub fn default_population_sources() -> Vec<PopulationSource> {
    vec![
        PopulationSource::new(
            "RidgeCast Cloudflare mirror",
            "https://worldpop.ridgecast.org",
            PopulationSourceLayout::FlatTiff,
            false,
        ),
        PopulationSource::new(
            "WFP / Source Cooperative (constrained)",
            "https://data.source.coop/wfp/wp-pop-icunadj",
            PopulationSourceLayout::SourceCooperativeDirectory,
            false,
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A downgraded mirror is silently as good as a compromised one: nothing
    /// downstream authenticates a tile or an archive after it lands.
    #[test]
    fn a_plaintext_mirror_is_never_rendered() {
        let insecure = MirrorEndpoint::new("Plaintext", "http://example.test/{tile}");
        assert_eq!(insecure.render(&[("{tile}", "n47w122")]), None);

        let secure = MirrorEndpoint::new("TLS", "https://example.test/{tile}");
        assert_eq!(
            secure.render(&[("{tile}", "n47w122")]).as_deref(),
            Some("https://example.test/n47w122")
        );

        assert!(is_transport_secure("HTTPS://example.test/x"));
        assert!(!is_transport_secure("ftp://example.test/x"));
        assert!(!is_transport_secure("example.test/x"));
        assert!(!is_transport_secure("https:/example.test/x"));
    }

    /// Every shipped default has to survive the scheme check, or the app has no
    /// working mirrors out of the box.
    #[test]
    fn every_default_endpoint_is_https() {
        for mirror in default_us3dep_s3_mirrors()
            .iter()
            .chain(default_glo30_mirrors().iter())
        {
            assert!(
                is_transport_secure(&mirror.url_template),
                "{} is not https",
                mirror.label
            );
        }
        for source in default_population_sources() {
            assert!(
                is_transport_secure(&source.base_url),
                "{} is not https",
                source.label
            );
        }
    }

    #[test]
    fn source_preferences_round_trip_without_losing_order_or_archive_mode() {
        let mut sources = default_population_sources();
        sources.push(PopulationSource::new(
            "Custom GitHub mirror",
            "https://github.com/example/worldpop-mirror/releases/download/v2020",
            PopulationSourceLayout::GitHubRelease,
            true,
        ));
        let restored: Vec<PopulationSource> =
            serde_json::from_str(&serde_json::to_string(&sources).unwrap()).unwrap();

        assert_eq!(restored, sources);
        assert_eq!(
            restored[1].layout,
            PopulationSourceLayout::SourceCooperativeDirectory
        );
        assert!(restored[2].multipart_7z);
        assert_eq!(restored[2].layout, PopulationSourceLayout::GitHubRelease);
    }
}
