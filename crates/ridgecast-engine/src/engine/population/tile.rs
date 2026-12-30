use super::PopulationManager;
use lru::LruCache;
use std::collections::HashMap;
use std::num::NonZeroUsize;
use std::sync::Arc;

/// A partially-decoded population raster for one country.
pub struct PopulationTile {
    pub id: String,
    pub iso3: String,
    pub min_lat: f64,
    pub max_lat: f64,
    pub min_lon: f64,
    pub max_lon: f64,
    pub width: u32,
    pub height: u32,

    // The raster is stored in TIFF chunks (strips or tiles) of this size; `chunks_across` is
    // chunks per row. Chunk index = chunk_y * chunks_across + chunk_x.
    chunk_width: u32,
    chunk_height: u32,
    chunks_across: u32,

    // Two locks rather than one: every query reads the cache, but only a miss
    // needs the decoder. Sharing a lock made a warm hit wait behind another
    // worker's file read and decode, which serialized the whole rayon pool on
    // the per-candidate queries the site finder issues.
    pub(super) decoder: std::sync::Mutex<tiff::decoder::Decoder<std::fs::File>>,
    cache: std::sync::Mutex<LruCache<u32, Arc<Vec<f32>>>>,
}

impl PopulationTile {
    pub fn contains(&self, lat: f64, lon: f64) -> bool {
        lat >= self.min_lat && lat <= self.max_lat && lon >= self.min_lon && lon <= self.max_lon
    }

    /// Worker-only sample from an already loaded raster. NoData, failed chunk
    /// decoding and coordinates outside its extent remain unavailable, while a
    /// genuine zero-population pixel returns Some(0). The value is people per km², from the
    /// pixel count and the pixel's approximate ground area (111,320 m per degree, with the
    /// longitude scale floored at cos 0.01 near the poles).
    pub fn population_density_at_point(&self, lat: f64, lon: f64) -> Option<f64> {
        if !lat.is_finite()
            || !lon.is_finite()
            || !self.contains(lat, lon)
            || self.width == 0
            || self.height == 0
        {
            return None;
        }
        let col = (((lon - self.min_lon) / (self.max_lon - self.min_lon) * f64::from(self.width))
            .floor() as u32)
            .min(self.width - 1);
        let row = (((self.max_lat - lat) / (self.max_lat - self.min_lat) * f64::from(self.height))
            .floor() as u32)
            .min(self.height - 1);
        let chunk_x = col / self.chunk_width;
        let chunk_y = row / self.chunk_height;
        let width = self
            .chunk_width
            .min(self.width - chunk_x * self.chunk_width);
        let index = ((row % self.chunk_height) * width + col % self.chunk_width) as usize;
        let chunk = self.chunk_data(chunk_y * self.chunks_across + chunk_x)?;
        let value = f64::from(*chunk.get(index)?);
        if !value.is_finite() || value < 0.0 {
            return None;
        }
        let area_km2 = (self.max_lat - self.min_lat) / f64::from(self.height)
            * 111_320.0
            * (self.max_lon - self.min_lon)
            / f64::from(self.width)
            * 111_320.0
            * lat.to_radians().cos().abs().max(0.01)
            / 1e6;
        (area_km2.is_finite() && area_km2 > 0.0).then_some(value / area_km2)
    }

    /// Returns one decoded chunk, reading the file only on a cache miss.
    ///
    /// Neither lock is ever held across the other's work except for the
    /// re-check that stops two workers decoding the same chunk. A read failure
    /// is deliberately not cached: caching it as an empty chunk would make
    /// every later query for it read as a silent zero instead of retrying.
    pub(super) fn chunk_data(&self, chunk_index: u32) -> Option<Arc<Vec<f32>>> {
        if let Some(cached) = self
            .cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&chunk_index)
        {
            return Some(cached.clone());
        }

