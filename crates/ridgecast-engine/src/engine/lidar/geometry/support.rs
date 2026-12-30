//! Fixed-width evidence aligned with the normalized obstruction raster.

use super::{SurfaceError, SurfaceErrorCode, SurfaceResult};
use std::io::{BufRead, Read};
use std::path::Path;

/// How the retained DTM value was obtained, independently of its elevation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
#[repr(u8)]
pub enum GroundMethod {
    Missing = 0,
    ClassifiedObserved = 1,
    ClassifiedFocal = 2,
    ClassifiedBracketed = 3,
    MinimumReturnObserved = 4,
    MinimumReturnFocal = 5,
    MinimumReturnBracketed = 6,
    UnknownLegacy = 7,
}

/// A direct top-of-surface return differs from a locally filled DSM value.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
#[repr(u8)]
pub enum SurfaceMethod {
    Missing = 0,
    Observed = 1,
    Focal = 2,
}

/// Eight bytes of provenance, not a statistical confidence score.
///
/// Direct return counts saturate at 255 (meaning 255 or more). Inferred cells
/// retain zero direct counts. Distances conservatively bound contributing
/// original cell-center distances, in decimeters rounded upward; they do not
/// describe laser ranging accuracy. The all-ones distance is unknown/missing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct CellSupport {
    /// Bits 0-2 `GroundMethod`, bits 3-4 `SurfaceMethod`, bit 5 `FAILED_SOURCE`, bit 6
    /// `FAILED_DONOR`, bit 7 reserved (must be zero).
    methods: u8,
    pub surface_returns: u8,
    pub ground_returns: u8,
    /// Immediate ground donor cells, not independent pulses or unique sources.
    pub ground_donor_cells: u8,
    ground_distance_dm: u16,
    surface_distance_dm: u16,
}

const _: () = assert!(std::mem::size_of::<CellSupport>() == CellSupport::ENCODED_BYTES);

impl Default for CellSupport {
    fn default() -> Self {
        Self {
            methods: 0,
            surface_returns: 0,
            ground_returns: 0,
            ground_donor_cells: 0,
            ground_distance_dm: u16::MAX,
            surface_distance_dm: u16::MAX,
        }
    }
}

impl CellSupport {
    pub const ENCODED_BYTES: usize = 8;
    /// Target overlaps an unresolved failed source node from this acquisition.
    pub const FAILED_SOURCE: u8 = 1 << 5;
    /// A contributing inferred donor depends on an unresolved failed source.
    pub const FAILED_DONOR: u8 = 1 << 6;

    pub fn ground_method(self) -> GroundMethod {
        match self.methods & 7 {
            0 => GroundMethod::Missing,
            1 => GroundMethod::ClassifiedObserved,
            2 => GroundMethod::ClassifiedFocal,
            3 => GroundMethod::ClassifiedBracketed,
            4 => GroundMethod::MinimumReturnObserved,
            5 => GroundMethod::MinimumReturnFocal,
            6 => GroundMethod::MinimumReturnBracketed,
            _ => GroundMethod::UnknownLegacy,
        }
    }

    pub fn surface_method(self) -> SurfaceMethod {
        match (self.methods >> 3) & 3 {
            1 => SurfaceMethod::Observed,
            2 => SurfaceMethod::Focal,
            _ => SurfaceMethod::Missing,
        }
    }

    /// Upper bound on distance from this cell to the original ground returns, in meters; `None`
    /// when missing or unknown.
    pub fn ground_distance_m(self) -> Option<f64> {
        (self.ground_distance_dm != u16::MAX).then_some(f64::from(self.ground_distance_dm) / 10.0)
    }

    /// Same as `ground_distance_m`, for the top-of-surface value.
    pub fn surface_distance_m(self) -> Option<f64> {
        (self.surface_distance_dm != u16::MAX).then_some(f64::from(self.surface_distance_dm) / 10.0)
    }

    pub fn failure_flags(self) -> u8 {
        self.methods & (Self::FAILED_SOURCE | Self::FAILED_DONOR)
    }

    pub fn mark_failed_source(&mut self) {
        self.methods |= Self::FAILED_SOURCE;
    }

    pub(crate) fn observe_surface(&mut self) {
        self.methods = (self.methods & !24) | ((SurfaceMethod::Observed as u8) << 3);
        self.surface_returns = self.surface_returns.saturating_add(1);
        self.surface_distance_dm = 0;
    }

