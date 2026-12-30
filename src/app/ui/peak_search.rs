//! Offline summit search. Catalog loading, matching, and ranking run off the UI thread.

pub(crate) mod catalog;

use crate::amateur::PeakMatch;
#[cfg(test)]
use crate::app::units::UnitSystem;
use eframe::egui;
use std::sync::{Arc, mpsc};
use walkers::Position;

#[derive(Default)]
pub(crate) struct PeakSearch {
    query: String,
    reply: Option<Reply>,
    pending: Option<mpsc::Receiver<Reply>>,
    navigation: Option<Request>,
}

#[derive(Clone, PartialEq)]
struct Request {
    query: String,
    center: Position,
    ref_stamp: (u64, u64),
    has_nodes: bool,
}

impl Request {
    fn same_ranking(&self, center: Position, ref_stamp: (u64, u64), has_nodes: bool) -> bool {
        // With network nodes, distance is independent of the viewport.
        self.ref_stamp == ref_stamp
            && self.has_nodes == has_nodes
            && (has_nodes || self.center == center)
    }
}

struct Reply {
    request: Request,
    candidates: Result<catalog::Candidates, &'static str>,
    matches: Vec<catalog::Match>,
}

impl Reply {
    fn rank(
        request: Request,
        candidates: Result<catalog::Candidates, &'static str>,
        reference_points: &[(f64, f64)],
    ) -> Self {
        let matches = candidates.as_ref().map_or_else(
            |_| Vec::new(),
            |peaks| catalog::rank_by_points(peaks, reference_points, request.center),
        );
        Self {
            request,
            candidates,
            matches,
        }
    }
}

pub(crate) enum PeakSearchView<'a> {
    Idle,
    Searching,
    Ready {
        matches: &'a [catalog::Match],
        has_nodes: bool,
        current: bool,
    },
    Error(&'static str),
}

impl PeakSearch {
    pub(crate) fn cancel_navigation(&mut self) {
        self.navigation = None;
    }

    pub(crate) fn set_query(&mut self, query: &str) {
        if self.query != query {
            self.query = query.to_owned();
            self.cancel_navigation();
        }
    }

    pub(crate) fn clear(&mut self) {
        self.query.clear();
        self.reply = None;
        self.pending = None;
        self.navigation = None;
    }

    pub(crate) fn activate_nearest(
        &mut self,
        center: Position,
        ref_stamp: (u64, u64),
        has_nodes: bool,
        enter: bool,
    ) -> Option<PeakMatch> {
        let query = self.query.trim();
        if self.navigation.as_ref().is_some_and(|request| {
            request.query != query
                || request.center != center
                || request.ref_stamp != ref_stamp
                || request.has_nodes != has_nodes
        }) {
            self.navigation = None;
        }
        if enter && !query.is_empty() {
            self.navigation = Some(Request {
                query: query.to_owned(),
                center,
                ref_stamp,
                has_nodes,
            });
        }
        let request = self.navigation.as_ref()?;
        let reply = self.reply.as_ref().filter(|reply| {
            reply.request.query == request.query
                && reply.request.same_ranking(center, ref_stamp, has_nodes)
        })?;
        self.navigation = None;
        reply.matches.first().map(|hit| hit.peak.to_peak_match())
    }

    pub(crate) fn update(
        &mut self,
        ctx: &egui::Context,
        query_str: &str,
        center: Position,
        ref_stamp: (u64, u64),
        reference_points: Arc<[(f64, f64)]>,
    ) {
        self.set_query(query_str);
        if let Some(pending) = &self.pending {
            match pending.try_recv() {
                Ok(reply) => self.reply = Some(reply),
                Err(mpsc::TryRecvError::Empty) => return,
                Err(mpsc::TryRecvError::Disconnected) => {}
            }
            self.pending = None;
        }
        let query = self.query.trim();
        let has_nodes = !reference_points.is_empty();
        if query.is_empty()
            || self.reply.as_ref().is_some_and(|reply| {
                reply.request.query == query
                    && reply.request.same_ranking(center, ref_stamp, has_nodes)
            })
        {
            return;
        }

        // Name matches are independent of reference points / map center.
        let candidates = self
            .reply
            .as_ref()
            .filter(|reply| reply.request.query == query)
            .map(|reply| reply.candidates.clone());
        let request = Request {
            query: query.to_owned(),
            center,
            ref_stamp,
            has_nodes,
        };
        let (tx, rx) = mpsc::channel();
        let ctx = ctx.clone();
        self.pending = Some(rx);
        rayon::spawn(move || {
            let candidates = candidates.unwrap_or_else(|| catalog::find(&request.query));
            let _ = tx.send(Reply::rank(request, candidates, &reference_points));
            ctx.request_repaint();
        });
    }

