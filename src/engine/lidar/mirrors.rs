//! Transport preferences, kept separate from canonical dataset and tile identity.
use crate::engine::geodata_sources::MirrorEndpoint;
use crate::engine::propagation::DsmSource;
use serde::{Deserialize, Serialize};

pub(crate) mod resilience;
mod routing;

static HEALTH: std::sync::LazyLock<std::sync::Mutex<resilience::Health>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(resilience::Health::default()));

pub(crate) fn defer_provider(url: &str, delay: std::time::Duration) {
    HEALTH.lock().unwrap_or_else(|e| e.into_inner()).defer(
        resilience::host_group(url),
        std::time::Instant::now() + delay.min(std::time::Duration::from_secs(600)),
    );
}

pub(crate) fn provider_wait(url: &str) -> std::time::Duration {
    HEALTH
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remaining(&resilience::host_group(url), std::time::Instant::now())
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MirrorPreferences {
    /// None inherits the source catalog. Some(empty) explicitly disables remote endpoints.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usgs_3dep: Option<Vec<MirrorEndpoint>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub noaa_digital_coast: Option<Vec<MirrorEndpoint>>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub catalog_sources: std::collections::BTreeMap<String, Vec<MirrorEndpoint>>,
}

impl MirrorPreferences {
    pub fn is_inherited(&self) -> bool {
        self.usgs_3dep.is_none()
            && self.noaa_digital_coast.is_none()
            && self.catalog_sources.is_empty()
    }

    pub fn effective_catalog(&self, source_id: &str) -> Vec<MirrorEndpoint> {
        self.catalog_sources
            .get(source_id)
            .cloned()
            .unwrap_or_else(|| {
                super::sources::snapshot()
                    .catalog
                    .source(source_id)
                    .map_or_else(
                        || vec![MirrorEndpoint::new("Provider asset", "{url}")],
                        |source| source.delivery_mirrors(),
                    )
            })
    }

    pub fn configured(&self, source: DsmSource) -> Option<&[MirrorEndpoint]> {
        match source {
            DsmSource::Usgs3dep => self.usgs_3dep.as_deref(),
            DsmSource::NoaaDigitalCoast => self.noaa_digital_coast.as_deref(),
        }
    }

    pub fn set(&mut self, source: DsmSource, mirrors: Option<Vec<MirrorEndpoint>>) {
        match source {
            DsmSource::Usgs3dep => self.usgs_3dep = mirrors,
            DsmSource::NoaaDigitalCoast => self.noaa_digital_coast = mirrors,
        }
    }

    pub fn effective(&self, source: DsmSource) -> Vec<MirrorEndpoint> {
        self.configured(source)
            .map(<[MirrorEndpoint]>::to_vec)
            .unwrap_or_else(|| super::sources::default_mirrors(source))
    }
}

/// Recognize only the two providers whose canonical object layouts we implement.
fn provider_path(base_url: &str) -> Option<(DsmSource, String)> {
    let url = reqwest::Url::parse(base_url).ok()?;
    if url.scheme() != "https" || url.query().is_some() || url.fragment().is_some() {
        return None;
    }
    let host = url.host_str()?;
    let path = url.path().trim_start_matches('/');
    if host == "s3-us-west-2.amazonaws.com" {
        return path
            .strip_prefix("usgs-lidar-public/")
            .map(|path| (DsmSource::Usgs3dep, path.to_string()));
    }
    if matches!(
        host,
        "usgs-lidar-public.s3.amazonaws.com"
            | "usgs-lidar-public.s3-us-west-2.amazonaws.com"
            | "usgs-lidar-public.s3.us-west-2.amazonaws.com"
    ) {
        return Some((DsmSource::Usgs3dep, path.to_string()));
    }
    if matches!(
        host,
        "noaa-nos-coastal-lidar-pds.s3.amazonaws.com"
            | "noaa-nos-coastal-lidar-pds.s3.us-east-1.amazonaws.com"
    ) {
        return Some((DsmSource::NoaaDigitalCoast, path.to_string()));
    }
    None
}

/// Capture preferences on the planning worker before parallel fetches begin.
pub(crate) fn configured_for(base_url: &str) -> Option<Vec<MirrorEndpoint>> {
    let (source, _) = provider_path(base_url)?;
    super::sources::ensure_loaded_on_worker();
    Some(
        crate::engine::propagation::settings()
            .itm_dsm
            .source_mirrors
            .effective(source),
    )
}

/// Mirror changes never change the canonical base URL used to address cached bytes.
pub(crate) fn asset_urls(
    base_url: &str,
    relative_path: &str,
    mirrors: Option<&[MirrorEndpoint]>,
) -> Vec<String> {
    let canonical = format!("{base_url}{relative_path}");
    let Some(mirrors) = mirrors else {
        return vec![canonical];
    };
    let (dataset, path) = match provider_path(base_url) {
        Some((DsmSource::Usgs3dep, prefix)) => (
            prefix.trim_end_matches('/').to_string(),
            relative_path.to_string(),
        ),
        Some((DsmSource::NoaaDigitalCoast, prefix)) => {
            (String::new(), format!("{prefix}{relative_path}"))
        }
        None => (
            String::new(),
            reqwest::Url::parse(&canonical)
                .ok()
                .map(|u| u.path().trim_start_matches('/').to_owned())
                .unwrap_or_else(|| relative_path.to_owned()),
        ),
    };
    let mut urls = Vec::new();
    for mirror in mirrors.iter().take(16) {
        let Some(url) = mirror.render(&[
            ("{dataset}", &dataset),
            ("{path}", &path),
            ("{url}", &canonical),
        ]) else {
            continue;
        };
        if url.contains(['{', '}']) {
            continue;
        }
        let Ok(parsed) = reqwest::Url::parse(&url) else {
            continue;
        };
        if parsed.username().is_empty()
            && parsed.password().is_none()
            && parsed.query().is_none()
            && parsed.fragment().is_none()
            && !urls.contains(&url)
        {
            urls.push(url);
        }
    }
    urls
}

/// Refusals and memory limits must not be retried against another endpoint.
pub(crate) fn fetch_first<T>(
    urls: &[String],
    mut fetch: impl FnMut(&str) -> super::SurfaceResult<T>,
) -> super::SurfaceResult<T> {
    fetch_equivalent(urls, None, None, &mut fetch)
}

/// `affinity` is the canonical object identity for validator-bound ranged reads.
pub(crate) fn fetch_equivalent<T>(
    urls: &[String],
    affinity: Option<&str>,
    preferred: Option<&str>,
    mut fetch: impl FnMut(&str) -> super::SurfaceResult<T>,
) -> super::SurfaceResult<T> {
    let mut last = super::SurfaceError::new(
        super::SurfaceErrorCode::PdalFailed,
        "No enabled, valid LiDAR mirror is configured for this provider",
    );
    let mut attempted = vec![false; urls.len()];
    loop {
        if !crate::engine::download_tracker::current_task_active() {
            return Err(super::SurfaceError::canceled());
        }
        let candidates: Vec<_> = urls
            .iter()
            .enumerate()
            .filter_map(|(index, url)| {
                if attempted[index] {
                    return None;
                }
                let available = HEALTH
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .available(&resilience::endpoint(url), std::time::Instant::now());
                if !available || !provider_wait(url).is_zero() {
                    attempted[index] = true;
                    last = super::SurfaceError::new(
                        super::SurfaceErrorCode::ProviderUnavailable,
                        "LiDAR endpoint is temporarily cooling down after a transient failure",
                    );
                    return None;
                }
                Some((index, resilience::host_group(url)))
            })
            .collect();
        let Some((index, _lease)) = routing::select(
            &candidates,
            affinity,
            preferred.and_then(|url| urls.iter().position(|candidate| candidate == url)),
        ) else {
            break;
        };
        attempted[index] = true;
        let url = &urls[index];
        let endpoint = resilience::endpoint(url);
        match fetch(url) {
            Ok(value) => {
                HEALTH
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .success(&endpoint);
                return Ok(value);
            }
            Err(error)
                if super::report::fatal(&error) || error.detail.contains("source changed") =>
            {
                return Err(error);
            }
            Err(error) => {
                if error.code == super::SurfaceErrorCode::ProviderUnavailable {
                    HEALTH
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .failure(endpoint, std::time::Instant::now());
                }
                last = error;
            }
        }
    }
    Err(last)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mirrors_route_the_same_usgs_object_without_changing_its_dataset_identity() {
        let base = "https://s3-us-west-2.amazonaws.com/usgs-lidar-public/WA_Test/";
        let mirrors = vec![
            MirrorEndpoint::new("First", "https://one.example/{dataset}/{path}"),
            MirrorEndpoint::new("Second", "https://two.example/{dataset}/{path}"),
        ];
        assert_eq!(
            asset_urls(base, "ept-data/10-1-2-3.laz", Some(&mirrors)),
            vec![
                "https://one.example/WA_Test/ept-data/10-1-2-3.laz",
                "https://two.example/WA_Test/ept-data/10-1-2-3.laz",
            ]
        );
    }

    #[test]
    fn empty_preferences_disable_fetches_and_unconfigured_sources_keep_their_url() {
        let base = "https://noaa-nos-coastal-lidar-pds.s3.amazonaws.com/entwine/geoid18/123/";
        assert!(asset_urls(base, "ept.json", Some(&[])).is_empty());
        assert_eq!(
            asset_urls("http://127.0.0.1:1/fixture/", "ept.json", None),
            ["http://127.0.0.1:1/fixture/ept.json"]
        );
    }

    #[test]
    fn catalog_ept_mirrors_render_the_full_canonical_url_and_object_path() {
        let mirrors = vec![
            MirrorEndpoint::new("Canonical", "{url}"),
            MirrorEndpoint::new("Replica", "https://replica.example/{path}"),
        ];
        assert_eq!(
            asset_urls(
                "https://source.example/project/",
                "ept-data/0-0-0-0.laz",
                Some(&mirrors)
            ),
            vec![
                "https://source.example/project/ept-data/0-0-0-0.laz",
                "https://replica.example/project/ept-data/0-0-0-0.laz",
            ]
        );
        assert!(asset_urls("https://source.example/project/", "ept.json", Some(&[])).is_empty());
    }

    #[test]
    fn failover_preserves_order_and_never_retries_a_user_refusal() {
        let urls = vec!["first".to_string(), "second".to_string()];
        let mut attempted = Vec::new();
        let result = fetch_first(&urls, |url| {
            attempted.push(url.to_string());
            if url == "first" {
                Err(super::super::SurfaceError::new(
                    super::super::SurfaceErrorCode::PdalFailed,
                    "unreachable",
                ))
            } else {
                Ok(vec![1, 2, 3])
            }
        })
        .unwrap();
        assert_eq!(attempted, urls);
        assert_eq!(result, [1, 2, 3]);
        attempted.clear();
        let result: super::super::SurfaceResult<()> = fetch_first(&urls, |url| {
            attempted.push(url.to_string());
            Err(super::super::SurfaceError::new(
                super::super::SurfaceErrorCode::DownloadsOffline,
                "offline",
            ))
        });
        assert_eq!(
            result.unwrap_err().code,
            super::super::SurfaceErrorCode::DownloadsOffline
        );
        assert_eq!(attempted, ["first"]);
    }

    #[test]
    fn equivalent_mirrors_share_successful_requests_instead_of_only_failing_over() {
        let urls = vec![
            "https://balanced-first.example/tile".to_owned(),
            "https://balanced-second.example/tile".to_owned(),
        ];
        let selected: Vec<_> = (0..4)
            .map(|_| fetch_first(&urls, |url| Ok(url.to_owned())).unwrap())
            .collect();
        assert_eq!(
            selected,
            [
                urls[0].clone(),
                urls[1].clone(),
                urls[0].clone(),
                urls[1].clone()
            ]
        );
    }

    #[test]
    fn a_busy_equivalent_backend_does_not_receive_the_next_independent_request() {
        let urls = vec![
            "https://busy-first.example/tile".to_owned(),
            "https://idle-second.example/tile".to_owned(),
        ];
        let (started, waiting) = std::sync::mpsc::channel();
        let (release, blocked) = std::sync::mpsc::channel();
        let first_urls = urls.clone();
        let first = std::thread::spawn(move || {
            fetch_first(&first_urls, |url| {
                started.send(url.to_owned()).unwrap();
                blocked
                    .recv_timeout(std::time::Duration::from_secs(5))
                    .unwrap();
                Ok(())
            })
        });
        assert_eq!(
            waiting
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap(),
            urls[0]
        );
        let next = fetch_first(&urls, |url| Ok(url.to_owned())).unwrap();
        release.send(()).unwrap();
        first.join().unwrap().unwrap();
        assert_eq!(next, urls[1]);
    }

    #[test]
    fn disabled_insecure_duplicate_and_credential_urls_are_not_attempted() {
        let mut disabled = MirrorEndpoint::new("Disabled", "https://disabled.example/{path}");
        disabled.enabled = false;
        let mirrors = vec![
            disabled,
            MirrorEndpoint::new("Plain HTTP", "http://bad.example/{path}"),
            MirrorEndpoint::new("Credentials", "https://name:password@bad.example/{path}"),
            MirrorEndpoint::new("Unexpanded", "https://bad.example/{unknown}"),
            MirrorEndpoint::new("First", "https://good.example/{path}"),
            MirrorEndpoint::new("Duplicate", "https://good.example/{path}"),
        ];
        assert_eq!(
            asset_urls(
                "https://noaa-nos-coastal-lidar-pds.s3.amazonaws.com/entwine/geoid18/123/",
                "ept.json",
                Some(&mirrors)
            ),
            ["https://good.example/entwine/geoid18/123/ept.json"]
        );
    }
}