    pub(crate) fn observe_ground(&mut self, classified: bool) {
        let method = if classified {
            GroundMethod::ClassifiedObserved
        } else {
            GroundMethod::MinimumReturnObserved
        };
        self.methods = (self.methods & !7) | method as u8;
        self.ground_returns = self.ground_returns.saturating_add(1);
        self.ground_donor_cells = 1;
        self.ground_distance_dm = 0;
    }

    /// Acquisition-wide classification discovery invalidates only ground
    /// candidates; neither surviving DSM evidence nor failure flags disappear.
    pub(crate) fn clear_ground(&mut self) {
        self.methods &= !7;
        self.ground_returns = 0;
        self.ground_donor_cells = 0;
        self.ground_distance_dm = u16::MAX;
    }

    /// Stable bytes for sidecars and immutable content identities.
    pub fn to_bytes(self) -> [u8; Self::ENCODED_BYTES] {
        let ground = self.ground_distance_dm.to_le_bytes();
        let surface = self.surface_distance_dm.to_le_bytes();
        [
            self.methods,
            self.surface_returns,
            self.ground_returns,
            self.ground_donor_cells,
            ground[0],
            ground[1],
            surface[0],
            surface[1],
        ]
    }

    /// Decodes a stored record, rejecting reserved bits and self-contradictory evidence so
    /// corrupt or authored files cannot claim stronger support than they show.
    fn from_bytes(bytes: [u8; Self::ENCODED_BYTES]) -> SurfaceResult<Self> {
        if bytes[0] & 128 != 0 || (bytes[0] >> 3) & 3 == 3 {
            return Err(invalid("unsupported LiDAR support method or flag"));
        }
        let cell = Self {
            methods: bytes[0],
            surface_returns: bytes[1],
            ground_returns: bytes[2],
            ground_donor_cells: bytes[3],
            ground_distance_dm: u16::from_le_bytes([bytes[4], bytes[5]]),
            surface_distance_dm: u16::from_le_bytes([bytes[6], bytes[7]]),
        };
        if !cell.consistent() {
            return Err(invalid("inconsistent LiDAR support evidence"));
        }
        Ok(cell)
    }

    /// Whether counts and distances agree with the method tags: observed cells have returns and
    /// distance zero, inferred cells have no direct returns and a nonzero distance, missing
    /// cells have neither.
    fn consistent(self) -> bool {
        let surface = match self.surface_method() {
            SurfaceMethod::Missing => {
                self.surface_returns == 0 && self.surface_distance_dm == u16::MAX
            }
            SurfaceMethod::Observed => self.surface_returns > 0 && self.surface_distance_dm == 0,
            SurfaceMethod::Focal => self.surface_returns == 0 && self.surface_distance_dm > 0,
        };
        let ground = match self.ground_method() {
            GroundMethod::Missing => {
                self.ground_returns == 0
                    && self.ground_donor_cells == 0
                    && self.ground_distance_dm == u16::MAX
            }
            GroundMethod::ClassifiedObserved | GroundMethod::MinimumReturnObserved => {
                self.ground_returns > 0
                    && self.ground_returns <= self.surface_returns
                    && self.surface_method() == SurfaceMethod::Observed
                    && self.ground_distance_dm == 0
                    && self.ground_donor_cells == 1
            }
            GroundMethod::UnknownLegacy => {
                self.ground_returns == 0
                    && if self.ground_donor_cells == 0 {
                        self.ground_distance_dm == u16::MAX
                    } else {
                        self.ground_distance_dm > 0
                    }
            }
            _ => {
                self.ground_returns == 0
                    && self.ground_donor_cells > 0
                    && self.ground_distance_dm > 0
            }
        };
        surface && ground && self.methods & 128 == 0 && (self.methods >> 3) & 3 != 3
    }
}

/// Four-byte scratch record; direction/focal arithmetic stays in the raster.
/// Methods summarize donor roots, not an invented independent sample count.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct SupportAccumulator {
    distance_dm: u16,
    donors: u8,
    methods: u8,
}