    pub(crate) fn view(
        &self,
        center: Position,
        ref_stamp: (u64, u64),
        has_nodes: bool,
    ) -> PeakSearchView<'_> {
        let query = self.query.trim();
        if query.is_empty() {
            return PeakSearchView::Idle;
        }
        let Some(reply) = self
            .reply
            .as_ref()
            .filter(|reply| reply.request.query == query)
        else {
            return PeakSearchView::Searching;
        };
        match &reply.candidates {
            Ok(_) => {
                let current = reply.request.same_ranking(center, ref_stamp, has_nodes);
                PeakSearchView::Ready {
                    matches: &reply.matches,
                    has_nodes: reply.request.has_nodes,
                    current,
                }
            }
            Err(error) => PeakSearchView::Error(error),
        }
    }

    #[cfg(test)]
    pub(crate) fn show(
        &mut self,
        ui: &mut egui::Ui,
        center: Position,
        units: UnitSystem,
        focus: bool,
    ) -> Option<Position> {
        let mut jump = None;
        let label = ui.label("Peak name");
        let field = ui.make_persistent_id("peak_name");
        let input = ui
            .add(
                egui::TextEdit::singleline(&mut self.query)
                    .id(field)
                    .hint_text("e.g. Larch Mountain")
                    .desired_width(f32::INFINITY)
                    .char_limit(160),
            )
            .labelled_by(label.id)
            .on_hover_text(
                "Search official and alternate U.S. summit names. Word order and terms such as Mount, Mountain, and Peak can vary. Press Enter to center on the nearest result.",
            );
        if focus {
            super::focus_and_select_text(&input, self.query.chars().count());
        }
        if input.changed() {
            self.cancel_navigation();
        }
        let current_query = self.query.clone();
        self.update(ui.ctx(), &current_query, center, (0, 0), Arc::from([]));
        let enter = input.lost_focus() && ui.input(|events| events.key_pressed(egui::Key::Enter));
        let query = self.query.trim();
        if query.is_empty() {
            ui.small("U.S. summit names from USGS GNIS. Available offline.");
        } else if let Some(reply) = self
            .reply
            .as_ref()
            .filter(|reply| reply.request.query == query)
        {
            match &reply.candidates {
                Ok(_) if reply.matches.is_empty() => {
                    ui.label("No matching peaks.");
                }
                Ok(_) => {
                    let matches = &reply.matches;
                    let current_center = reply.request.center == center;
                    let order = if current_center {
                        "nearest to map center first"
                    } else {
                        "updating map distances…"
                    };
                    let count = matches.len();
                    let noun = if count == 1 { "peak" } else { "peaks" };
                    let status = format!("{count} {noun} · {order}");
                    ui.label(status);
                    jump = show_matches(ui, matches, units);
                }
                Err(error) => {
                    ui.label("The bundled peak catalog could not be read.")
                        .on_hover_text(*error);
                }
            }
        } else {
            ui.label("Searching peaks…");
        }
        let jump = jump.or_else(|| {
            self.activate_nearest(center, (0, 0), false, enter)
                .map(|p| Position::new(p.lon, p.lat))
        });
        if enter && jump.is_none() {
            input.request_focus();
        }
        jump
    }
}