        use tiff::decoder::DecodingResult;
        let mut decoder = self.decoder.lock().unwrap_or_else(|e| e.into_inner());
        // Double-checked locking: re-check the cache after acquiring decoder lock to avoid
        // redundant decoding if another thread populated the chunk while waiting.
        if let Some(cached) = self
            .cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&chunk_index)
        {
            return Some(cached.clone());
        }
        let data = match decoder.read_chunk(chunk_index) {
            Ok(DecodingResult::F32(v)) => v,
            Ok(DecodingResult::F16(v)) => v.into_iter().map(|x| x.to_f32()).collect(),
            Ok(DecodingResult::F64(v)) => v.into_iter().map(|x| x as f32).collect(),
            Ok(DecodingResult::U8(v)) => v.into_iter().map(|x| x as f32).collect(),
            Ok(DecodingResult::U16(v)) => v.into_iter().map(|x| x as f32).collect(),
            Ok(DecodingResult::U32(v)) => v.into_iter().map(|x| x as f32).collect(),
            Ok(DecodingResult::U64(v)) => v.into_iter().map(|x| x as f32).collect(),
            Ok(DecodingResult::I8(v)) => v.into_iter().map(|x| x as f32).collect(),
            Ok(DecodingResult::I16(v)) => v.into_iter().map(|x| x as f32).collect(),
            Ok(DecodingResult::I32(v)) => v.into_iter().map(|x| x as f32).collect(),
            Ok(DecodingResult::I64(v)) => v.into_iter().map(|x| x as f32).collect(),
            Err(e) => {
                eprintln!("[Population] Failed to read chunk {}: {}", chunk_index, e);
                return None;
            }
        };
        drop(decoder);

        let data = Arc::new(data);
        self.cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .put(chunk_index, data.clone());
        Some(data)
    }

    /// Calculate the sum of populations across all given hex-cell centers without resolution scaling.
    pub fn sum_centers(&self, centers: &[(f64, f64)]) -> f64 {
        self.sum_centers_scaled(centers, None)
    }

    /// Calculate the sum of populations across all given hex-cell centers.
    ///
    /// Centers are grouped by chunk so each chunk is decoded once. Centers outside the raster,
    /// NoData pixels and chunks that fail to read contribute nothing (no error is reported).
    ///
    /// When `hex_resolution_m` is provided, each sampled pixel is scaled by the
    /// ratio of the global map hex's ground area to the raster pixel area at that latitude,
    /// providing an accurate, resolution-invariant population estimate.
    pub fn sum_centers_scaled(&self, centers: &[(f64, f64)], hex_resolution_m: Option<f64>) -> f64 {
        let mut chunk_requests: HashMap<u32, Vec<(usize, f64)>> = HashMap::new();

        for &(lat, lon) in centers {
            let Some((chunk_index, local_idx)) = self.chunk_slot(lat, lon) else {
                continue;
            };

            let scale = if let Some(res) = hex_resolution_m {
                let pixel_area_m2 = self.pixel_area_m2(lat);
                // The global grid uses a fixed longitude scale at 45 degrees.
                // Its cells' ground area changes with latitude, just as the
                // raster pixels' area does; using nominal hex area biases totals.
                // 2.598... = 3*sqrt(3)/2, the area of a regular hexagon of unit side
                // (`res` is the hex side length).
                let hex_area_m2 = 2.598076211353316
                    * res.powi(2)
                    * crate::engine::site_finder::hex_ground_x_scale(lat);
                (hex_area_m2 / pixel_area_m2.max(1.0)).max(0.0)
            } else {
                1.0
            };

            chunk_requests
                .entry(chunk_index)
                .or_default()
                .push((local_idx, scale));
        }

        self.sum_chunk_requests(chunk_requests)
    }

    /// Fills unsampled centers from this raster, decoding each requested chunk once.
    pub(super) fn sample_hex_populations(
        &self,
        centers: &[(f64, f64)],
        hex_area_m2: f64,
        populations: &mut [Option<f64>],
    ) {
        let mut requests = HashMap::<u32, Vec<(usize, usize)>>::new();
        for (index, &(lat, lon)) in centers.iter().enumerate() {
            if populations[index].is_none()
                && let Some((chunk, local)) = self.chunk_slot(lat, lon)
            {
                requests.entry(chunk).or_default().push((index, local));
            }
        }
        for (chunk, indices) in requests {
            let Some(data) = self.chunk_data(chunk) else {
                continue;
            };
            for (index, local) in indices {
                let Some(&count) = data.get(local) else {
                    continue;
                };
                if count.is_finite() && count >= 0.0 {
                    let lat = centers[index].0;
                    let area = hex_area_m2 * crate::engine::site_finder::hex_ground_x_scale(lat);
                    populations[index] =
                        Some(f64::from(count) * area / self.pixel_area_m2(lat).max(1.0));
                }
            }
        }
    }

    /// Calculate the sum of populations across area-weighted geographic samples.
    ///
    /// Each sample is `(lat, lon, sample_area_m2)`. The sampled pixel value is
    /// converted to population density and multiplied by `sample_area_m2`.
    pub fn sum_area_weighted_samples(&self, samples: &[(f64, f64, f64)]) -> f64 {
        let mut chunk_requests: HashMap<u32, Vec<(usize, f64)>> = HashMap::new();

        for &(lat, lon, sample_area_m2) in samples {
            let Some((chunk_index, local_idx)) = self.chunk_slot(lat, lon) else {
                continue;
            };
            let scale = (sample_area_m2 / self.pixel_area_m2(lat).max(1.0)).max(0.0);
            chunk_requests
                .entry(chunk_index)
                .or_default()
                .push((local_idx, scale));
        }

        self.sum_chunk_requests(chunk_requests)
    }

    /// Ground area of one raster pixel at `lat`, in square meters.
    fn pixel_area_m2(&self, lat: f64) -> f64 {
        let deg_lat_step = (self.max_lat - self.min_lat) / self.height as f64;
        let deg_lon_step = (self.max_lon - self.min_lon) / self.width as f64;
        let pixel_h_m = deg_lat_step * 111_320.0;
        let pixel_w_m = deg_lon_step * 111_320.0 * lat.to_radians().cos().abs().max(0.01);
        pixel_h_m * pixel_w_m
    }

    /// The chunk and in-chunk index of the pixel holding `(lat, lon)`, or `None`
    /// outside the raster.
    fn chunk_slot(&self, lat: f64, lon: f64) -> Option<(u32, usize)> {
        if !self.contains(lat, lon) {
            return None;
        }

        let x_pct = (lon - self.min_lon) / (self.max_lon - self.min_lon);
        let y_pct = (self.max_lat - lat) / (self.max_lat - self.min_lat);

        let col = (x_pct * self.width as f64).floor() as u32;
        let row = (y_pct * self.height as f64).floor() as u32;

        let safe_col = col.min(self.width.saturating_sub(1));
        let safe_row = row.min(self.height.saturating_sub(1));

        let chunk_x = safe_col / self.chunk_width;
        let chunk_y = safe_row / self.chunk_height;
        let chunk_index = chunk_y * self.chunks_across + chunk_x;

        let local_col = safe_col % self.chunk_width;
        let local_row = safe_row % self.chunk_height;
        let data_width = self
            .chunk_width
            .min(self.width - chunk_x * self.chunk_width);
        let local_idx = (local_row * data_width + local_col) as usize;
        Some((chunk_index, local_idx))
    }

    /// Sums `value * scale` over grouped `(local index, scale)` requests, decoding
    /// each chunk once. NoData pixels and unreadable chunks contribute nothing.
    fn sum_chunk_requests(&self, chunk_requests: HashMap<u32, Vec<(usize, f64)>>) -> f64 {
        let mut total: f64 = 0.0;
        for (chunk_index, local_requests) in chunk_requests {
            let Some(chunk_data) = self.chunk_data(chunk_index) else {
                continue;
            };

            for (local_idx, scale) in local_requests {
                if local_idx < chunk_data.len() {
                    let value = chunk_data[local_idx];
                    if value.is_finite() && value >= 0.0 {
                        total += (value as f64) * scale;
                    }
                }
            }
        }
        total
    }

    /// Calculate population density in people per km² within a circular radius around a (lat, lon) point.
    ///
    /// Reads and sums all pixels whose centers fall within `radius_m`, then
    /// divides by the area those pixels actually cover — not by the area of the
    /// whole circle. The two differ whenever the circle runs off the raster or
    /// over NoData, which is the normal case at a border or a coast, and
    /// dividing by the full circle there would report a quiet site that is not
    /// quiet. `None` means no pixel carried a usable value, which is a
    /// different answer from a measured zero.
    ///
    /// Uses chunk caching so repeated queries in the same region do not re-read TIFF data.
    pub fn population_density_in_circle(&self, lat: f64, lon: f64, radius_m: f64) -> Option<f64> {
        self.population_density_in_circle_cancellable(lat, lon, radius_m, &|| false)
    }

    pub(super) fn population_density_in_circle_cancellable(
        &self,
        lat: f64,
        lon: f64,
        radius_m: f64,
        canceled: &dyn Fn() -> bool,
    ) -> Option<f64> {
        if !self.contains(lat, lon) || radius_m <= 0.0 {
            return None;
        }

        let m_per_deg_lat = 111_320.0;
        let m_per_deg_lon = 111_320.0 * lat.to_radians().cos().abs().max(0.01);

        let d_lat = radius_m / m_per_deg_lat;
        let d_lon = radius_m / m_per_deg_lon;

        let min_lat_query = (lat - d_lat).max(self.min_lat);
        let max_lat_query = (lat + d_lat).min(self.max_lat);
        let min_lon_query = (lon - d_lon).max(self.min_lon);
        let max_lon_query = (lon + d_lon).min(self.max_lon);

        if min_lat_query > max_lat_query || min_lon_query > max_lon_query {
            return None;
        }

        let x_pct_min = (min_lon_query - self.min_lon) / (self.max_lon - self.min_lon);
        let x_pct_max = (max_lon_query - self.min_lon) / (self.max_lon - self.min_lon);
        let y_pct_min = (self.max_lat - max_lat_query) / (self.max_lat - self.min_lat);
        let y_pct_max = (self.max_lat - min_lat_query) / (self.max_lat - self.min_lat);

        let col_start =
            ((x_pct_min * self.width as f64).floor() as i64).clamp(0, self.width as i64 - 1) as u32;
        let col_end =
            ((x_pct_max * self.width as f64).ceil() as i64).clamp(0, self.width as i64 - 1) as u32;
        let row_start = ((y_pct_min * self.height as f64).floor() as i64)
            .clamp(0, self.height as i64 - 1) as u32;
        let row_end = ((y_pct_max * self.height as f64).ceil() as i64)
            .clamp(0, self.height as i64 - 1) as u32;

        let r2 = radius_m * radius_m;
        let mut chunk_requests: HashMap<u32, Vec<usize>> = HashMap::new();

        for row in row_start..=row_end {
            if canceled() {
                return None;
            }
            let p_lat = self.max_lat
                - (row as f64 + 0.5) / self.height as f64 * (self.max_lat - self.min_lat);
            let d_north = (p_lat - lat) * m_per_deg_lat;
            let d_north2 = d_north * d_north;
            if d_north2 > r2 {
                continue;
            }

            let chunk_y = row / self.chunk_height;
            let local_row = row % self.chunk_height;

            for col in col_start..=col_end {
                if col.is_multiple_of(256) && canceled() {
                    return None;
                }
                let p_lon = self.min_lon
                    + (col as f64 + 0.5) / self.width as f64 * (self.max_lon - self.min_lon);
                let d_east = (p_lon - lon) * m_per_deg_lon;
                if d_north2 + d_east * d_east <= r2 {
                    let chunk_x = col / self.chunk_width;
                    let chunk_index = chunk_y * self.chunks_across + chunk_x;
                    let local_col = col % self.chunk_width;
                    let data_width = self
                        .chunk_width
                        .min(self.width - chunk_x * self.chunk_width);
                    let local_idx = (local_row * data_width + local_col) as usize;

                    chunk_requests
                        .entry(chunk_index)
                        .or_default()
                        .push(local_idx);
                }
            }
        }

        if chunk_requests.is_empty() {
            return None;
        }

        let mut total_pop: f64 = 0.0;
        let mut sampled_pixels: u64 = 0;

        for (chunk_index, local_idxs) in chunk_requests {
            if canceled() {
                return None;
            }
            let Some(chunk_data) = self.chunk_data(chunk_index) else {
                continue;
            };

            for (i, local_idx) in local_idxs.into_iter().enumerate() {
                if i.is_multiple_of(256) && canceled() {
                    return None;
                }
                if local_idx < chunk_data.len() {
                    let value = chunk_data[local_idx];
                    if value.is_finite() && value >= 0.0 {
                        total_pop += value as f64;
                        sampled_pixels += 1;
                    }
                }
            }
        }

        if sampled_pixels == 0 {
            return None;
        }

        let pixel_width_m = (self.max_lon - self.min_lon) / self.width as f64 * m_per_deg_lon;
        let pixel_height_m = (self.max_lat - self.min_lat) / self.height as f64 * m_per_deg_lat;
        let sampled_area_km2 = sampled_pixels as f64 * pixel_width_m * pixel_height_m / 1.0e6;
        if sampled_area_km2 <= 0.0 {
            return None;
        }

        Some((total_pop / sampled_area_km2).max(0.0))
    }
}