impl SupportAccumulator {
    /// Adds one donor. The accumulated distance is the largest donor bound plus `distance_m`
    /// (donor to target), in decimeters rounded up; unknown or out-of-range becomes unknown.
    /// `methods` bits 1/2/4 record classified / minimum-return / other ground donors seen.
    pub(crate) fn include(&mut self, donor: CellSupport, is_ground: bool, distance_m: f64) {
        self.donors = self.donors.saturating_add(1);
        let distance = if is_ground {
            donor.ground_distance_m()
        } else {
            donor.surface_distance_m()
        };
        let bound = distance.map(|value| ((value + distance_m) * 10.0).ceil());
        let quantized = match bound {
            Some(value) if value.is_finite() && (0.0..f64::from(u16::MAX)).contains(&value) => {
                value as u16
            }
            _ => u16::MAX,
        };
        self.distance_dm = self.distance_dm.max(quantized);
        self.methods |= match donor.ground_method() {
            GroundMethod::ClassifiedObserved
            | GroundMethod::ClassifiedFocal
            | GroundMethod::ClassifiedBracketed => 1,
            GroundMethod::MinimumReturnObserved
            | GroundMethod::MinimumReturnFocal
            | GroundMethod::MinimumReturnBracketed => 2,
            _ => 4,
        };
        if donor.failure_flags() != 0 {
            self.methods |= CellSupport::FAILED_DONOR;
        }
    }

    /// Writes the accumulated donors into `target`'s ground (or surface) evidence. A mix of
    /// donor kinds degrades ground to `UnknownLegacy` rather than overstating provenance.
    pub(crate) fn apply(self, target: &mut CellSupport, is_ground: bool, bracketed: bool) {
        target.methods |= self.methods & CellSupport::FAILED_DONOR;
        if is_ground {
            let method = match (self.methods & 7, bracketed) {
                (1, false) => GroundMethod::ClassifiedFocal,
                (1, true) => GroundMethod::ClassifiedBracketed,
                (2, false) => GroundMethod::MinimumReturnFocal,
                (2, true) => GroundMethod::MinimumReturnBracketed,
                _ => GroundMethod::UnknownLegacy,
            };
            target.methods = (target.methods & !7) | method as u8;
            target.ground_donor_cells = self.donors;
            target.ground_distance_dm = self.distance_dm;
        } else {
            target.methods = (target.methods & !24) | ((SurfaceMethod::Focal as u8) << 3);
            target.surface_distance_dm = self.distance_dm;
        }
    }
}

/// Cell-center georeferencing matches `ObstructionRaster`, at full resolution.
#[derive(Clone, Debug, PartialEq)]
pub struct SupportRaster {
    pub width: usize,
    pub height: usize,
    pub origin_x: f64,
    pub origin_y: f64,
    pub resolution_m: f64,
    pub cells: Vec<CellSupport>,
}

impl SupportRaster {
    /// Allocates an all-missing grid. Errs on empty or overflowing dimensions, a non-finite
    /// origin, a non-positive resolution, or allocation failure.
    pub fn try_new(
        width: usize,
        height: usize,
        origin_x: f64,
        origin_y: f64,
        resolution_m: f64,
    ) -> SurfaceResult<Self> {
        let count = width.checked_mul(height).ok_or_else(|| {
            SurfaceError::new(
                SurfaceErrorCode::SurfaceTooLarge,
                "LiDAR support dimensions overflowed",
            )
        })?;
        if count == 0
            || !origin_x.is_finite()
            || !origin_y.is_finite()
            || !resolution_m.is_finite()
            || resolution_m <= 0.0
        {
            return Err(SurfaceError::new(
                SurfaceErrorCode::SurfaceIncomplete,
                "invalid LiDAR support grid",
            ));
        }
        let mut cells = Vec::new();
        cells.try_reserve_exact(count).map_err(|error| {
            SurfaceError::new(
                SurfaceErrorCode::SurfaceTooLarge,
                format!("could not allocate LiDAR support: {error}"),
            )
        })?;
        cells.resize(count, CellSupport::default());
        Ok(Self {
            width,
            height,
            origin_x,
            origin_y,
            resolution_m,
            cells,
        })
    }

    /// Cell at `(col, row)`, or `None` outside the grid.
    pub fn get(&self, col: usize, row: usize) -> Option<CellSupport> {
        if col >= self.width || row >= self.height {
            return None;
        }
        self.cells.get(row * self.width + col).copied()
    }
}

const SUPPORT_MAGIC: &[u8; 8] = b"RCSUPP01";
/// Magic, width and height (u64 LE), then origin x, origin y and resolution (f64 LE).
pub const SUPPORT_HEADER_BYTES: usize = 48;

