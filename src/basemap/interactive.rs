//! Bounded, cache-aware network requests for the interactive raster basemap.

use super::{BaseMap, MAX_TILE_BODY_BYTES, cache::normal_tile};
use crate::engine::disk_cache::{self, CacheCategory};
use crate::engine::download_tracker::{self, DownloadControlState};
use crate::engine::source_health::{Outcome, Source, http_outcome};
use http_cache::{
    CACacheManager, CacheManager, CacheMode, HttpCache, HttpCacheOptions, HttpResponse,
};
use std::path::Path;
use std::sync::mpsc;
use std::time::Duration;
use walkers::TileId;

const CLIENT_AGENT: &str = "ridgecast/0.1 (desktop map client)";
const PARALLEL_REQUESTS: usize = 4;
const QUEUE_SIZE: usize = 16;
const TRANSIENT_RETRY: Duration = Duration::from_secs(3);
const MISSING_RETRY: Duration = Duration::from_secs(300);

#[derive(Clone, Copy)]
pub(crate) struct Request {
    pub id: TileId,
    pub generation: u64,
    pub cache_revision: u64,
}

impl Request {
    fn current(self) -> bool {
        download_tracker::control_state() == DownloadControlState::Running
            && download_tracker::is_cancel_generation_current(self.generation)
            && disk_cache::clear_revision(CacheCategory::MapTiles) == self.cache_revision
    }
}

pub(crate) enum Reply {
    Tile(walkers::Tile),
    Retry(Duration),
    Canceled,
}

pub(crate) fn start(
    root: &Path,
    source: BaseMap,
    ctx: egui::Context,
) -> (
    tokio::sync::mpsc::Sender<Request>,
    mpsc::Receiver<(Request, Reply)>,
) {
    let (requests, mut work) = tokio::sync::mpsc::channel::<Request>(QUEUE_SIZE);
    let (results, replies) = mpsc::channel();
    let directory = root.join(source.cache_name().unwrap_or_default());
    std::thread::spawn(move || {
        let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        else {
            return;
        };
        let cache = std::sync::Arc::new(HttpCache {
            mode: CacheMode::Default,
            manager: CACacheManager::new(directory, false),
            options: HttpCacheOptions::default(),
        });
        let Ok(client) = reqwest::Client::builder()
            .user_agent(CLIENT_AGENT)
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(12))
            .build()
        else {
            return;
        };
        runtime.block_on(async move {
            let mut jobs = tokio::task::JoinSet::new();
            loop {
                tokio::select! {
                    job = work.recv(), if jobs.len() < PARALLEL_REQUESTS => {
                        let Some(request) = job else { break };
                        let cache = cache.clone();
                        let client = client.clone();
                        let ctx = ctx.clone();
                        jobs.spawn(async move {
                            let url = source.url(crate::map::tiles::tile_key(request.id));
                            let health = Source::new("Basemap tiles", &url)
                                .with_bounds(crate::map::tiles::tile_bounds(request.id));
                            let reply = load(&cache, &client, &url, &health, || request.current()).await;
                            let reply = match reply {
                                Load::Image(rgba) => {
                                    let image = egui::ColorImage::from_rgba_unmultiplied(
                                        [rgba.width() as usize, rgba.height() as usize],
                                        rgba.as_raw(),
                                    );
                                    Reply::Tile(walkers::Tile::Raster(ctx.load_texture("basemap tile", image, Default::default())))
                                }
                                Load::Retry(delay) => Reply::Retry(delay),
                                Load::Canceled => Reply::Canceled,
                            };
                            (request, reply)
                        });
                    }
                    result = jobs.join_next(), if !jobs.is_empty() => {
                        if let Some(Ok((request, reply))) = result {
                            if results.send((request, reply)).is_err() {
                                break;
                            }
                            ctx.request_repaint();
                        }
                    }
                }
            }
        });
    });
    (requests, replies)
}

pub(crate) enum Load {
    Image(image::RgbaImage),
    Retry(Duration),
    Canceled,
}

/// Shared HTTP/cache policy for raw imagery consumed by the 3D renderer.
/// Construct and run on a worker, independently of Walkers texture history.
pub(crate) struct RasterLoader {
    runtime: tokio::runtime::Runtime,
    cache: HttpCache<CACacheManager>,
    client: reqwest::Client,
    source: BaseMap,
}

