//! Borrowed rendering layers preserve provider priority without copying pixels.
use super::coverage_geometry::bounds_for_rasters;
use super::overlay::{GeoBounds, PreparedOverlay, SurfaceProduct};
use crate::engine::propagation::GroundPolicy;

/// One commit unit in the map compositor. Automatic products must commit their
/// broad samples and thin splats before a lower-priority provider contributes.
#[derive(Clone, Copy)]
pub struct DisplayLayer<'a> {
    surface: &'a PreparedOverlay,
    product: Option<SurfaceProduct>,
}

impl PreparedOverlay {
    pub(super) fn earlier_display_sample(&self, product: SurfaceProduct, x: f64, y: f64) -> bool {
        let mut location = None;
        self.source_order
            .iter()
            .take_while(|&&earlier| earlier != product)
            .any(|&earlier| match earlier {
                SurfaceProduct::Native(index) => {
                    self.obstruction.get(index).is_some_and(|obstruction| {
                        obstruction
                            .cell_at(x, y)
                            .and_then(|(c, r)| obstruction.get(c, r))
                            .is_some()
                            && self.ground.get(index).is_some_and(|ground| {
                                ground
                                    .cell_at(x, y)
                                    .and_then(|(c, r)| ground.get(c, r))
                                    .is_some()
                            })
                    })
                }
                SurfaceProduct::Supplied(index) => {
                    self.local_surfaces.get(index).is_some_and(|surface| {
                        let (lat, lon) = *location.get_or_insert_with(|| self.frame.inverse(x, y));
                        surface.height.nearest(lat, lon).is_some()
                            && surface
                                .ground
                                .as_ref()
                                .is_some_and(|ground| ground.nearest(lat, lon).is_some())
                    })
                }
            })
    }

    pub fn display_layers(&self) -> Vec<DisplayLayer<'_>> {
        let mut layers = Vec::new();
        collect_layers(self, &mut layers);
        layers
    }

    fn has_ordered_display(&self) -> bool {
        !self.source_order.is_empty()
            || self
                .public_fallback
                .as_ref()
                .is_some_and(|s| s.has_ordered_display())
    }
}

fn collect_layers<'a>(surface: &'a PreparedOverlay, layers: &mut Vec<DisplayLayer<'a>>) {
    if !surface.source_order.is_empty() {
        layers.extend(surface.source_order.iter().map(|&product| DisplayLayer {
            surface,
            product: Some(product),
        }));
    } else if let Some(fallback) = &surface.public_fallback
        && fallback.has_ordered_display()
    {
        // Registered local inputs keep their existing override precedence.
        layers.extend((0..surface.local_surfaces.len()).map(|i| DisplayLayer {
            surface,
            product: Some(SurfaceProduct::Supplied(i)),
        }));
        collect_layers(fallback, layers);
        layers.extend((0..surface.obstruction.len()).map(|i| DisplayLayer {
            surface,
            product: Some(SurfaceProduct::Native(i)),
        }));
    } else {
        // Preserve the existing aggregate rendering path for legacy products.
        layers.push(DisplayLayer {
            surface,
            product: None,
        });
    }
}

impl DisplayLayer<'_> {
    pub fn bounds(self) -> GeoBounds {
        match self.product {
            Some(SurfaceProduct::Supplied(index)) => {
                self.surface.local_surfaces.get(index).map(|local| {
                    let b = local.height.source.bounds;
                    GeoBounds {
                        west: b.west,
                        east: b.east,
                        south: b.south,
                        north: b.north,
                    }
                })
            }
            Some(SurfaceProduct::Native(index)) => {
                self.surface.obstruction.get(index).and_then(|raster| {
                    bounds_for_rasters(std::slice::from_ref(raster), &self.surface.frame)
                })
            }
            None => None,
        }
        .unwrap_or(self.surface.bounds)
    }

    pub fn has_local_surfaces(self) -> bool {
        match self.product {
            Some(SurfaceProduct::Supplied(_)) => true,
            Some(SurfaceProduct::Native(_)) => false,
            None => self.surface.has_local_surfaces(),
        }
    }

    pub fn local_dsm_and_clutter_m(self, lat: f64, lon: f64) -> Option<(f64, Option<f64>)> {
        match self.product {
            Some(product @ SurfaceProduct::Supplied(_)) => self.sample(product, lat, lon),
            Some(SurfaceProduct::Native(_)) => None,
            None => self.surface.local_dsm_and_clutter_m(lat, lon),
        }
    }

    pub fn broad_native_surface_if_needed(self, pixel_m: f64) -> Option<Self> {
        match self.product {
            Some(SurfaceProduct::Native(index)) => self
                .surface
                .obstruction
                .get(index)
                .filter(|raster| !PreparedOverlay::raster_uses_thin_splat(raster, pixel_m))
                .map(|_| self),
            Some(SurfaceProduct::Supplied(_)) => None,
            None => self
                .surface
                .broad_native_surface_if_needed(pixel_m)
                .map(|surface| Self {
                    surface,
                    product: None,
                }),
        }
    }

    pub fn broad_native_dsm_and_clutter_m(
        self,
        lat: f64,
        lon: f64,
        pixel_m: f64,
    ) -> Option<(f64, Option<f64>)> {
        match self.product {
            Some(product @ SurfaceProduct::Native(_)) => self.sample(product, lat, lon),
            Some(SurfaceProduct::Supplied(_)) => None,
            None => self
                .surface
                .broad_native_dsm_and_clutter_m(lat, lon, pixel_m),
        }
    }

    pub fn visit_thin_raster_bins(
        self,
        bounds: GeoBounds,
        pixel_m: f64,
        emit: impl FnMut(f64, f64, f64, f64),
    ) {
        match self.product {
            Some(SurfaceProduct::Native(index)) => {
                self.surface
                    .visit_thin_raster_bins_for(bounds, pixel_m, Some(index), emit)
            }
            Some(SurfaceProduct::Supplied(_)) => {}
            None => self.surface.visit_thin_raster_bins(bounds, pixel_m, emit),
        }
    }

    fn sample(self, product: SurfaceProduct, lat: f64, lon: f64) -> Option<(f64, Option<f64>)> {
        let (x, y) = self.surface.frame.forward(lat, lon);
        if self.surface.earlier_display_sample(product, x, y) {
            return None;
        }
        let sample =
            self.surface
                .product_diagnostic(product, lat, lon, GroundPolicy::default(), false)?;
        Some((sample.dsm_elevation_m?, Some(sample.obstruction_height_m)))
    }
}