impl PopulationManager {
    /// Opens a WorldPop GeoTIFF as a `PopulationTile`. Reads only the header and georeference
    /// tags; pixel chunks are decoded lazily by queries. `None` (with a log line) for an
    /// unreadable file or missing/invalid georeferencing.
    pub(super) fn load_tile_from_disk(
        path: &std::path::Path,
        iso3: &str,
        tile_id: &str,
    ) -> Option<PopulationTile> {
        use tiff::decoder::Decoder;

        crate::engine::disk_cache::touch(path);

        let file = crate::offline_verification::open_source(path).ok()?;
        let decoder = match Decoder::new(file) {
            Ok(d) => d,
            Err(e) => {
                eprintln!(
                    "[Population] TIFF header parse failed for {:?}: {}",
                    path.file_name().unwrap_or_default(),
                    e
                );
                return None;
            }
        };

        let mut limits = tiff::decoder::Limits::default();
        // WorldPop country rasters can be very large (USA ~900 MB decoded).
        limits.decoding_buffer_size = 4 * 1024 * 1024 * 1024;
        limits.intermediate_buffer_size = 4 * 1024 * 1024 * 1024;
        let mut decoder = decoder.with_limits(limits);

        let (width, height) = match decoder.dimensions() {
            Ok(d) => d,
            Err(e) => {
                eprintln!("[Population] Failed to read dimensions: {}", e);
                return None;
            }
        };

        // Read georeferencing from the TIFF tags.
        let scale = decoder
            .get_tag_f64_vec(tiff::tags::Tag::ModelPixelScaleTag)
            .ok();
        let tiepoint = decoder
            .get_tag_f64_vec(tiff::tags::Tag::ModelTiepointTag)
            .ok();

        let (min_lon, max_lat, max_lon, min_lat) =
            if let (Some(scale), Some(tie)) = (scale, tiepoint) {
                if scale.len() >= 2 && tie.len() >= 6 && scale[0] > 0.0 && scale[1] > 0.0 {
                    let west = tie[3] - tie[0] * scale[0];
                    let north = tie[4] + tie[1] * scale[1];
                    let east = west + scale[0] * width as f64;
                    let south = north - scale[1] * height as f64;
                    (west, north, east, south)
                } else {
                    eprintln!("[Population] Invalid georeference tags; skipping.");
                    return None;
                }
            } else {
                eprintln!("[Population] Missing georeference tags; skipping.");
                return None;
            };
        eprintln!(
            "[Population] Initializing tiled decoder for {} ({}x{}, {:.4}°–{:.4}°N, {:.4}°–{:.4}°E)...",
            tile_id, width, height, min_lat, max_lat, min_lon, max_lon
        );

        let (chunk_width, chunk_height) = decoder.chunk_dimensions();

        if width == 0
            || height == 0
            || chunk_width == 0
            || chunk_height == 0
            || ![min_lat, max_lat, min_lon, max_lon]
                .into_iter()
                .all(f64::is_finite)
            || min_lat >= max_lat
            || min_lon >= max_lon
        {
            return None;
        }
        let chunks_across = width.div_ceil(chunk_width);
        chunks_across.checked_mul(height.div_ceil(chunk_height))?;

        Some(PopulationTile {
            id: tile_id.to_string(),
            iso3: iso3.to_ascii_uppercase(),
            min_lat,
            max_lat,
            min_lon,
            max_lon,
            width,
            height,
            chunk_width,
            chunk_height,
            chunks_across,
            decoder: std::sync::Mutex::new(decoder),
            // 32 decoded chunks stay in memory per tile.
            cache: std::sync::Mutex::new(LruCache::new(NonZeroUsize::new(32).unwrap())),
        })
    }
}
