//! Optional session surface for point studies. Disk entries are the original
//! validated Overpass responses. Nothing here changes a measured LiDAR cache.
mod raster;
#[cfg(test)]
mod tests;
use super::download_tracker as dl;
use sha2::{Digest, Sha256};
use std::{
    io::{Read, Write},
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

pub const SIDE: usize = 512;
const LIMIT: usize = 4 * 1024 * 1024;
pub const DEFAULT_ENDPOINT: &str = "https://overpass-api.de/api/interpreter";
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Area {
    west: f64,
    east: f64,
    south: f64,
    north: f64,
}
impl Area {
    /// A bounded square near the observer. No wrapped boxes or polar expansion.
    pub fn around(lat: f64, lon: f64, radius_m: f64) -> Result<Self, &'static str> {
        if !(-80.0..=80.).contains(&lat)
            || !(-180.0..=180.).contains(&lon)
            || !(100.0..=1000.).contains(&radius_m)
        {
            return Err("Choose a centre within 80° latitude and a half-width of 100–1,000 m.");
        }
        let y = radius_m / 111_195.;
        let x = y / lat.to_radians().cos();
        if lon - x < -180. || lon + x > 180. {
            return Err("Choose an area that does not cross the date line.");
        }
        let round = |x: f64| (x * 1e6).round() / 1e6;
        Ok(Self {
            west: round(lon - x),
            east: round(lon + x),
            south: round(lat - y),
            north: round(lat + y),
        })
    }
    pub fn bounds(self) -> [f64; 4] {
        [self.south, self.west, self.north, self.east]
    }
    fn coordinates(self, lat: f64, lon: f64) -> (f64, f64) {
        (
            (lon - self.west) / (self.east - self.west) * SIDE as f64,
            (self.north - lat) / (self.north - self.south) * SIDE as f64,
        )
    }
    fn query(self) -> String {
        let [s, w, n, e] = self.bounds();
        format!(
            r#"[out:json][timeout:20][maxsize:33554432];way["building"]({s:.6},{w:.6},{n:.6},{e:.6});out geom 10001;"#
        )
    }
}

pub struct Surface {
    pub area: Area,
    key: [u8; 32],
    heights: Vec<f32>,
    /// Counts of ways using explicit heights, levels and defaults, respectively.
    pub counts: [usize; 3],
    pub skipped: usize,
}
impl std::fmt::Debug for Surface {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.debug_struct("Surface")
            .field("area", &self.area)
            .field("counts", &self.counts)
            .finish_non_exhaustive()
    }
}
impl PartialEq for Surface {
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key && self.area == other.area
    }
}
impl Surface {
    pub fn height(&self, lat: f64, lon: f64) -> Option<f64> {
        let (x, y) = self.area.coordinates(lat, lon);
        if !(0.0..SIDE as f64).contains(&x) || !(0.0..SIDE as f64).contains(&y) {
            return None;
        }
        let value = self.heights[y as usize * SIDE + x as usize];
        (value > 0.).then_some(value as f64)
    }
    pub fn cells(&self) -> &[f32] {
        &self.heights
    }
}

