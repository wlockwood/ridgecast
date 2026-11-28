//! Background preparation and bounded display geometry for authored vector overlays.
use crate::vector_layers::{VectorGeometry, VectorOverlay};
use eframe::egui;
use std::sync::{
    Arc, Weak,
    atomic::{AtomicBool, Ordering},
    mpsc,
};
use walkers::{Position, Projector};

// Bound retained GPU geometry and per-frame font work, even for embedded data
// that bypasses the file import's feature limit. Authored geometry is unchanged.
const MAX_SEGMENTS: usize = 50_000;
const MAX_MARKERS: usize = 1_000;
const MESH_VERTICES: usize = 32_000;

#[derive(Default)]
pub(crate) struct VectorRenderCache {
    requested: Option<Key>,
    generation: u64,
    ready: Option<Arc<VectorFrame>>,
    pending: Option<Pending>,
}

struct Pending {
    generation: u64,
    cancel: Arc<AtomicBool>,
    receiver: mpsc::Receiver<Option<VectorFrame>>,
}

impl Drop for Pending {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

#[derive(Clone)]
struct LayerKey {
    features: Weak<Vec<crate::vector_layers::VectorFeature>>,
    stroke: [u8; 4],
    fill: [u8; 4],
    width: u32,
}
impl PartialEq for LayerKey {
    fn eq(&self, other: &Self) -> bool {
        self.features.ptr_eq(&other.features)
            && self.stroke == other.stroke
            && self.fill == other.fill
            && self.width == other.width
    }
}
#[derive(Clone, PartialEq)]
struct Key {
    layers: Vec<LayerKey>,
    view: [u64; 7],
    ppp: u32,
}
impl Key {
    fn new(layers: &[VectorOverlay], projector: &Projector, rect: egui::Rect, ppp: f32) -> Self {
        // Far-away projected f32 anchors lose several pixels at street zoom.
        // Unproject the viewport center at f64 precision, and key scale too.
        let center = projector.unproject(rect.center().to_vec2());
        let scale = projector.scale_pixel_per_meter(Position::new(0., 0.));
        Self {
            layers: layers
                .iter()
                .filter(|layer| layer.enabled && !layer.features.is_empty())
                .map(|layer| LayerKey {
                    features: Arc::downgrade(&layer.features),
                    stroke: layer.stroke_color,
                    fill: layer.fill_color,
                    width: layer.stroke_width.to_bits(),
                })
                .collect(),
            view: [
                rect.min.x.to_bits() as u64,
                rect.min.y.to_bits() as u64,
                rect.max.x.to_bits() as u64,
                rect.max.y.to_bits() as u64,
                center.x().to_bits(),
                center.y().to_bits(),
                scale.to_bits() as u64,
            ],
            ppp: ppp.to_bits(),
        }
    }
}

struct Marker {
    position: egui::Pos2,
    name: Option<String>,
    color: egui::Color32,
}

#[derive(Debug, PartialEq)]
enum PaintOp {
    Mesh(usize),
    Label(usize),
}

pub(super) enum VectorPaint<'a> {
    Mesh(&'a Arc<egui::Mesh>),
    Label {
        position: egui::Pos2,
        text: &'a str,
        color: egui::Color32,
    },
}

#[derive(Default)]
pub(super) struct VectorFrame {
    pub(super) origin: egui::Pos2,
    meshes: Vec<Arc<egui::Mesh>>,
    markers: Vec<Marker>,
    detail_limited: bool,
    paint_order: Vec<PaintOp>,
}
impl VectorFrame {
    fn flush_mesh(&mut self, mesh: &mut egui::Mesh) {
        if !mesh.is_empty() {
            self.paint_order.push(PaintOp::Mesh(self.meshes.len()));
            self.meshes.push(Arc::new(std::mem::take(mesh)));
        }
    }
    pub(super) fn items(&self) -> impl Iterator<Item = VectorPaint<'_>> {
        self.paint_order
            .iter()
            .filter_map(|operation| match *operation {
                PaintOp::Mesh(index) => Some(VectorPaint::Mesh(&self.meshes[index])),
                PaintOp::Label(index) => {
                    let marker = &self.markers[index];
                    marker.name.as_deref().map(|text| VectorPaint::Label {
                        position: marker.position + egui::vec2(6., -6.),
                        text,
                        color: marker.color,
                    })
                }
            })
    }

