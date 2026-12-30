//! Embedded networks and reproducible, synthetic offline tiles. These deliberately
//! use an isolated cache. Never write a generated tile into a provider cache.
use crate::{
    coverage_workspace::CoverageWorkspace,
    engine::{
        landcover::{LandCoverConfig, LandCoverManager},
        terrain::{TerrainManager, TerrainManagerConfig},
    },
    graph::routing::MeshNetwork,
    network_file,
};
use std::{path::Path, sync::Arc};
use tiff::encoder::{TiffEncoder, colortype};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scenario {
    Mountain,
    Urban,
    Coastal,
}

impl Scenario {
    pub const ALL: [Self; 3] = [Self::Mountain, Self::Urban, Self::Coastal];

    pub fn slug(self) -> &'static str {
        match self {
            Self::Mountain => "mountain",
            Self::Urban => "urban",
            Self::Coastal => "coastal",
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            Self::Mountain => "Mountain Mesh",
            Self::Urban => "Urban LoRa",
            Self::Coastal => "Coastal Backhaul",
        }
    }
    pub fn help(self) -> &'static str {
        match self {
            Self::Mountain => {
                "Trace shadows behind a forested ridge and compare relay sites on synthetic offline terrain."
            }
            Self::Urban => {
                "Compare rooftop coverage and plan two channel groups on a synthetic offline city grid."
            }
            Self::Coastal => {
                "Inspect water crossings and Fresnel clearance along a synthetic offline coastline."
            }
        }
    }
    fn network(self) -> Result<MeshNetwork, String> {
        let text = match self {
            Self::Mountain => include_str!("starter/mountain.json"),
            Self::Urban => include_str!("starter/urban.json"),
            Self::Coastal => include_str!("starter/coastal.json"),
        };
        let (mut mesh, _) = network_file::deserialize_network_state(text, true)?;
        mesh.config.coverage_workspace = Some(CoverageWorkspace {
            selected_nodes: vec![1],
            selection_order: vec![1],
            algorithm: crate::jobs::CoverageAlgorithm::RadialSweep,
            land_cover: LandCoverConfig {
                enabled: true,
                ..Default::default()
            },
            ..Default::default()
        });
        Ok(mesh)
    }

    // One degree centred on the project, using the same north-up indexing as
    // the cache decoder. Coordinates below are pixel offsets from the centre.
    fn sample(self, x: f32, y: f32) -> (f32, u8) {
        match self {
            Self::Mountain => {
                let ridge = (x + 0.4 * y - 4.).abs();
                let height =
                    180. + (145. - ridge * 23.).max(0.) + (85. - (x + 10.).abs() * 9.).max(0.);
                (
                    height,
                    if ridge < 2. {
                        31
                    } else if y > 8. {
                        11
                    } else {
                        41
                    },
                )
            }
            Self::Urban => {
                let class = if x == -6. {
                    11
                } else if (x as i32) % 4 == 0 || (y as i32) % 4 == 0 {
                    21
                } else {
                    24
                };
                (32. + (12. - (x - y).abs()).max(0.), class)
            }
            Self::Coastal => {
                let edge = 6. + y * 0.65 - x;
                if edge < 0. {
                    (0., 11)
                } else {
                    ((edge * 4.).min(55.), if edge < 2. { 31 } else { 52 })
                }
            }
        }
    }

    /// Write only below a newly allocated directory, even for a CLI caller.
    pub fn materialize(
        self,
        root: &Path,
        check: impl Fn() -> Result<(), String>,
    ) -> Result<Pack, String> {
        check()?;
        let mesh = self.network()?;
        const N: u32 = 1024;
        let mut hills = Vec::with_capacity((N * N) as usize);
        let mut classes = Vec::with_capacity(hills.capacity());
        for row in 0..N {
            check()?;
            for column in 0..N {
                let (height, class) = self.sample(column as f32 - 512., 512. - row as f32);
                hills.push(height);
                classes.push(class);
            }
        }
        let config = TerrainManagerConfig {
            enable_3dep: false,
            enable_3dep_s3_mirror: true,
            enable_glo30: false,
            enable_legacy_skadi_fallback: false,
            downloads_offline: true,
            ..Default::default()
        };
        let settings = serde_json::to_vec_pretty(&config).map_err(|e| e.to_string())?;
        let project = network_file::serialize_network_state(&mesh.to_state(), false)?;
        std::fs::create_dir(root)
            .map_err(|e| format!("Choose a new starter directory ({}): {e}", root.display()))?;
        let write = || -> Result<(), Box<dyn std::error::Error>> {
            std::fs::create_dir(root.join("3dep13"))?;
            std::fs::create_dir(root.join("landcover"))?;
            TiffEncoder::new(std::fs::File::create(
                root.join("3dep13/USGS_13_n44w079.tif"),
            )?)?
            .write_image::<colortype::Gray32Float>(N, N, &hills)?;
            check()?;
            TiffEncoder::new(std::fs::File::create(
                root.join("landcover/nlcd_n43_w079.tif"),
            )?)?
            .write_image::<colortype::Gray8>(N, N, &classes)?;
            std::fs::write(root.join("terrain_config.json"), settings)?;
            std::fs::write(root.join("network.ridgecast"), project)?;
            Ok(())
        };
        write().map_err(|e| format!("Could not stage {}: {e}", self.label()))?;
        check()?;
        let terrain = Arc::new(TerrainManager::with_config_prepared(
            Some(root.to_path_buf()),
            config,
        ));
        let land = Arc::new(LandCoverManager::new(Some(root.join("landcover"))));
        land.load_cached_tile_for_point(43.5, -78.5);
        Ok(Pack {
            mesh,
            terrain,
            land,
        })
    }
}

pub struct Pack {
    pub mesh: MeshNetwork,
    pub terrain: Arc<TerrainManager>,
    pub land: Arc<LandCoverManager>,
}
#[cfg(test)]
mod tests;