fn check(cancel: &AtomicBool) -> Result<(), String> {
    if cancel.load(Ordering::Acquire) {
        Err("Building request canceled.".into())
    } else {
        Ok(())
    }
}
fn endpoint(value: &str) -> Result<reqwest::Url, String> {
    let url = reqwest::Url::parse(value).map_err(|_| "Enter a valid HTTPS Overpass endpoint.")?;
    if value.len() > 1024
        || url.scheme() != "https"
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err("Use a plain HTTPS endpoint without credentials, query or fragment.".into());
    }
    Ok(url)
}
/// Direct-mapped cache with 32 slots. Verify the full endpoint/query digest
/// and payload checksum, never a filename or a truncated key alone.
fn slot(root: &Path, url: &reqwest::Url, query: &str) -> (std::path::PathBuf, [u8; 32]) {
    let key: [u8; 32] = Sha256::new()
        .chain_update(url.as_str())
        .chain_update([0])
        .chain_update(query)
        .finalize()
        .into();
    (
        root.join("osm-buildings")
            .join(format!("{:02}.bin", key[0] % 32)),
        key,
    )
}
fn cached(path: &Path, key: [u8; 32]) -> Option<Vec<u8>> {
    let mut file = std::fs::File::open(path).ok()?;
    let mut header = [0; 64];
    file.read_exact(&mut header).ok()?;
    if header[..32] != key {
        return None;
    }
    let mut bytes = vec![];
    file.take(LIMIT as u64 + 1).read_to_end(&mut bytes).ok()?;
    (bytes.len() <= LIMIT && Sha256::digest(&bytes)[..] == header[32..]).then_some(bytes)
}
#[derive(Clone, Copy, PartialEq)]
pub enum Mode {
    CachedOnly,
    FetchMissing,
    Refresh,
}
pub fn load(
    root: &Path,
    endpoint_text: &str,
    area: Area,
    mode: Mode,
    cancel: &AtomicBool,
) -> Result<(Surface, bool), String> {
    check(cancel)?;
    let url = endpoint(endpoint_text)?;
    let query = area.query();
    let (path, key) = slot(root, &url, &query);
    if mode != Mode::Refresh
        && let Some(bytes) = cached(&path, key)
    {
        let surface = raster::rasterize(&bytes, area, Sha256::digest(&bytes).into(), cancel)?;
        return Ok((surface, true));
    }
    if mode == Mode::CachedOnly {
        return Err("No valid cache entry for this box and endpoint.".into());
    }
    let bytes = fetch(url, query, cancel)?;
    let digest: [u8; 32] = Sha256::digest(&bytes).into();
    let surface = raster::rasterize(&bytes, area, digest, cancel)?;
    check(cancel)?;
    let tmp = crate::shared_config::stage_atomic_write(&path, |file| {
        file.write_all(&key)?;
        file.write_all(&digest)?;
        file.write_all(&bytes)
    })
    .map_err(|e| e.to_string())?;
    check(cancel)?;
    crate::shared_config::publish_atomic_write(&path, tmp).map_err(|e| e.to_string())?;
    Ok((surface, false))
}

fn fetch(url: reqwest::Url, query: String, cancel: &AtomicBool) -> Result<Vec<u8>, String> {
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .user_agent(concat!(
            "RidgeCast/",
            env!("CARGO_PKG_VERSION"),
            " (manual building study)"
        ))
        .connect_timeout(Duration::from_secs(8))
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(|e| e.to_string())?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
    let ticket = dl::begin_download_cancellable(&|| cancel.load(Ordering::Acquire))
        .ok_or("Work Offline or cancellation prevented the building request.")?;
    runtime.block_on(async {
        let download = async {
            check(cancel)?;
            let mut response = client
                .post(url)
                .header("Content-Type", "text/plain; charset=UTF-8")
                .body(query)
                .send()
                .await
                .map_err(|e| e.to_string())?;
            if !response.status().is_success() {
                return Err(format!("Overpass returned HTTP {}.", response.status()));
            }
            let mut bytes = Vec::new();
            while let Some(chunk) = response.chunk().await.map_err(|e| e.to_string())? {
                if chunk.len() > LIMIT - bytes.len() {
                    return Err("Building response exceeds 4 MiB. Reduce area.".into());
                }
                bytes.extend_from_slice(&chunk);
            }
            Ok(bytes)
        };
        tokio::pin!(download);
        loop {
            check(cancel)?;
            if !dl::checkpoint_cancellable(ticket, &|| cancel.load(Ordering::Acquire)) {
                return Err("Building transfer stopped.".into());
            }
            tokio::select! {
                result=&mut download=>return result,
                _=tokio::time::sleep(Duration::from_millis(100))=>{}
            }
        }
    })
}

/// Fills gaps along one detailed link profile. The path spacing can be
/// coarser than a roof. Probe the half-interval on either side of each
/// interior vertex and use only the exact coordinate at a terminal.
impl Surface {
    pub(crate) fn fill_profile(&self, profile: super::itm_dsm::CoarseProfile<'_>) -> usize {
        use super::terrain::{ElevationSource, profile_point};
        let n = profile.clutter.len();
        if n < 2 {
            return 0;
        }
        let mut used = 0;
        for (index, height) in profile.clutter.iter_mut().enumerate() {
            if !(profile.active)() {
                break;
            }
            let Some(ground) = profile.samples.get(index) else {
                break;
            };
            if profile.measured.get(index).copied().unwrap_or(true)
                || matches!(
                    ground.source,
                    ElevationSource::Glo30 | ElevationSource::Fallback
                )
            {
                continue;
            }
            let steps = if index == 0 || index + 1 == n { 0 } else { 4 };
            let mut peak = 0f64;
            for s in -steps..=steps {
                let fraction = (index as f64 + f64::from(s) / 8.) / (n - 1) as f64;
                let (lat, lon) = profile_point(profile.start, profile.end, fraction);
                if let Some(value) = self.height(lat, lon) {
                    peak = peak.max(value);
                }
            }
            if peak > 0. {
                *height = peak;
                used += 1;
            }
        }
        used
    }
}
