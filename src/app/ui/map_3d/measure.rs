//! A temporary ruler on the ground beneath two visible terrain hits.
//! Coordinates and elevations are captured together so panning to the second
//! endpoint cannot change the first endpoint when terrain tiles are evicted.
use super::{GeoPoint, SceneFrame, TerrainCache, geo_to_world};
use crate::app::units::UnitSystem;

#[derive(Clone, Copy, Debug)]
pub(super) struct GroundPoint {
    pub point: GeoPoint,
    height_m: f64,
}

impl GroundPoint {
    pub fn measured(terrain: &TerrainCache, point: GeoPoint) -> Option<Self> {
        let height_m = terrain.ground_elevation(point)?;
        height_m.is_finite().then_some(Self { point, height_m })
    }

    fn world(self) -> [f64; 3] {
        geo_to_world(self.point, self.height_m)
    }

    fn slant_m(self, to: Self) -> f64 {
        let [x, y, z] = self.world();
        let [u, v, w] = to.world();
        (x - u).hypot(y - v).hypot(z - w)
    }
}

pub(super) struct Measurement {
    start: GroundPoint,
    end: Option<GroundPoint>,
}

impl Measurement {
    pub fn new(start: GroundPoint) -> Self {
        Self { start, end: None }
    }
    pub fn waiting(&self) -> bool {
        self.end.is_none()
    }
    pub fn finish(&mut self, frame: &SceneFrame, terrain: &TerrainCache, position: egui::Pos2) {
        let Some(hit) = frame.pixel_ray(position).and_then(|ray| terrain.hit(ray)) else {
            return;
        };
        self.end = GroundPoint::measured(terrain, hit.point);
    }

    pub fn paint(&self, ui: &egui::Ui, frame: &SceneFrame) {
        let painter = ui
            .painter()
            .with_clip_rect(frame.rect.intersect(ui.clip_rect()));
        let yellow = egui::Color32::from_rgb(255, 219, 86);
        let black = egui::Color32::BLACK;
        if let Some(end) = self.end
            && let Some([(a, _), (b, _)]) = frame.clip_segment([self.start.world(), end.world()])
        {
            painter.line_segment([a, b], (4., black));
            painter.line_segment([a, b], (2., yellow));
        }
        for (label, point) in [("A", Some(self.start)), ("B", self.end)] {
            if let Some(pos) = point.and_then(|p| frame.project(p.world())) {
                painter.circle(pos, 9., yellow, (1., black));
                painter.text(
                    pos,
                    egui::Align2::CENTER_CENTER,
                    label,
                    egui::FontId::proportional(12.),
                    black,
                );
            }
        }
    }

    pub fn panel(&self, ui: &mut egui::Ui, units: UnitSystem) -> bool {
        ui.separator();
        ui.strong("3D ruler");
        ui.label(format!("A {}", units.height(self.start.height_m)))
            .on_hover_text("Bare ground at the starting point, sampled when you chose it.");
        if let Some(end) = self.end {
            ui.label(format!("B {}", units.height(end.height_m)))
                .on_hover_text("Bare ground at the end point when you clicked it.");
            ui.label(format!(
                "Change {}",
                units.height(end.height_m - self.start.height_m)
            ))
            .on_hover_text("End elevation minus start elevation. Negative values mean downhill.");
            ui.label(format!("Direct {}",units.distance(self.start.slant_m(end))))
                .on_hover_text("Straight 3D distance between ground points. The yellow guide can cross terrain and does not indicate radio clearance.");
        } else {
            ui.label("Click measured ground for B").on_hover_text(
                "Pan or zoom as needed. Sky and missing terrain cannot finish this measurement.",
            );
        }
        ui.button("Clear ruler")
            .on_hover_text("Remove the temporary A and B points and resume normal selection.")
            .clicked()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn perspective_clicks_require_real_ground_and_never_use_sky_or_reference_faces() {
        use crate::map::scene_3d::camera::{SceneCamera, ViewAnchor};
        let point = GeoPoint {
            lat: -0.005,
            lon: 0.005,
        };
        let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(600., 400.));
        let mut camera = SceneCamera::new(ViewAnchor {
            center: point,
            zoom: 16.,
        });
        camera.target_elevation_m = 55.;
        camera.tilt_deg = 48.;
        let frame = camera.frame(rect, 1., [1200, 800], 1).unwrap();
        let empty = TerrainCache::default();
        assert!(GroundPoint::measured(&empty, point).is_none());
        let terrain = TerrainCache::ground_fixture(point, 55.);
        let mut ruler = Measurement::new(GroundPoint::measured(&terrain, point).unwrap());
        ruler.finish(&frame, &empty, rect.center());
        assert!(ruler.waiting());
        ruler.finish(&frame, &terrain, egui::pos2(-40., -40.));
        assert!(ruler.waiting());
        ruler.finish(&frame, &terrain, rect.center() + egui::vec2(50., 0.));
        assert!(!ruler.waiting());
        let b = ruler.end.unwrap();
        assert!((b.height_m - 55.).abs() < 1e-5);
        assert!(ruler.start.slant_m(b) > 1.);
    }

    #[test]
    fn slant_includes_vertical_separation_and_wraps_at_the_date_line() {
        let a = GroundPoint {
            point: GeoPoint {
                lat: 0.,
                lon: 179.999,
            },
            height_m: 20.,
        };
        let b = GroundPoint {
            height_m: 120.,
            ..a
        };
        assert!((a.slant_m(b) - 100.).abs() < 1e-6);
        let c = GroundPoint {
            point: GeoPoint {
                lat: 0.,
                lon: -179.999,
            },
            ..b
        };
        assert!((a.slant_m(c) - 244.07).abs() < 0.1);
        assert_eq!(a.slant_m(c), c.slant_m(a));
    }
}