fn invalid(message: impl AsRef<str>) -> SurfaceError {
    SurfaceError::new(SurfaceErrorCode::SurfaceIncomplete, message)
}

fn io_error(error: std::io::Error) -> SurfaceError {
    invalid(format!("could not read/write LiDAR support: {error}"))
}

fn payload_len(width: usize, height: usize) -> SurfaceResult<usize> {
    width
        .checked_mul(height)
        .and_then(|count| count.checked_mul(CellSupport::ENCODED_BYTES))
        .and_then(|bytes| bytes.checked_add(SUPPORT_HEADER_BYTES))
        .ok_or_else(|| {
            SurfaceError::new(
                SurfaceErrorCode::SurfaceTooLarge,
                "LiDAR support size overflowed",
            )
        })
}

/// Required sidecar, compressed with the same lossless envelope as other
/// prepared planes. Called on the preparation worker before directory publish.
/// Refuses to write a raster with an invalid grid or inconsistent cell evidence.
pub fn write_support_raster(path: &Path, raster: &SupportRaster) -> SurfaceResult<()> {
    let len = payload_len(raster.width, raster.height)?;
    if raster.width == 0
        || raster.height == 0
        || raster.cells.len() != (len - SUPPORT_HEADER_BYTES) / CellSupport::ENCODED_BYTES
        || !raster.origin_x.is_finite()
        || !raster.origin_y.is_finite()
        || !raster.resolution_m.is_finite()
        || raster.resolution_m <= 0.0
    {
        return Err(invalid("invalid LiDAR support grid"));
    }
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(len).map_err(|error| {
        SurfaceError::new(
            SurfaceErrorCode::SurfaceTooLarge,
            format!("could not encode LiDAR support: {error}"),
        )
    })?;
    bytes.extend_from_slice(SUPPORT_MAGIC);
    bytes.extend_from_slice(&(raster.width as u64).to_le_bytes());
    bytes.extend_from_slice(&(raster.height as u64).to_le_bytes());
    for value in [raster.origin_x, raster.origin_y, raster.resolution_m] {
        bytes.extend_from_slice(&value.to_le_bytes());
    }
    for cell in &raster.cells {
        if !cell.consistent() {
            return Err(invalid("inconsistent LiDAR support evidence"));
        }
        bytes.extend_from_slice(&cell.to_bytes());
    }
    super::super::surface::encoding::write_blob(path, &bytes)?;
    Ok(())
}

/// Reads at most the paired raster's exact payload size plus one byte. This
/// prevents a malformed compressed sidecar from allocating its advertised size.
fn read_bounded(mut reader: impl Read, limit: usize) -> SurfaceResult<Vec<u8>> {
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(limit).map_err(|error| {
        SurfaceError::new(
            SurfaceErrorCode::SurfaceTooLarge,
            format!("could not decode LiDAR support: {error}"),
        )
    })?;
    let mut chunk = [0u8; 8192];
    loop {
        let available = chunk
            .len()
            .min(limit.saturating_sub(bytes.len()).saturating_add(1));
        let count = reader.read(&mut chunk[..available]).map_err(io_error)?;
        if count == 0 {
            return Ok(bytes);
        }
        if count > limit.saturating_sub(bytes.len()) {
            return Err(invalid("oversized LiDAR support payload"));
        }
        bytes.extend_from_slice(&chunk[..count]);
    }
}