impl RasterLoader {
    pub(crate) fn new(root: &Path, source: BaseMap) -> Option<Self> {
        Some(Self {
            runtime: tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .ok()?,
            cache: HttpCache {
                mode: CacheMode::Default,
                manager: CACacheManager::new(root.join(source.cache_name()?), false),
                options: HttpCacheOptions::default(),
            },
            client: reqwest::Client::builder()
                .user_agent(CLIENT_AGENT)
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(Duration::from_secs(5))
                .timeout(Duration::from_secs(12))
                .build()
                .ok()?,
            source,
        })
    }

    pub(crate) fn fetch(&self, tile: TileId, current: impl Fn() -> bool + Send + Sync) -> Load {
        let url = self.source.url(crate::map::tiles::tile_key(tile));
        let health =
            Source::new("Basemap tiles", &url).with_bounds(crate::map::tiles::tile_bounds(tile));
        self.runtime
            .block_on(load(&self.cache, &self.client, &url, &health, current))
    }
}

async fn load(
    cache: &HttpCache<CACacheManager>,
    client: &reqwest::Client,
    url: &str,
    source: &Source,
    current: impl Fn() -> bool + Send + Sync,
) -> Load {
    if !current() {
        return Load::Canceled;
    }
    let Ok(url) = reqwest::Url::parse(url) else {
        return Load::Retry(MISSING_RETRY);
    };
    let key = format!("GET:{url}");
    if cacache::metadata(&cache.manager.path, &key)
        .await
        .ok()
        .flatten()
        .is_some_and(|entry| entry.size > MAX_TILE_BODY_BYTES as usize + 128 * 1024)
    {
        let _ = cache.manager.delete(&key).await;
    }
    let transfer = CachedRequest {
        client,
        url,
        headers: http::HeaderMap::from_iter([(
            http::header::USER_AGENT,
            http::HeaderValue::from_static(CLIENT_AGENT),
        )]),
        source,
        current: &current,
    };
    let result = tokio::select! {
        _ = canceled(&current) => return Load::Canceled,
        response = cache.run(transfer) => response,
    };
    if !current() {
        return Load::Canceled;
    }
    match result {
        Ok(response) if response.status == 200 => {
            if let Some(image) = normal_tile(&response.body) {
                Load::Image(image)
            } else {
                let _ = cache.manager.delete(&key).await;
                Load::Retry(TRANSIENT_RETRY)
            }
        }
        Ok(response) if matches!(response.status, 404 | 410) => Load::Retry(MISSING_RETRY),
        _ => Load::Retry(source.remaining().max(TRANSIENT_RETRY)),
    }
}