    pub(super) fn paint(&self, ui: &egui::Ui, rect: egui::Rect) {
        for item in self.items() {
            match item {
                VectorPaint::Mesh(mesh) => {
                    ui.painter().add(egui::Shape::Mesh(mesh.clone()));
                }
                VectorPaint::Label {
                    position,
                    text,
                    color,
                } => {
                    ui.painter().text(
                        position,
                        egui::Align2::LEFT_BOTTOM,
                        text,
                        egui::FontId::proportional(11.),
                        color,
                    );
                }
            }
        }
        if self.detail_limited {
            ui.painter().text(
                rect.left_bottom() + egui::vec2(8., -8.),
                egui::Align2::LEFT_BOTTOM,
                "Dense vector overlay: zoom in for more detail",
                egui::FontId::proportional(11.),
                egui::Color32::WHITE,
            );
        }
    }
}
impl Drop for VectorRenderCache {
    fn drop(&mut self) {
        let pending = self.pending.take();
        if let Some(pending) = &pending {
            pending.cancel.store(true, Ordering::Relaxed);
        }
        let ready = self.ready.take();
        // A queued result or a ready mesh may own large allocations.
        if pending.is_some() || ready.is_some() {
            rayon::spawn(move || drop((pending, ready)));
        }
    }
}

impl VectorRenderCache {
    pub(super) fn ready_frame(&self) -> Option<Arc<VectorFrame>> {
        self.ready
            .as_ref()
            .filter(|frame| !frame.paint_order.is_empty())
            .cloned()
    }

    pub(super) fn frame(
        &mut self,
        layers: &[VectorOverlay],
        projector: &Projector,
        rect: egui::Rect,
        ctx: &egui::Context,
    ) -> Option<Arc<VectorFrame>> {
        let key = Key::new(layers, projector, rect, ctx.pixels_per_point());
        if self.requested.as_ref() != Some(&key) {
            self.requested = Some(key.clone());
            self.generation = self.generation.wrapping_add(1);
            if let Some(ready) = self.ready.take() {
                rayon::spawn(move || drop(ready));
            }
            if let Some(pending) = &self.pending {
                pending.cancel.store(true, Ordering::Relaxed);
            }
        }
        let finished =
            self.pending
                .as_ref()
                .and_then(|pending| match pending.receiver.try_recv() {
                    Ok(frame) => Some(frame),
                    Err(mpsc::TryRecvError::Disconnected) => Some(None),
                    Err(mpsc::TryRecvError::Empty) => None,
                });
        if let Some(frame) = finished {
            let pending = self.pending.take().expect("completed worker exists");
            if pending.generation == self.generation && !pending.cancel.load(Ordering::Relaxed) {
                self.ready = frame.map(Arc::new);
            } else {
                rayon::spawn(move || drop(frame));
            }
        }
        if self.ready.is_none() && self.pending.is_none() {
            let cancel = Arc::new(AtomicBool::new(false));
            let worker_cancel = cancel.clone();
            let snapshots: Vec<_> = layers
                .iter()
                .filter(|layer| layer.enabled)
                .cloned()
                .collect();
            let projector = projector.clone();
            let ppp = ctx.pixels_per_point();
            let ctx = ctx.clone();
            let (sender, receiver) = mpsc::channel();
            std::thread::spawn(move || {
                let result = build(&snapshots, &projector, rect, ppp, &worker_cancel);
                drop(snapshots);
                let _ = sender.send(result);
                ctx.request_repaint();
            });
            self.pending = Some(Pending {
                generation: self.generation,
                cancel,
                receiver,
            });
        }
        self.ready.clone()
    }
}

