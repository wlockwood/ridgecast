//! Basemap selection, attribution, and tile fetching.
//!
//! Which basemap a project uses, and how to fetch one of its tiles, is
//! independent of the map widget that displays the result: an image export
//! needs exactly this and none of the Walkers state. The widget half lives in
//! the desktop map module.

pub mod cache;

/// Background map shown underneath RidgeCast's analysis layers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum BaseMap {
    None,
    #[default]
    Road,
    Topographic,
    Satellite,
}

impl BaseMap {
    pub const ALL: [Self; 4] = [Self::None, Self::Road, Self::Topographic, Self::Satellite];

    pub fn label(self) -> &'static str {
        match self {
            Self::None => "None (White)",
            Self::Road => "Road",
            Self::Topographic => "Topographic",
            Self::Satellite => "Satellite / Aerial",
        }
    }

    pub fn max_zoom(self) -> u8 {
        match self {
            Self::None => 23,
            Self::Road => 19,
            Self::Topographic => 17,
            Self::Satellite => 23,
        }
    }

    /// Tile URL in slippy-map z/x/y order, except Esri, which puts y before x. Empty for `None`.
    pub fn tile_url(self, zoom: i32, x: i64, y: i64) -> String {
        match self {
            Self::None => String::new(),
            Self::Road => format!("https://tile.openstreetmap.org/{zoom}/{x}/{y}.png"),
            Self::Topographic => {
                let subdomain = opentopomap_mirror(x, y);
                format!("https://{subdomain}.tile.opentopomap.org/{zoom}/{x}/{y}.png")
            }
            Self::Satellite => format!(
                // Esri otherwise returns a 200 response containing its "Map data not yet
                // available" placeholder. A 404 lets Walkers ignore the missing tile and
                // display the deepest cached parent tile, cropped and scaled to fit.
                "https://services.arcgisonline.com/ArcGIS/rest/services/World_Imagery/MapServer/tile/{zoom}/{y}/{x}?blankTile=false"
            ),
        }
    }
}

/// The largest basemap tile body we will hold in memory.
///
/// A slippy-map tile is a 256x256 PNG or JPEG -- tens of kilobytes. Four
/// megabytes is far above anything a provider legitimately serves and far below
/// anything that hurts.
pub const MAX_TILE_BODY_BYTES: u64 = 4 * 1024 * 1024;

/// Fetches and decodes one basemap tile, bounding both the transfer and the
/// decode. Returns `None` on any failure, including oversized or undecodable bodies.
/// Blocking: call from a worker thread only.
///
/// Image exports fetch hundreds of these across several threads at once, and
/// every byte comes from a third-party tile server. `Response::bytes` reads to
/// end without a ceiling and `image::load_from_memory` decodes with the crate's
/// default 512 MiB allocation budget and no dimension limit, so a single
/// oversized or malformed response -- a provider outage page, a compression
/// bomb, a header claiming 60000x60000 -- could take the process down while the
/// user is only exporting a picture. Bounding both is the whole fix; neither
/// limit is reachable by a real tile.
pub fn fetch_tile_image(client: &reqwest::blocking::Client, url: &str) -> Option<image::RgbaImage> {
    use crate::engine::source_health::{Outcome, Source, http_outcome};
    use std::io::Read;

    let attempt = Source::new("Basemap tiles", url).admit().ok()?;
    let response = match client.get(url).send() {
        Ok(response) => response,
        Err(_) => {
            attempt.finish(Outcome::Transport);
            return None;
        }
    };
    if !response.status().is_success() {
        attempt.finish(http_outcome(response.status(), response.headers()));
        return None;
    }
    if response
        .content_length()
        .is_some_and(|length| length > MAX_TILE_BODY_BYTES)
    {
        attempt.finish(Outcome::InvalidData);
        return None;
    }

    let mut body = Vec::new();
    if response
        .take(MAX_TILE_BODY_BYTES + 1)
        .read_to_end(&mut body)
        .is_err()
    {
        attempt.finish(Outcome::Transport);
        return None;
    }
    let image = decode_tile_image(&body);
    attempt.finish(if image.is_some() {
        Outcome::Success
    } else {
        Outcome::InvalidData
    });
    image
}

