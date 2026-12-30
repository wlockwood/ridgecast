//! Cache-only obstruction colors for bare-earth mesh tiles. Unlike the height
//! mode this layer cannot alter the ray index or move a site.
use super::{
    render::SceneTexture,
    terrain::{TerrainCache, TileKey},
};
use crate::engine::{itm_dsm, local_raster::SURFACE_RASTERS, propagation::PropagationSettings};
use crate::map::dsm::{DsmDrawMode, DsmTiles};
use std::collections::HashMap;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
    mpsc,
};

struct Request {
    generation: usize,
    key: TileKey,
    settings: Arc<PropagationSettings>,
}

type Reply = (usize, TileKey, Option<Arc<SceneTexture>>);

struct Worker {
    requests: mpsc::SyncSender<Request>,
    replies: mpsc::Receiver<Reply>,
}

impl Worker {
    fn start(cancel: Arc<AtomicUsize>, ctx: egui::Context) -> Self {
        let (requests, work) = mpsc::sync_channel::<Request>(1);
        let (results, replies) = mpsc::sync_channel(2);
        std::thread::spawn(move || {
            for request in work {
                let generation = request.generation;
                let key = request.key;
                if cancel.load(Ordering::Acquire) == generation {
                    let texture = DsmTiles::render_tile(
                        key.into(),
                        0.72,
                        DsmDrawMode::ClutterAbsolute,
                        Arc::clone(&cancel),
                        generation,
                        &request.settings,
                    )
                    .and_then(texture);
                    if results.send((generation, key, texture)).is_err() {
                        break;
                    }
                }
                ctx.request_repaint();
            }
        });
        Self { requests, replies }
    }
}

fn texture(image: egui::ColorImage) -> Option<Arc<SceneTexture>> {
    if !image.pixels.iter().any(|pixel| pixel.a() != 0) {
        return None;
    }
    // The scene shader blends straight alpha, including thin corridor edges.
    let rgba = image
        .pixels
        .iter()
        .flat_map(|color| color.to_srgba_unmultiplied())
        .collect();
    Some(Arc::new(SceneTexture {
        size: image.size.map(|n| n as u32),
        levels: 1,
        rgba,
    }))
}

#[derive(Default)]
pub(crate) struct Tint {
    worker: Option<Worker>,
    cancel: Arc<AtomicUsize>,
    revision: (u64, u64),
    settings: Option<Arc<PropagationSettings>>,
    // Only the terrain worker's bounded draw set is retained, including misses.
    textures: HashMap<TileKey, Option<Arc<SceneTexture>>>,
    pending: Vec<TileKey>,
    keys: Vec<TileKey>,
}

impl Drop for Tint {
    fn drop(&mut self) {
        self.cancel.fetch_add(1, Ordering::Release);
    }
}

impl Tint {
    fn invalidate(&mut self) {
        self.cancel.fetch_add(1, Ordering::AcqRel);
        self.pending.clear();
        self.keys.clear();
        self.textures.clear();
        self.settings = None;
    }

    pub(crate) fn update(
        &mut self,
        terrain: &TerrainCache,
        settings: Option<&PropagationSettings>,
        ctx: &egui::Context,
    ) {
        // Wait until the previous raised mesh has been replaced by bare ground.
        let status = terrain.status();
        let Some(settings) =
            settings.filter(|_| status.surface_scale && !status.surface_ready && status.ready != 0)
        else {
            if self.settings.is_some() {
                self.invalidate();
            }
            return;
        };
        let revision = (itm_dsm::data_revision(), SURFACE_RASTERS.revision());
        if self.revision != revision
            || self
                .settings
                .as_ref()
                .is_none_or(|old| old.itm_dsm.local_surfaces != settings.itm_dsm.local_surfaces)
        {
            self.invalidate();
            self.revision = revision;
        }
        let settings = self
            .settings
            .get_or_insert_with(|| Arc::new(settings.clone()));
        let tiles = terrain.tiles();
        if self
            .keys
            .iter()
            .copied()
            .ne(tiles.iter().map(|tile| tile.key))
        {
            self.cancel.fetch_add(1, Ordering::AcqRel);
            self.pending.clear();
            self.keys.clear();
            self.keys.extend(tiles.iter().map(|tile| tile.key));
            self.textures.retain(|key, _| self.keys.contains(key));
        }
        let generation = self.cancel.load(Ordering::Acquire);
        let worker = self
            .worker
            .get_or_insert_with(|| Worker::start(Arc::clone(&self.cancel), ctx.clone()));
        while let Ok((id, key, texture)) = worker.replies.try_recv() {
            if id == generation {
                self.pending.retain(|k| *k != key);
                self.textures.insert(key, texture);
            }
        }
        for &key in &self.keys {
            if self.textures.contains_key(&key) || self.pending.contains(&key) {
                continue;
            }
            // The one running and one queued tile wake us for the next request.
            if worker
                .requests
                .try_send(Request {
                    generation,
                    key,
                    settings: Arc::clone(settings),
                })
                .is_err()
            {
                break;
            }
            self.pending.push(key);
        }
    }

    pub(crate) fn get(&self, key: TileKey) -> Option<Arc<SceneTexture>> {
        self.textures.get(&key)?.clone()
    }

    pub(crate) fn status(&self) -> Option<&'static str> {
        if self.textures.len() < self.keys.len() {
            Some("Loading cached DSM tint")
        } else if self.textures.values().all(Option::is_none) {
            Some("No cached obstruction heights in view")
        } else {
            Some("DSM tint · blue 0 m to red 40+ m")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_cells_keep_alpha_and_corridors_use_straight_color() {
        let mut image = egui::ColorImage::filled([2, 1], egui::Color32::TRANSPARENT);
        assert!(texture(image.clone()).is_none());
        image.pixels[1] = egui::Color32::from_rgba_unmultiplied(255, 0, 0, 127);
        let tile = texture(image).unwrap();
        assert_eq!(tile.size, [2, 1]);
        assert_eq!(&*tile.rgba, &[0, 0, 0, 0, 255, 0, 0, 127]);
    }

    #[test]
    fn source_change_drops_old_pixels_and_cancels_sampling() {
        let key = TileKey {
            zoom: 14,
            x: 89,
            y: 90,
        };
        let mut tint = Tint::default();
        tint.pending.push(key);
        tint.textures.insert(
            key,
            texture(egui::ColorImage::filled([1, 1], egui::Color32::WHITE)),
        );
        let previous = tint.cancel.load(Ordering::Relaxed);
        tint.invalidate();
        assert!(tint.pending.is_empty() && tint.get(key).is_none());
        assert!(
            DsmTiles::render_tile(
                key.into(),
                1.0,
                DsmDrawMode::ClutterAbsolute,
                tint.cancel.clone(),
                previous,
                &PropagationSettings::default()
            )
            .is_none()
        );
    }
}