fn color(rgba: [u8; 4]) -> egui::Color32 {
    egui::Color32::from_rgba_unmultiplied(rgba[0], rgba[1], rgba[2], rgba[3])
}

fn build(
    layers: &[VectorOverlay],
    projector: &Projector,
    rect: egui::Rect,
    ppp: f32,
    cancel: &AtomicBool,
) -> Option<VectorFrame> {
    let mut result = VectorFrame {
        origin: rect.min,
        ..Default::default()
    };
    let mut tessellator =
        egui::epaint::Tessellator::new(ppp, Default::default(), [1, 1], Default::default());
    tessellator.set_clip_rect(rect);
    let mut mesh = egui::Mesh::default();
    let mut segments = 0;
    for layer in layers.iter().filter(|layer| layer.enabled) {
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        let width = if layer.stroke_width.is_finite() {
            layer.stroke_width.clamp(0., 100.)
        } else {
            1.
        };
        let stroke = egui::Stroke::new(width, color(layer.stroke_color));
        for feature in layer.features.iter() {
            if cancel.load(Ordering::Relaxed) {
                return None;
            }
            match &feature.geometry {
                VectorGeometry::Point { lat, lon } => {
                    if !lat.is_finite() || !lon.is_finite() {
                        continue;
                    }
                    let pos = projector.project(Position::new(*lon, *lat)).to_pos2();
                    if !pos.is_finite() || !rect.expand(8.).contains(pos) {
                        continue;
                    }
                    if result.markers.len() == MAX_MARKERS {
                        result.detail_limited = true;
                        continue;
                    }
                    tessellator.tessellate_shape(
                        egui::Shape::circle_filled(pos, 4., color(layer.fill_color)),
                        &mut mesh,
                    );
                    tessellator
                        .tessellate_shape(egui::Shape::circle_stroke(pos, 4., stroke), &mut mesh);
                    if feature.name.is_some() {
                        result.flush_mesh(&mut mesh);
                        result
                            .paint_order
                            .push(PaintOp::Label(result.markers.len()));
                    }
                    result.markers.push(Marker {
                        position: pos,
                        name: feature
                            .name
                            .as_ref()
                            .map(|name| name.chars().take(256).collect()),
                        color: stroke.color,
                    });
                }
                VectorGeometry::LineString { points } => {
                    append_path(
                        PathRequest {
                            points,
                            closed: false,
                            projector,
                            rect,
                            stroke,
                            cancel,
                        },
                        &mut tessellator,
                        &mut mesh,
                        &mut result,
                        &mut segments,
                    )?;
                }
                VectorGeometry::Polygon {
                    exterior,
                    interiors,
                } => {
                    for ring in std::iter::once(exterior).chain(interiors) {
                        append_path(
                            PathRequest {
                                points: ring,
                                closed: true,
                                projector,
                                rect,
                                stroke,
                                cancel,
                            },
                            &mut tessellator,
                            &mut mesh,
                            &mut result,
                            &mut segments,
                        )?;
                    }
                }
            }
            if mesh.vertices.len() >= MESH_VERTICES {
                result.flush_mesh(&mut mesh);
            }
        }
    }
    result.flush_mesh(&mut mesh);
    Some(result)
}