/// Validates support against its paired obstruction grid rather than trusting
/// downloaded/authored dimensions. Supports plain and blob-compressed sidecars.
pub fn read_support_raster(
    path: &Path,
    obstruction: &super::ObstructionRaster,
) -> SurfaceResult<SupportRaster> {
    let expected = payload_len(obstruction.width, obstruction.height)?;
    super::super::surface::memory::admit_bytes(
        (expected as u64)
            .saturating_mul(2)
            .saturating_add(128 * 1024 * 1024),
    )?;
    if obstruction.width == 0
        || obstruction.height == 0
        || obstruction.levels.len()
            != (expected - SUPPORT_HEADER_BYTES) / CellSupport::ENCODED_BYTES
        || !obstruction.origin_x.is_finite()
        || !obstruction.origin_y.is_finite()
        || !obstruction.resolution_m.is_finite()
        || obstruction.resolution_m <= 0.0
    {
        return Err(invalid("invalid paired obstruction grid"));
    }
    // Admission reserves twice the payload plus 128 MiB of decoder slack before any allocation.
    let file = crate::offline_verification::open_source(path).map_err(io_error)?;
    if file.metadata().map_err(io_error)?.len() > expected as u64 {
        return Err(invalid("oversized LiDAR support file"));
    }
    let mut reader = std::io::BufReader::new(file);
    let compressed =
        crate::engine::terrain::blob::is_compressed(reader.fill_buf().map_err(io_error)?);
    let bytes = if compressed {
        let mut decoder = zstd::stream::read::Decoder::new(reader).map_err(io_error)?;
        // Finite back-reference allocation even for an authored frame header.
        // The blob writer's level-9 frames fit comfortably within this bound.
        decoder.window_log_max(27).map_err(io_error)?;
        read_bounded(decoder, expected)?
    } else {
        read_bounded(reader, expected)?
    };
    if bytes.len() != expected {
        return Err(invalid("truncated LiDAR support payload"));
    }
    // The blob envelope shuffles four-byte groups. Address those lanes directly
    // instead of allocating a second full-size unshuffle buffer.
    let byte = |index: usize| {
        if compressed {
            bytes[(index % 4) * (bytes.len() / 4) + index / 4]
        } else {
            bytes[index]
        }
    };
    let word = |start: usize| std::array::from_fn::<u8, 8, _>(|offset| byte(start + offset));
    if word(0) != *SUPPORT_MAGIC
        || u64::from_le_bytes(word(8)) != obstruction.width as u64
        || u64::from_le_bytes(word(16)) != obstruction.height as u64
        || f64::from_le_bytes(word(24)) != obstruction.origin_x
        || f64::from_le_bytes(word(32)) != obstruction.origin_y
        || f64::from_le_bytes(word(40)) != obstruction.resolution_m
    {
        return Err(invalid("LiDAR support version or alignment mismatch"));
    }
    let mut raster = SupportRaster::try_new(
        obstruction.width,
        obstruction.height,
        obstruction.origin_x,
        obstruction.origin_y,
        obstruction.resolution_m,
    )?;
    for (index, cell) in raster.cells.iter_mut().enumerate() {
        *cell = CellSupport::from_bytes(word(
            SUPPORT_HEADER_BYTES + index * CellSupport::ENCODED_BYTES,
        ))?;
    }
    Ok(raster)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reference(width: usize) -> super::super::ObstructionRaster {
        super::super::ObstructionRaster {
            width,
            height: 1,
            origin_x: 10.5,
            origin_y: 20.5,
            resolution_m: 1.0,
            levels: vec![0; width],
        }
    }

    /// Independent version-one bytes, including every defined ground method.
    fn fixture() -> Vec<u8> {
        let mut bytes = b"RCSUPP01".to_vec();
        bytes.extend_from_slice(&8_u64.to_le_bytes());
        bytes.extend_from_slice(&1_u64.to_le_bytes());
        for value in [10.5_f64, 20.5, 1.0] {
            bytes.extend_from_slice(&value.to_le_bytes());
        }
        for cell in [
            [9, 2, 1, 1, 0, 0, 0, 0],
            [18, 0, 0, 8, 123, 0, 15, 0],
            [11, 1, 0, 4, 250, 0, 0, 0],
            [12, 1, 1, 1, 0, 0, 0, 0],
            [21, 0, 0, 2, 45, 0, 14, 0],
            [14, 1, 0, 2, 200, 0, 0, 0],
            [0, 0, 0, 0, 255, 255, 255, 255],
            [15, 1, 0, 0, 255, 255, 0, 0],
        ] {
            bytes.extend_from_slice(&cell);
        }
        bytes
    }

    #[test]
    fn support_sidecar_reads_independent_plain_and_compressed_evidence_and_rewrites_it() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("fixture.sup");
        let bytes = fixture();
        for compressed in [false, true] {
            if compressed {
                crate::engine::terrain::blob::write(&path, &bytes).unwrap();
                assert!(crate::engine::terrain::blob::is_compressed(
                    &std::fs::read(&path).unwrap()
                ));
            } else {
                std::fs::write(&path, &bytes).unwrap();
            }
            let raster = read_support_raster(&path, &reference(8)).unwrap();
            assert_eq!(
                raster.cells[0].ground_method(),
                GroundMethod::ClassifiedObserved
            );
            assert_eq!(raster.cells[0].surface_returns, 2);
            assert_eq!(raster.cells[1].ground_distance_m(), Some(12.3));
            assert_eq!(
                raster.cells[2].ground_method(),
                GroundMethod::ClassifiedBracketed
            );
            assert_eq!(
                raster.cells[3].ground_method(),
                GroundMethod::MinimumReturnObserved
            );
            assert_eq!(
                raster.cells[4].ground_method(),
                GroundMethod::MinimumReturnFocal
            );
            assert_eq!(
                raster.cells[5].ground_method(),
                GroundMethod::MinimumReturnBracketed
            );
            assert_eq!(raster.cells[6], CellSupport::default());
            assert_eq!(raster.cells[7].ground_method(), GroundMethod::UnknownLegacy);
            let output = directory.path().join("written.sup");
            write_support_raster(&output, &raster).unwrap();
            assert_eq!(crate::engine::terrain::blob::read(&output).unwrap(), bytes);
            assert_eq!(read_support_raster(&output, &reference(8)).unwrap(), raster);
        }
    }

    #[test]
    fn support_sidecar_rejects_observational_claims_inconsistent_with_evidence() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("corrupt.sup");
        // Each mutation would otherwise turn ambiguous/corrupt metadata into a
        // stronger RF claim, or make absent support look genuinely observed.
        for (offset, value) in [
            (48, 9 | 128), // reserved flag
            (48, 1 | 24),  // undefined DSM method
            (49, 0),       // observed DSM without returns
            (50, 0),       // observed ground without returns
            (50, 3),       // ground counts exceed all accepted returns
            (51, 2),       // observed ground claims multiple donor cells
            (52, 1),       // observed ground with nonzero distance
            (54, 1),       // observed DSM with nonzero distance
            (57, 1),       // inferred DSM claims a direct return
            (58, 1),       // inferred ground claims a direct return
            (59, 0),       // inferred ground without donor cells
            (60, 0),       // inferred ground claims distance zero
            (98, 1),       // missing ground claims a direct return
            (100, 0),      // missing ground claims finite support
        ] {
            let mut bytes = fixture();
            bytes[offset] = value;
            std::fs::write(&path, bytes).unwrap();
            assert!(
                read_support_raster(&path, &reference(8)).is_err(),
                "mutation at {offset}"
            );
        }
    }

    #[test]
    fn support_one_cell_fractional_grid_round_trips_with_bounded_stored_size() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("tiny.sup");
        let mut obstruction = reference(1);
        obstruction.origin_x = 10.123_456_789_012_3;
        obstruction.origin_y = -22.987_654_321_098_7;
        obstruction.resolution_m = 0.765_432_101_234_5;
        let mut raster = SupportRaster::try_new(
            1,
            1,
            obstruction.origin_x,
            obstruction.origin_y,
            obstruction.resolution_m,
        )
        .unwrap();
        raster.cells[0] = CellSupport::from_bytes([9, 251, 117, 1, 0, 0, 0, 0]).unwrap();
        write_support_raster(&path, &raster).unwrap();
        // Blob compression must never grow a tiny high-entropy payload beyond
        // the reader's legitimate raw-size ceiling (48-byte header + one cell).
        assert!(std::fs::metadata(&path).unwrap().len() <= 56);
        assert_eq!(read_support_raster(&path, &obstruction).unwrap(), raster);
    }

    #[test]
    fn support_sidecar_rejects_alignment_version_truncation_and_excess_decoded_bytes() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("invalid.sup");
        for offset in [0, 8, 16, 24, 32, 40] {
            let mut bytes = fixture();
            bytes[offset] ^= 1;
            std::fs::write(&path, bytes).unwrap();
            assert!(
                read_support_raster(&path, &reference(8)).is_err(),
                "header offset {offset}"
            );
        }
        let bytes = fixture();
        for len in [0, 4, 47, bytes.len() - 1] {
            std::fs::write(&path, &bytes[..len]).unwrap();
            assert!(read_support_raster(&path, &reference(8)).is_err());
        }
        let mut oversized = bytes;
        oversized.resize(64 * 1024, 0);
        crate::engine::terrain::blob::write(&path, &oversized).unwrap();
        assert!(read_support_raster(&path, &reference(8)).is_err());
    }
}
