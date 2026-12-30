use std::io::{Read, Seek, Write};
use std::path::Path;
use std::time::Duration;

use reqwest::{Url, blocking::Client, redirect::Policy};
use serde::Deserialize;

use crate::engine::download_tracker::{self, DownloadControlState};

use super::{CancellationToken, Installed, MAX_EXTRACT_BYTES, SIZE_ERROR, Source, check, prepare};

const HOST: &str = "download.geofabrik.de";
const CATALOG_URL: &str = "https://download.geofabrik.de/index-v1-nogeom.json";
const MAX_CATALOG_BYTES: u64 = 4 * 1024 * 1024;

#[derive(Clone)]
pub(in super::super::super) struct CatalogRegion {
    pub(in super::super::super) name: String,
    pub(in super::super::super) id: String,
    pbf: Url,
}

pub(in super::super::super) fn fetch_catalog(
    cancel: &CancellationToken,
) -> Result<Vec<CatalogRegion>, String> {
    let url = Url::parse(CATALOG_URL).map_err(|error| error.to_string())?;
    let mut json = Vec::new();
    fetch(url, &mut json, MAX_CATALOG_BYTES, cancel)?;
    parse_catalog(&json)
}

fn parse_catalog(json: &[u8]) -> Result<Vec<CatalogRegion>, String> {
    #[derive(Deserialize)]
    struct Catalog {
        features: Vec<Feature>,
    }
    #[derive(Deserialize)]
    struct Feature {
        properties: Properties,
    }
    #[derive(Deserialize)]
    struct Properties {
        id: String,
        name: String,
        urls: Option<Links>,
    }
    #[derive(Deserialize)]
    struct Links {
        pbf: Option<String>,
    }

    let catalog: Catalog = serde_json::from_slice(json)
        .map_err(|_| "Geofabrik returned an unreadable region list.")?;
    let mut regions = Vec::new();
    for Feature { properties: entry } in catalog.features {
        let Some(link) = entry.urls.and_then(|links| links.pbf) else {
            continue;
        };
        let Ok(pbf) = Url::parse(&link) else { continue };
        if valid_url(&pbf, false)
            && !entry.name.is_empty()
            && entry.name.len() <= 200
            && !entry.id.is_empty()
            && entry.id.len() <= 200
        {
            regions.push(CatalogRegion {
                name: entry.name,
                id: entry.id,
                pbf,
            });
        }
    }
    regions.sort_by_cached_key(|entry| (entry.name.to_lowercase(), entry.id.clone()));
    regions.dedup_by(|a, b| a.id == b.id);
    if regions.is_empty() {
        return Err("Geofabrik returned no downloadable regions.".into());
    }
    Ok(regions)
}