struct PathRequest<'a> {
    points: &'a [(f64, f64)],
    closed: bool,
    projector: &'a Projector,
    rect: egui::Rect,
    stroke: egui::Stroke,
    cancel: &'a AtomicBool,
}
fn append_path(
    request: PathRequest<'_>,
    tessellator: &mut egui::epaint::Tessellator,
    mesh: &mut egui::Mesh,
    output: &mut VectorFrame,
    segments: &mut usize,
) -> Option<()> {
    let PathRequest {
        points,
        closed,
        projector,
        rect,
        stroke,
        cancel,
    } = request;
    let mut previous: Option<egui::Pos2> = None;
    for (index, &(lat, lon)) in points
        .iter()
        .chain(points.first().filter(|_| closed))
        .enumerate()
    {
        if index % 256 == 0 && cancel.load(Ordering::Relaxed) {
            return None;
        }
        if *segments == MAX_SEGMENTS {
            output.detail_limited = true;
            return Some(());
        }
        if !lat.is_finite() || !lon.is_finite() {
            previous = None;
            continue;
        }
        let pos = projector.project(Position::new(lon, lat)).to_pos2();
        if !pos.is_finite() {
            previous = None;
            continue;
        }
        if let Some(a) = previous {
            // Consecutive subpixel vertices have no distinguishable display
            // detail. Keep the final endpoint/closure even on short paths.
            if a.distance_sq(pos) < 0.25 && index + 1 < points.len() {
                continue;
            }
            if let Some((a, b)) =
                super::ui::clip_line_to_rect(a, pos, rect.expand(stroke.width + 1.))
            {
                tessellator.tessellate_line_segment([a, b], stroke, mesh);
                *segments += 1;
                if mesh.vertices.len() >= MESH_VERTICES {
                    output.flush_mesh(mesh);
                }
            }
        }
        previous = Some(pos);
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vector_layers::VectorFeature;
    fn view() -> (Projector, egui::Rect) {
        let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800., 600.));
        let mut memory = walkers::MapMemory::default();
        memory.set_zoom(12.).unwrap();
        (
            Projector::new(rect, &memory, Position::new(-122., 47.)),
            rect,
        )
    }
    fn layer(points: Vec<(f64, f64)>) -> VectorOverlay {
        VectorOverlay {
            features: Arc::new(vec![VectorFeature {
                name: None,
                geometry: VectorGeometry::LineString { points },
            }]),
            ..Default::default()
        }
    }
    fn ready(
        cache: &mut VectorRenderCache,
        layers: &[VectorOverlay],
        projector: &Projector,
        rect: egui::Rect,
        ctx: &egui::Context,
    ) -> Arc<VectorFrame> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            if let Some(frame) = cache.frame(layers, projector, rect, ctx) {
                return frame;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "worker failed to publish"
            );
            std::thread::yield_now();
        }
    }
    #[test]
    fn offscreen_lines_never_reach_the_painter() {
        let (projector, rect) = view();
        let layers = vec![layer(
            (0..200_000).map(|i| (0., i as f64 * 0.000001)).collect(),
        )];
        let frame = ready(
            &mut VectorRenderCache::default(),
            &layers,
            &projector,
            rect,
            &egui::Context::default(),
        );
        assert!(
            frame.meshes.is_empty(),
            "offscreen vertices must be culled off the UI thread"
        );
    }
    #[test]
    fn unchanged_frames_share_prepared_geometry() {
        let (projector, rect) = view();
        let layers = vec![layer(vec![(47., -122.), (47.001, -121.999)])];
        let ctx = egui::Context::default();
        let mut cache = VectorRenderCache::default();
        let first = ready(&mut cache, &layers, &projector, rect, &ctx);
        assert!(!first.meshes.is_empty());
        let second = ready(&mut cache, &layers, &projector, rect, &ctx);
        assert!(
            Arc::ptr_eq(&first, &second),
            "unchanged frames must not rebuild geometry"
        );
    }
    #[test]
    fn first_frame_only_dispatches_and_changed_inputs_invalidate() {
        let (projector, rect) = view();
        let mut layers = vec![layer(vec![(47., -122.), (47.001, -121.999)])];
        let ctx = egui::Context::default();
        let mut cache = VectorRenderCache::default();
        assert!(cache.frame(&layers, &projector, rect, &ctx).is_none());
        let first = ready(&mut cache, &layers, &projector, rect, &ctx);
        layers[0].stroke_color = [255, 0, 0, 255];
        assert!(cache.frame(&layers, &projector, rect, &ctx).is_none());
        let recolored = ready(&mut cache, &layers, &projector, rect, &ctx);
        assert!(!Arc::ptr_eq(&first, &recolored));
        layers[0].enabled = false;
        let hidden = ready(&mut cache, &layers, &projector, rect, &ctx);
        assert!(hidden.meshes.is_empty());
    }
    #[test]
    fn canceled_and_superseded_work_never_publishes() {
        let (projector, rect) = view();
        let layers = vec![layer(vec![(47., -122.), (47.001, -121.999)])];
        assert!(build(&layers, &projector, rect, 1., &AtomicBool::new(true)).is_none());
        let ctx = egui::Context::default();
        let mut cache = VectorRenderCache {
            requested: Some(Key::new(&layers, &projector, rect, 1.)),
            generation: 1,
            ready: None,
            pending: None,
        };
        let (sender, receiver) = mpsc::channel();
        cache.pending = Some(Pending {
            generation: 0,
            cancel: Arc::new(AtomicBool::new(false)),
            receiver,
        });
        sender.send(Some(VectorFrame::default())).ok().unwrap();
        assert!(cache.frame(&layers, &projector, rect, &ctx).is_none());
        assert!(
            !ready(&mut cache, &layers, &projector, rect, &ctx)
                .meshes
                .is_empty()
        );
    }
    #[test]
    fn dense_geometry_is_bounded_and_polygon_holes_remain_outlines() {
        let (projector, rect) = view();
        let layers = vec![layer(
            (0..MAX_SEGMENTS * 3)
                .map(|i| (47., -122. + (i % 2) as f64 * 0.01))
                .collect(),
        )];
        let frame = build(&layers, &projector, rect, 1., &AtomicBool::new(false)).unwrap();
        assert!(frame.detail_limited);
        assert!(
            frame
                .meshes
                .iter()
                .map(|mesh| mesh.vertices.len())
                .sum::<usize>()
                <= MAX_SEGMENTS * 8
        );
        let ring = vec![(47., -122.), (47., -121.99), (47.01, -121.99)];
        let polygon = VectorOverlay {
            features: Arc::new(vec![VectorFeature {
                name: None,
                geometry: VectorGeometry::Polygon {
                    exterior: ring.clone(),
                    interiors: vec![ring],
                },
            }]),
            ..Default::default()
        };
        let frame = build(&[polygon], &projector, rect, 1., &AtomicBool::new(false)).unwrap();
        assert!(!frame.meshes.is_empty());
        assert!(frame.meshes.iter().all(|mesh| mesh.is_valid()));
    }
    #[test]
    fn review_regression_camera_keys_preserve_subpixel_pans_at_high_zoom() {
        let (_, rect) = view();
        let mut memory = walkers::MapMemory::default();
        memory.set_zoom(19.).unwrap();
        let layers = vec![layer(vec![(47., -122.), (47.001, -121.999)])];
        let mut last = Key::new(
            &layers,
            &Projector::new(rect, &memory, Position::new(-122., 47.)),
            rect,
            1.,
        );
        for step in 1..10 {
            let projector = Projector::new(
                rect,
                &memory,
                Position::new(-122. + step as f64 * 0.0000001, 47.),
            );
            let next = Key::new(&layers, &projector, rect, 1.);
            assert!(
                last != next,
                "small camera movements must invalidate the cached view"
            );
            last = next;
        }
    }
    #[test]
    fn review_regression_point_labels_preserve_feature_and_layer_order() {
        let (projector, rect) = view();
        let point = VectorOverlay {
            features: Arc::new(vec![VectorFeature {
                name: Some("Point".into()),
                geometry: VectorGeometry::Point {
                    lat: 47.,
                    lon: -122.,
                },
            }]),
            ..Default::default()
        };
        let lines = layer(vec![(47., -122.), (47.001, -121.999)]);
        let frame = build(
            &[point, lines],
            &projector,
            rect,
            1.,
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(
            frame.paint_order,
            vec![PaintOp::Mesh(0), PaintOp::Label(0), PaintOp::Mesh(1)]
        );
    }
}
