use egui::{Color32, ColorImage, Painter, Pos2, Rect, TextureHandle};
use std::sync::{Arc, mpsc};
use tiny_skia::{
    BlendMode, FillRule, LineCap, LineJoin, Paint, PathBuilder, Pixmap, Stroke, Transform,
};

pub(crate) const COUNTY_COLOR: Color32 = Color32::from_rgb(141, 46, 132);
const GLOW_RADIUS: f32 = 10.0;

#[derive(Default)]
pub(crate) struct CountyGlow {
    pending: Option<mpsc::Receiver<(GlowFrame, Option<ColorImage>)>>,
    cached: Option<(GlowFrame, Option<TextureHandle>)>,
}

#[derive(PartialEq)]
pub(crate) struct CountyGeometry {
    pub rings: Vec<Vec<Pos2>>,
    // In 3D the rings can have edges introduced by clipping against the camera's depth planes.
    // Stroke only the original boundary segments in that view.
    pub segments: Option<Vec<[Pos2; 2]>>,
}

#[derive(PartialEq)]
struct GlowFrame {
    geometry: Arc<CountyGeometry>,
    rect: Rect,
    scale: f32,
}

impl CountyGlow {
    pub(crate) fn clear(&mut self) {
        self.cached = None;
        if self
            .pending
            .as_ref()
            .is_some_and(|pending| !matches!(pending.try_recv(), Err(mpsc::TryRecvError::Empty)))
        {
            self.pending = None;
        }
    }

    pub(crate) fn paint(&mut self, painter: &Painter, geometry: Arc<CountyGeometry>) {
        let mut rect = Rect::NOTHING;
        let clip = painter.clip_rect();
        let mut include_edge = |[a, b]: [Pos2; 2]| {
            let visible = Rect::from_two_pos(a, b)
                .expand(GLOW_RADIUS + 2.0)
                .intersect(clip);
            if visible.is_positive() {
                rect = rect.union(visible);
            }
        };
        match &geometry.segments {
            Some(segments) => segments.iter().copied().for_each(include_edge),
            None => {
                for ring in &geometry.rings {
                    for (&a, &b) in ring.iter().zip(ring.iter().cycle().skip(1)) {
                        include_edge([a, b]);
                    }
                }
            }
        }
        if !rect.is_finite() || !rect.is_positive() {
            self.clear();
            return;
        }
        let scale = painter
            .ctx()
            .pixels_per_point()
            .min(2048.0 / rect.size().max_elem());
        let frame = GlowFrame {
            geometry,
            rect,
            scale,
        };

        if let Some(pending) = &self.pending {
            match pending.try_recv() {
                Ok((completed, image)) => {
                    self.pending = None;
                    if completed == frame {
                        let texture = image.map(|image| {
                            painter.ctx().load_texture(
                                "county-exterior-glow",
                                image,
                                egui::TextureOptions::LINEAR,
                            )
                        });
                        self.cached = Some((completed, texture));
                    }
                }
                Err(mpsc::TryRecvError::Disconnected) => self.pending = None,
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        if let Some((_, texture)) = self.cached.as_ref().filter(|(cached, _)| cached == &frame) {
            if let Some(texture) = texture {
                painter.image(
                    texture.id(),
                    rect,
                    Rect::from_min_max(Pos2::ZERO, egui::pos2(1.0, 1.0)),
                    Color32::WHITE,
                );
            }
        } else if self.pending.is_none() {
            let (tx, rx) = mpsc::channel();
            let ctx = painter.ctx().clone();
            self.pending = Some(rx);
            rayon::spawn(move || {
                let image = rasterize_glow(&frame);
                let _ = tx.send((frame, image));
                ctx.request_repaint();
            });
        }
    }
}

fn rasterize_glow(frame: &GlowFrame) -> Option<ColorImage> {
    let size = (frame.rect.size() * frame.scale).ceil();
    let mut pixmap = Pixmap::new(size.x as u32, size.y as u32)?;
    let raster_space = |point: Pos2| (point - frame.rect.min) * frame.scale;
    let mut area = PathBuilder::new();
    for ring in &frame.geometry.rings {
        let Some((start, rest)) = ring.split_first() else {
            continue;
        };
        let start = raster_space(*start);
        area.move_to(start.x, start.y);
        for &point in rest {
            let point = raster_space(point);
            area.line_to(point.x, point.y);
        }
        area.close();
    }
    let area = area.finish()?;
    let outline = if let Some(segments) = &frame.geometry.segments {
        let mut outline = PathBuilder::new();
        for &[a, b] in segments {
            let (a, b) = (raster_space(a), raster_space(b));
            outline.move_to(a.x, a.y);
            outline.line_to(b.x, b.y);
        }
        outline.finish()?
    } else {
        area.clone()
    };

    let mut paint = Paint::default();
    let mut stroke = Stroke {
        line_cap: LineCap::Round,
        line_join: LineJoin::Round,
        ..Default::default()
    };
    for (radius, alpha) in [
        (10.0, 7),
        (8.5, 11),
        (7.0, 18),
        (5.5, 25),
        (4.0, 38),
        (2.5, 52),
    ] {
        paint.set_color_rgba8(0, 0, 0, alpha);
        stroke.width = radius * 2.0 * frame.scale;
        pixmap.stroke_path(&outline, &paint, &stroke, Transform::identity(), None);
    }
    // Remove the filled county from the glow. Even-odd fill preserves holes and islands.
    paint.set_color_rgba8(0, 0, 0, 255);
    paint.blend_mode = BlendMode::DestinationOut;
    pixmap.fill_path(
        &area,
        &paint,
        FillRule::EvenOdd,
        Transform::identity(),
        None,
    );
    Some(ColorImage::from_rgba_premultiplied(
        [pixmap.width() as usize, pixmap.height() as usize],
        pixmap.data(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::pos2;

    #[test]
    fn black_glow_fades_outside_and_stays_out_of_the_county() {
        let square = |min: f32, max: f32| {
            vec![
                pos2(min, min),
                pos2(max, min),
                pos2(max, max),
                pos2(min, max),
            ]
        };
        let image = rasterize_glow(&GlowFrame {
            geometry: Arc::new(CountyGeometry {
                rings: vec![square(16.0, 64.0), square(32.0, 48.0)],
                segments: None,
            }),
            rect: Rect::from_min_max(Pos2::ZERO, pos2(80.0, 80.0)),
            scale: 1.0,
        })
        .unwrap();
        let sample = |x: usize, y: usize| image.pixels[y * 80 + x];
        assert_eq!(sample(18, 40), Color32::TRANSPARENT);
        assert_eq!(sample(30, 40), Color32::TRANSPARENT);
        assert_eq!(sample(5, 40), Color32::TRANSPARENT);
        assert_eq!(sample(14, 40).r(), 0);
        assert!(sample(14, 40).a() > sample(9, 40).a());
        assert!(sample(9, 40).a() > 0);
        assert!(sample(34, 40).a() > 0);
    }
}