async fn canceled(current: &(impl Fn() -> bool + Sync)) {
    while current() {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

struct CachedRequest<'a> {
    client: &'a reqwest::Client,
    url: reqwest::Url,
    headers: http::HeaderMap,
    source: &'a Source,
    current: &'a (dyn Fn() -> bool + Send + Sync),
}

impl http_cache::Middleware for CachedRequest<'_> {
    fn is_method_get_head(&self) -> bool {
        true
    }

    fn update_headers(&mut self, parts: &http::request::Parts) -> http_cache::Result<()> {
        self.headers = parts.headers.clone();
        Ok(())
    }

    fn force_no_cache(&mut self) -> http_cache::Result<()> {
        self.headers.insert(
            http::header::CACHE_CONTROL,
            http::HeaderValue::from_static("no-cache"),
        );
        Ok(())
    }

    fn parts(&self) -> http_cache::Result<http::request::Parts> {
        let (mut parts, _) = http::Request::get(self.url.as_str()).body(())?.into_parts();
        parts.headers = self.headers.clone();
        Ok(parts)
    }

    fn url(&self) -> http_cache::Result<reqwest::Url> {
        Ok(self.url.clone())
    }

    async fn remote_fetch(&mut self) -> http_cache::Result<HttpResponse> {
        if !(self.current)() {
            return Err(
                std::io::Error::other("Basemap transfer canceled before request start").into(),
            );
        }
        let attempt = self
            .source
            .admit()
            .map_err(|_| std::io::Error::other("Basemap provider is waiting to retry"))?;
        if !(self.current)() {
            return Err(
                std::io::Error::other("Basemap transfer canceled before request start").into(),
            );
        }
        let mut response = match self
            .client
            .get(self.url.clone())
            .headers(self.headers.clone())
            .send()
            .await
        {
            Ok(response) => response,
            Err(error) => {
                attempt.finish(Outcome::Transport);
                return Err(error.without_url().into());
            }
        };
        let status = response.status();
        let mut body = Vec::new();
        if status == reqwest::StatusCode::OK {
            if response
                .content_length()
                .is_some_and(|size| size > MAX_TILE_BODY_BYTES)
            {
                attempt.finish(Outcome::InvalidData);
                return Err(
                    std::io::Error::other("Basemap response exceeded its size limit").into(),
                );
            }
            loop {
                match response.chunk().await {
                    Ok(Some(chunk)) if body.len() + chunk.len() <= MAX_TILE_BODY_BYTES as usize => {
                        body.extend_from_slice(&chunk)
                    }
                    Ok(Some(_)) => {
                        attempt.finish(Outcome::InvalidData);
                        return Err(std::io::Error::other(
                            "Basemap response exceeded its size limit",
                        )
                        .into());
                    }
                    Ok(None) => break,
                    Err(error) => {
                        attempt.finish(Outcome::Transport);
                        return Err(error.without_url().into());
                    }
                }
            }
            if normal_tile(&body).is_none() {
                attempt.finish(Outcome::InvalidData);
                return Err(std::io::Error::other("Invalid basemap tile").into());
            }
        }
        attempt.finish(if matches!(status.as_u16(), 200 | 304) {
            Outcome::Success
        } else {
            http_outcome(status, response.headers())
        });
        Ok(HttpResponse {
            body,
            headers: response.headers().into(),
            status: status.as_u16(),
            url: response.url().clone(),
            version: response.version().try_into()?,
            metadata: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_request_queued_online_cannot_start_after_going_offline() {
        use http_cache::Middleware;
        use std::sync::atomic::{AtomicBool, Ordering};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}/queued.png", listener.local_addr().unwrap());
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(1))
            .build()
            .unwrap();
        let health = Source::new("Basemap tiles", &url);
        let online = AtomicBool::new(true);
        let currently_online = || online.load(Ordering::Acquire);
        let mut queued = CachedRequest {
            client: &client,
            url: url.parse().unwrap(),
            headers: http::HeaderMap::new(),
            source: &health,
            current: &currently_online,
        };
        online.store(false, Ordering::Release);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        assert!(runtime.block_on(queued.remote_fetch()).is_err());
        assert!(
            matches!(listener.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock)
        );
    }

    #[test]
    fn interactive_basemap_uses_fresh_cache_during_cooldown() {
        let root = tempfile::tempdir().unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let url = format!("{origin}/cached.png");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let cache = HttpCache {
                mode: CacheMode::Default,
                manager: CACacheManager::new(root.path().to_path_buf(), false),
                options: HttpCacheOptions::default(),
            };
            let client = reqwest::Client::builder().no_proxy().timeout(Duration::from_secs(1)).build().unwrap();
            let health = Source::new("Basemap tiles", &url);
            health.admit().unwrap().finish(Outcome::RateLimited(Some(Duration::from_secs(30))));

            let mut file = std::io::Cursor::new(Vec::new());
            image::DynamicImage::new_rgba8(256, 256).write_to(&mut file, image::ImageFormat::Png).unwrap();
            let response = HttpResponse {
                body: file.into_inner(),
                headers: (&http::HeaderMap::from_iter([(http::header::CACHE_CONTROL, http::HeaderValue::from_static("public, max-age=3600"))])).into(),
                status: 200,
                url: reqwest::Url::parse(&url).unwrap(),
                version: http::Version::HTTP_11.try_into().unwrap(),
                metadata: None,
            };
            let request = http::Request::get(&url).header(http::header::USER_AGENT, CLIENT_AGENT).body(()).unwrap();
            let policy = http_cache_semantics::CachePolicy::new(&request, &response.parts().unwrap());
            cache.manager.put(format!("GET:{url}"), response, policy).await.unwrap();

            assert!(matches!(load(&cache, &client, &url, &health, || true).await, Load::Image(_)));
            assert!(matches!(load(&cache, &client, &format!("{origin}/miss.png"), &health, || true).await, Load::Retry(delay) if delay > Duration::from_secs(5)));
            assert!(matches!(load(&cache, &client, &url, &health, || false).await, Load::Canceled));
        });
        listener.set_nonblocking(true).unwrap();
        assert!(
            matches!(listener.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock)
        );
    }
}
