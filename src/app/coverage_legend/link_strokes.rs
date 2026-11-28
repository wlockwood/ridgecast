use egui::{Pos2, Rect as EguiRect, pos2};

use super::Rect;
use crate::app::ui::clip_line_to_rect;
use crate::export_job::ExportControl;

/// A visible link segment in export pixels, including its halo width.
pub(crate) struct LinkStroke {
    start: Pos2,
    end: Pos2,
    radius: f32,
    bounds: EguiRect,
}

impl LinkStroke {
    pub(crate) fn new(start: Pos2, end: Pos2, radius: f32) -> Self {
        Self {
            start,
            end,
            radius,
            bounds: EguiRect::from_two_pos(start, end).expand(radius),
        }
    }
}

/// Row buckets keep placement from testing every link against every card position.
#[derive(Default)]
pub(super) struct LinkStrokes {
    strokes: Vec<LinkStroke>,
    rows: Vec<Vec<usize>>,
    row_height: f32,
}

impl LinkStrokes {
    pub(super) fn new(strokes: Vec<LinkStroke>, height: f32, control: &ExportControl) -> Self {
        if strokes.is_empty() {
            return Self::default();
        }
        let row_height = (height / 64.0).max(32.0);
        let mut index = Self {
            strokes,
            rows: vec![Vec::new(); (height / row_height).ceil().max(1.0) as usize],
            row_height,
        };
        for (id, stroke) in index.strokes.iter().enumerate() {
            if control.canceled() {
                break;
            }
            let first = index.row(stroke.bounds.min.y);
            let last = index.row(stroke.bounds.max.y);
            for row in &mut index.rows[first..=last] {
                row.push(id);
            }
        }
        index
    }

    fn row(&self, y: f32) -> usize {
        ((y / self.row_height) as usize).min(self.rows.len() - 1)
    }

    /// Hidden stroke length, including each centerline's halo. Once it exceeds
    /// `limit`, placement already has a better candidate and can stop counting.
    pub(super) fn overlap(&self, rect: Rect, limit: f32) -> f32 {
        if self.rows.is_empty() {
            return 0.0;
        }
        let rect =
            EguiRect::from_min_max(pos2(rect.min_x, rect.min_y), pos2(rect.max_x, rect.max_y));
        let first = self.row(rect.min.y);
        let last = self.row(rect.max.y);
        let mut total = 0.0;
        for row in first..=last {
            for &id in &self.rows[row] {
                let stroke = &self.strokes[id];
                if (row == first || row == self.row(stroke.bounds.min.y))
                    && stroke.bounds.intersects(rect)
                    && let Some((start, end)) =
                        clip_line_to_rect(stroke.start, stroke.end, rect.expand(stroke.radius))
                {
                    total += start.distance(end);
                    if total > limit {
                        return total;
                    }
                }
            }
        }
        total
    }
}
