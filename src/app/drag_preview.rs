//! When dragging a node should start another real-time coverage preview.
//!
//! A preview is a cancelable, viewport-bounded coverage run for the dragged node. It runs on the
//! GPU when GPU acceleration is on and ready, and falls back to the CPU otherwise. Coverage is
//! computed from the node's exact position, so a tiny move changes the picture very little; a
//! preview is only worth starting once the node has left the grid cell its coverage was last
//! computed on. Tracking positions rather than cells keeps the comparison valid if the grid
//! resolution changes mid-drag (a worker may coarsen the requested grid).

use crate::engine::site_finder::latlon_to_hex_global;

/// Smallest grid cell used to decide whether the node has moved on, in meters.
const MIN_CELL_M: f64 = 10.0;

type Position = (f64, f64);

/// Per-drag state: where the coverage on screen was computed, and which preview is in flight.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(crate) struct DragPreview {
    /// Node position the coverage currently on screen was computed for, if it is this node's.
    visible: Option<Position>,
    /// Coverage version and node position of the preview run that has not published yet.
    pending: Option<(u64, Position)>,
}

impl DragPreview {
    /// A drag that starts on coverage already computed for `visible` (the node's start position),
    /// or on none when this node has no visible coverage to stay within.
    pub(crate) fn starting_on(visible: Option<Position>) -> Self {
        Self {
            visible,
            pending: None,
        }
    }

    /// Whether the node, now at `current`, has left the cell of the newest coverage (a preview
    /// still in flight counts as newest) and so needs a fresh preview.
    pub(crate) fn needs_preview(&self, current: Position, cell_m: f64) -> bool {
        let cell = |position: Position| {
            latlon_to_hex_global(position.0, position.1, cell_m.max(MIN_CELL_M))
        };
        let newest = self.pending.map(|(_, at)| at).or(self.visible);
        newest.is_none_or(|at| cell(at) != cell(current))
    }

    /// Records that coverage `version` was started for the node at `at`. A preview still in
    /// flight is superseded: the caller has canceled it by starting this one.
    pub(crate) fn requested(&mut self, version: u64, at: Position) {
        self.pending = Some((version, at));
    }

    /// Records that coverage `version` has started replacing what is on screen.
    pub(crate) fn published(&mut self, version: u64) {
        if let Some((pending_version, at)) = self.pending
            && pending_version == version
        {
            self.visible = Some(at);
            self.pending = None;
        }
    }
}

impl super::RidgeCastApp {
    /// Grid cell size, in meters, that decides when a dragged node has left its coverage: the
    /// resolution of the coverage on screen, which can be coarser than the requested one.
    pub(crate) fn drag_preview_cell_m(&self) -> f64 {
        self.coverage_display
            .visual_style
            .map(|style| style.resolution_m)
            .filter(|resolution| resolution.is_finite() && *resolution > 0.0)
            .unwrap_or(self.coverage_settings.hex_resolution_m)
            .max(MIN_CELL_M)
    }

    /// Called when a coverage run's first results replace the picture on screen.
    pub(crate) fn drag_preview_published(&mut self, version: u64) {
        if let Some(drag) = self.dragging_node.as_mut() {
            drag.preview.published(version);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CELL_M: f64 = 100.0;
    const HOME: Position = (47.6, -122.3);
    /// About 15 m north: well inside a 100 m cell of HOME.
    const NEARBY: Position = (47.6001, -122.3);
    /// About 5.5 km north: many cells away.
    const FAR: Position = (47.65, -122.3);
    const FARTHER: Position = (47.70, -122.3);

    #[test]
    fn staying_inside_the_visible_cell_never_previews() {
        let preview = DragPreview::starting_on(Some(HOME));
        assert!(!preview.needs_preview(HOME, CELL_M));
        assert!(!preview.needs_preview(NEARBY, CELL_M));
    }

    #[test]
    fn leaving_the_visible_cell_previews() {
        let preview = DragPreview::starting_on(Some(HOME));
        assert!(preview.needs_preview(FAR, CELL_M));
    }

    #[test]
    fn a_node_with_no_visible_coverage_previews_on_the_first_move() {
        let preview = DragPreview::starting_on(None);
        assert!(preview.needs_preview(HOME, CELL_M));
    }

    #[test]
    fn a_pending_preview_is_not_restarted_for_the_cell_it_already_covers() {
        let mut preview = DragPreview::starting_on(Some(HOME));
        preview.requested(7, FAR);
        assert!(!preview.needs_preview(FAR, CELL_M));
        // Moving on again cancels it in favor of a new one.
        assert!(preview.needs_preview(FARTHER, CELL_M));
        // Returning to the visible cell does not count as covered: the pending run will replace
        // that picture, so the visible cell needs its own preview again.
        assert!(preview.needs_preview(HOME, CELL_M));
    }

    #[test]
    fn publication_moves_the_pending_cell_onto_the_screen() {
        let mut preview = DragPreview::starting_on(Some(HOME));
        preview.requested(7, FAR);
        // A superseded run's publication is ignored.
        preview.published(6);
        assert!(!preview.needs_preview(FAR, CELL_M));
        assert_eq!(preview.visible, Some(HOME));
        preview.published(7);
        assert_eq!(preview.visible, Some(FAR));
        assert!(!preview.needs_preview(FAR, CELL_M));
        assert!(preview.needs_preview(HOME, CELL_M));
    }

    #[test]
    fn a_newer_request_replaces_the_pending_one() {
        let mut preview = DragPreview::starting_on(Some(HOME));
        preview.requested(7, FAR);
        preview.requested(8, FARTHER);
        preview.published(7);
        assert_eq!(
            preview.visible,
            Some(HOME),
            "the canceled run never published"
        );
        preview.published(8);
        assert_eq!(preview.visible, Some(FARTHER));
    }

    #[test]
    fn a_coarser_grid_widens_the_cell_without_invalidating_the_comparison() {
        let preview = DragPreview::starting_on(Some(HOME));
        // A 2 km cell still does not hide a 5.5 km move, and a 15 m move stays inside it.
        assert!(!preview.needs_preview(NEARBY, 2_000.0));
        assert!(preview.needs_preview(FAR, 2_000.0));
        // Requested cell sizes below the minimum are clamped rather than producing a huge lattice.
        assert!(!preview.needs_preview(HOME, 0.0));
    }
}