fn decode_tile_image(body: &[u8]) -> Option<image::RgbaImage> {
    decode_image_with_limit(body, 4096)
}

fn decode_image_with_limit(body: &[u8], max_side: u32) -> Option<image::RgbaImage> {
    if body.len() as u64 > MAX_TILE_BODY_BYTES {
        return None;
    }

    let mut limits = image::Limits::default();
    // Providers serve 256x256; retina variants reach 512. 4096 leaves room for
    // an unusual source without leaving room for an allocation attack.
    limits.max_image_width = Some(max_side);
    limits.max_image_height = Some(max_side);
    limits.max_alloc = Some(64 * 1024 * 1024);

    let mut reader = image::ImageReader::new(std::io::Cursor::new(body))
        .with_guessed_format()
        .ok()?;
    reader.limits(limits);
    Some(reader.decode().ok()?.to_rgba8())
}

/// OpenTopoMap mirrors, which serve identical tiles from privately funded
/// hardware and ask clients to spread requests across all three.
const OPENTOPOMAP_MIRRORS: [char; 3] = ['a', 'b', 'c'];

/// Picks the OpenTopoMap mirror for a tile.
///
/// Selection is deterministic in the tile coordinates rather than random or
/// round-robin: the on-disk tile cache is keyed by URL, so a tile that resolved
/// to a different host on each request would be stored once per mirror and
/// would triple the upstream traffic that caching exists to avoid.
fn opentopomap_mirror(x: i64, y: i64) -> char {
    let index = x
        .wrapping_add(y)
        .rem_euclid(OPENTOPOMAP_MIRRORS.len() as i64);
    OPENTOPOMAP_MIRRORS[index as usize]
}

#[cfg(test)]
mod tests {
    use super::{BaseMap, OPENTOPOMAP_MIRRORS, opentopomap_mirror};
    use std::collections::HashSet;

    #[test]
    fn image_tiles_respect_cooldown_across_distinct_urls() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::time::Duration;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let done = AtomicBool::new(false);
        let requests = AtomicUsize::new(0);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                while !done.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            stream.set_nonblocking(false).unwrap();
                            stream.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
                            assert_ne!(stream.read(&mut [0; 4096]).unwrap(), 0);
                            requests.fetch_add(1, Ordering::Relaxed);
                            stream.write_all(b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 30\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(2));
                        }
                        Err(error) => panic!("{error}"),
                    }
                }
            });
            let client = reqwest::blocking::Client::builder()
                .no_proxy()
                .timeout(Duration::from_secs(2))
                .build()
                .unwrap();
            for object in ["one", "two"] {
                assert!(
                    super::fetch_tile_image(&client, &format!("http://{address}/{object}"))
                        .is_none()
                );
            }
            done.store(true, Ordering::Release);
        });
        assert_eq!(requests.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn topographic_tiles_spread_across_every_opentopomap_mirror() {
        let used: HashSet<char> = (0..16)
            .flat_map(|x| (0..16).map(move |y| opentopomap_mirror(x, y)))
            .collect();

        assert_eq!(
            used,
            OPENTOPOMAP_MIRRORS.into_iter().collect::<HashSet<_>>()
        );
    }

    #[test]
    fn topographic_mirror_is_stable_for_a_given_tile() {
        // The disk cache is keyed by URL, so repeated lookups of one tile must
        // not alternate hosts.
        for (x, y) in [(0, 0), (41, 92), (1234, 5678)] {
            let first = BaseMap::Topographic.tile_url(8, x, y);
            assert_eq!(first, BaseMap::Topographic.tile_url(8, x, y));
        }
    }

    #[test]
    fn tile_urls_use_each_providers_coordinate_order() {
        assert_eq!(BaseMap::None.tile_url(8, 41, 92), "");
        assert_eq!(
            BaseMap::Road.tile_url(8, 41, 92),
            "https://tile.openstreetmap.org/8/41/92.png"
        );
        assert_eq!(
            BaseMap::Topographic.tile_url(8, 41, 92),
            "https://b.tile.opentopomap.org/8/41/92.png"
        );
        assert_eq!(
            BaseMap::Satellite.tile_url(8, 41, 92),
            "https://services.arcgisonline.com/ArcGIS/rest/services/World_Imagery/MapServer/tile/8/92/41?blankTile=false"
        );
    }
}