#[cfg(test)]
fn show_matches(
    ui: &mut egui::Ui,
    matches: &[catalog::Match],
    units: UnitSystem,
) -> Option<Position> {
    let mut jump = None;
    let height = ui.spacing().interact_size.y
        + ui.spacing().item_spacing.y
        + ui.text_style_height(&egui::TextStyle::Body);
    egui::ScrollArea::vertical()
        .auto_shrink([false, true])
        .max_height(ui.available_height().max(0.0))
        .show_rows(ui, height, matches.len(), |ui, rows| {
            for result in &matches[rows] {
                let peak = result.peak;
                let position = peak.position();
                ui.push_id((&peak.name, position.x().to_bits(), position.y().to_bits()), |ui| {
                    if ui
                        .add(egui::Button::new(&peak.name).truncate())
                        .on_hover_text(format!("Center the map on {}.", peak.name))
                        .clicked()
                    {
                        jump = Some(position);
                    }
                    let location = if peak.county.is_empty() {
                        peak.state.clone()
                    } else {
                        format!("{}, {}", peak.county, peak.state)
                    };
                    let elevation = peak.elevation_m.map_or_else(
                        || "Elevation unavailable".to_owned(),
                        |m| format!("≈{:.0} {}", units.height_unit(f64::from(m)), units.short_unit()),
                    );
                    let details = format!(
                        "{location}  ·  {elevation}  ·  {} away",
                        units.long_distance(result.distance_m)
                    );
                    ui.add(egui::Label::new(&details).truncate())
                        .on_hover_text(format!("{details}\nCounty or equivalent, state, estimated elevation, and distance from map center."));
                });
            }
        });
    jump
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::test_frame::RunTestFrame;

    #[test]
    fn enter_waits_for_the_requested_query_and_map_center() {
        let center = Position::new(-122.30, 45.72);
        let mut search = PeakSearch {
            query: "Larch Mountain".to_owned(),
            ..Default::default()
        };
        assert!(
            search
                .activate_nearest(center, (0, 0), false, true)
                .is_none()
        );
        let reply = || {
            Reply::rank(
                Request {
                    query: "Larch Mountain".to_owned(),
                    center,
                    ref_stamp: (0, 0),
                    has_nodes: false,
                },
                catalog::find("Larch Mountain"),
                &[],
            )
        };
        let matching = reply();
        let expected = matching.matches[0].peak.to_peak_match();
        search.reply = Some(matching);
        assert_eq!(
            search.activate_nearest(center, (0, 0), false, false),
            Some(expected)
        );
        assert!(
            search
                .activate_nearest(center, (0, 0), false, false)
                .is_none()
        );

        search.reply = None;
        assert!(
            search
                .activate_nearest(center, (0, 0), false, true)
                .is_none()
        );
        search.reply = Some(reply());
        assert!(
            search
                .activate_nearest(Position::new(-122.09, 45.53), (0, 0), false, false)
                .is_none()
        );
        assert!(
            search
                .activate_nearest(center, (0, 0), false, false)
                .is_none()
        );
    }

    #[test]
    fn node_ranked_peaks_can_be_activated_after_the_map_moves() {
        let center = Position::new(-122.30, 45.72);
        let mut search = PeakSearch {
            query: "Larch Mountain".to_owned(),
            ..Default::default()
        };
        let reply = Reply::rank(
            Request {
                query: search.query.clone(),
                center,
                ref_stamp: (1, 2),
                has_nodes: true,
            },
            catalog::find(&search.query),
            &[(center.y(), center.x())],
        );
        let expected = reply.matches[0].peak.to_peak_match();
        search.reply = Some(reply);
        let moved = Position::new(-122.09, 45.53);
        assert_eq!(
            search.activate_nearest(moved, (1, 2), true, true),
            Some(expected)
        );
        assert!(
            search
                .activate_nearest(moved, (1, 2), true, false)
                .is_none()
        );
    }

    #[test]
    fn nearest_peak_details_are_visible_and_the_name_centers_the_map() {
        let ctx = egui::Context::default();
        let center = Position::new(-122.30, 45.72);
        let query = "Mt. Larch";
        let reply = Reply::rank(
            Request {
                query: query.to_owned(),
                center,
                ref_stamp: (0, 0),
                has_nodes: false,
            },
            catalog::find(query),
            &[],
        );
        let expected = reply.matches[0].peak.position();
        let mut search = PeakSearch {
            query: query.to_owned(),
            reply: Some(reply),
            ..Default::default()
        };
        let mut frame = |events| {
            let mut jump = None;
            let output = ctx.run_test_frame(
                egui::RawInput {
                    events,
                    ..Default::default()
                },
                |ui| {
                    egui::CentralPanel::default().show(ui, |ui| {
                        jump = search.show(ui, center, UnitSystem::Metric, false);
                    });
                },
            );
            (output, jump)
        };
        frame(Vec::new());
        let (output, jump) = frame(Vec::new());
        assert!(jump.is_none());
        let mut text = output.shapes.iter().filter_map(|shape| match &shape.shape {
            egui::Shape::Text(text) if shape.clip_rect.contains(text.pos) => Some(text),
            _ => None,
        });
        let name = text
            .find(|text| text.galley.text() == "Larch Mountain")
            .unwrap();
        assert!(text.any(|text| {
            text.galley
                .text()
                .starts_with("Clark, Washington  ·  ≈1066 m")
        }));
        let pos = name.pos + name.galley.size() * 0.5;
        let button = |pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        frame(vec![egui::Event::PointerMoved(pos), button(true)]);
        let (_, jump) = frame(vec![button(false)]);
        assert_eq!(jump, Some(expected));
    }
}