pub(in super::super::super) fn download(
    root: &Path,
    region: CatalogRegion,
    cancel: &CancellationToken,
    progress: impl Fn(&'static str),
) -> Result<Installed, String> {
    let dir = super::cache_dir(root);
    std::fs::create_dir_all(&dir)
        .map_err(|error| format!("Could not create the road data cache. {error}"))?;
    let mut temporary = tempfile::tempfile_in(dir)
        .map_err(|error| format!("Could not stage the road download. {error}"))?;
    progress("Downloading regional roads from Geofabrik…");
    fetch(region.pbf, &mut temporary, MAX_EXTRACT_BYTES, cancel)?;
    temporary.rewind().map_err(|error| error.to_string())?;
    let meta = Installed {
        name: region.name,
        source: Source::Geofabrik,
    };
    prepare(root, temporary, meta, cancel, &progress)
}

fn valid_url(url: &Url, catalog: bool) -> bool {
    url.scheme() == "https"
        && url.host_str() == Some(HOST)
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none()
        && if catalog {
            url.path() == "/index-v1-nogeom.json"
        } else {
            url.path().ends_with(".osm.pbf")
        }
}

fn fetch(
    url: Url,
    output: &mut impl Write,
    limit: u64,
    cancel: &CancellationToken,
) -> Result<(), String> {
    let catalog = limit == MAX_CATALOG_BYTES;
    if !valid_url(&url, catalog) {
        return Err("Invalid Geofabrik download address.".into());
    }
    let generation = download_tracker::cancel_all_generation();
    network_available(generation, cancel)?;
    let client = Client::builder()
        .user_agent(concat!(
            "RidgeCast/",
            env!("CARGO_PKG_VERSION"),
            " (https://github.com/wlockwood/ridgecast)"
        ))
        .redirect(Policy::custom(move |attempt| {
            if attempt.previous().len() <= 3 && valid_url(attempt.url(), catalog) {
                attempt.follow()
            } else {
                attempt.error("Unexpected Geofabrik redirect")
            }
        }))
        .retry(reqwest::retry::never())
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(|_| "Could not start the Geofabrik download.")?;
    let mut response = client
        .get(url)
        .send()
        .and_then(reqwest::blocking::Response::error_for_status)
        .map_err(|error| format!("Could not download road data from Geofabrik. {error}"))?;
    let too_large = if catalog {
        "The region list is too large."
    } else {
        SIZE_ERROR
    };
    if response
        .content_length()
        .is_some_and(|length| length > limit)
    {
        return Err(too_large.into());
    }
    copy_bounded(&mut response, output, limit, too_large, || {
        network_available(generation, cancel)
    })
}

fn network_available(generation: u64, cancel: &CancellationToken) -> Result<(), String> {
    check(cancel)?;
    if generation != download_tracker::cancel_all_generation() {
        return Err("The road download was canceled.".into());
    }
    match download_tracker::control_state() {
        DownloadControlState::Running => Ok(()),
        DownloadControlState::Paused => {
            Err("Downloads are paused. Resume downloads and try again.".into())
        }
        DownloadControlState::Offline => {
            Err("RidgeCast is offline. You can still import local road data.".into())
        }
    }
}

fn copy_bounded(
    input: &mut impl Read,
    output: &mut impl Write,
    limit: u64,
    too_large: &str,
    checkpoint: impl Fn() -> Result<(), String>,
) -> Result<(), String> {
    let mut consumed = 0;
    let mut chunk = [0; 64 * 1024];
    loop {
        checkpoint()?;
        let count = input
            .read(&mut chunk)
            .map_err(|error| format!("Road download interrupted. {error}"))?;
        if count == 0 {
            return Ok(());
        }
        consumed += count as u64;
        if consumed > limit {
            return Err(too_large.into());
        }
        output
            .write_all(&chunk[..count])
            .map_err(|error| format!("Could not store road data. {error}"))?;
    }
}

#[cfg(test)]
#[test]
fn catalog_and_redirect_targets_use_public_geofabrik_addresses() {
    let catalog = br#"{"features":[
      {"properties":{"id":"us/wa","name":"Washington","urls":{"pbf":"https://download.geofabrik.de/us/wa-latest.osm.pbf"}}},
      {"properties":{"id":"none","name":"No PBF"}},
      {"properties":{"id":"nope","name":"Off host","urls":{"pbf":"https://download.geofabrik.de.example.org/x.osm.pbf"}}}
    ]}"#;
    let regions = parse_catalog(catalog).unwrap();
    assert_eq!(regions.len(), 1);
    assert_eq!(regions[0].id, "us/wa");
    assert!(valid_url(
        &regions[0].pbf.join("wa-261215.osm.pbf").unwrap(),
        false
    ));
    for invalid in [
        "http://download.geofabrik.de/w.osm.pbf",
        "https://download.geofabrik.de:123/w.osm.pbf",
        "https://user@download.geofabrik.de/w.osm.pbf",
        "https://example.org/w.osm.pbf",
    ] {
        assert!(!valid_url(&Url::parse(invalid).unwrap(), false));
    }
}

#[cfg(test)]
#[test]
fn streaming_input_is_bounded_without_a_content_length() {
    let mut output = Vec::new();
    let result = copy_bounded(&mut &b"roads"[..], &mut output, 4, "too large", || Ok(()));
    assert_eq!(result.unwrap_err(), "too large");
    assert!(output.is_empty());
}
