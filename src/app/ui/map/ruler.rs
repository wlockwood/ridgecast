use crate::app::{format_ruler_distance, units::UnitSystem};
use crate::engine::terrain::haversine_distance_m;
use eframe::egui;
use walkers::{MapMemory, Position, Projector};

const ANCHOR_HIT_RADIUS: f32 = 12.0;
const SECTION_HIT_RADIUS: f32 = 6.0;
const RULER_BLUE: egui::Color32 = egui::Color32::from_rgb(0, 127, 255);
const PRIMARY: egui::PointerButton = egui::PointerButton::Primary;

pub(crate) struct AnchorPress {
    index: usize,
    origin: egui::Pos2,
    grab_offset: egui::Vec2,
    moved: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Edit {
    None,
    Captured,
    Changed,
}

fn project(projector: &Projector, (lat, lon): (f64, f64)) -> egui::Pos2 {
    projector.project(Position::new(lon, lat)).to_pos2()
}

fn unproject(projector: &Projector, point: egui::Pos2) -> (f64, f64) {
    let coords = projector.unproject(point.to_vec2());
    (coords.y(), coords.x())
}

/// Claim a press on an anchor before Walkers handles map panning.
pub(super) fn capture_anchor(
    ui: &egui::Ui,
    viewport: egui::Rect,
    memory: &MapMemory,
    home: Position,
    points: &[(f64, f64)],
) -> Option<AnchorPress> {
    if points.is_empty() || !ui.rect_contains_pointer(viewport) {
        return None;
    }
    // The press origin in PointerState is cleared if release arrives in the same frame.
    let origin = ui.input(|input| {
        input.events.iter().rev().find_map(|event| match event {
            egui::Event::PointerButton {
                pos,
                button: PRIMARY,
                pressed: true,
                modifiers,
            } if !modifiers.shift && !modifiers.ctrl && viewport.contains(*pos) => Some(*pos),
            _ => None,
        })
    })?;
    let projector = Projector::new(viewport, memory, home);
    points
        .iter()
        .enumerate()
        .filter_map(|(index, &point)| {
            let offset = project(&projector, point) - origin;
            (offset.length_sq() <= ANCHOR_HIT_RADIUS.powi(2)).then_some((index, offset))
        })
        .min_by(|(_, a), (_, b)| a.length_sq().total_cmp(&b.length_sq()))
        .map(|(index, grab_offset)| AnchorPress {
            index,
            origin,
            grab_offset,
            moved: false,
        })
}

pub(super) fn edit(
    ui: &egui::Ui,
    response: &egui::Response,
    projector: &Projector,
    points: &mut Vec<(f64, f64)>,
    anchor: &mut Option<AnchorPress>,
    enabled: bool,
) -> Edit {
    let clicked = response.clicked_by(PRIMARY);
    if let Some(mut press) = anchor.take() {
        let (down, released, position) = ui.input(|input| {
            let pointer = &input.pointer;
            (
                pointer.button_down(PRIMARY),
                pointer.button_released(PRIMARY),
                pointer.interact_pos(),
            )
        });
        if enabled
            && (released || (down && response.is_pointer_button_down_on()))
            && let Some(point) = points.get_mut(press.index)
        {
            let threshold = ui
                .ctx()
                .options(|options| options.input_options.max_click_dist);
            if let Some(pos) = position
                && (press.moved || pos.distance_sq(press.origin) > threshold.powi(2))
            {
                *point = unproject(projector, pos + press.grab_offset);
                press.moved = true;
            }
            if down {
                *anchor = Some(press);
                return Edit::Captured;
            }
            if clicked && !press.moved {
                points.remove(press.index);
                return Edit::Changed;
            }
        }
        return if press.moved {
            Edit::Changed
        } else {
            Edit::Captured
        };
    }

    if enabled
        && clicked
        && ui.input(|input| !input.modifiers.shift && !input.modifiers.ctrl)
        && let Some(pos) = response.interact_pointer_pos()
        && let Some((index, on_section)) = nearest_section(projector, points, pos)
    {
        points.insert(index, unproject(projector, on_section));
        return Edit::Changed;
    }
    Edit::None
}

fn nearest_section(
    projector: &Projector,
    points: &[(f64, f64)],
    pos: egui::Pos2,
) -> Option<(usize, egui::Pos2)> {
    points
        .windows(2)
        .enumerate()
        .filter_map(|(index, section)| {
            let start = project(projector, section[0]);
            let direction = project(projector, section[1]) - start;
            let fraction = (pos - start).dot(direction) / direction.length_sq();
            if !(0.0 < fraction && fraction < 1.0) {
                return None;
            }
            let on_section = start + fraction * direction;
            let distance_sq = pos.distance_sq(on_section);
            (distance_sq <= SECTION_HIT_RADIUS.powi(2)).then_some((
                index + 1,
                on_section,
                distance_sq,
            ))
        })
        .min_by(|(_, _, a), (_, _, b)| a.total_cmp(b))
        .map(|(index, on_section, _)| (index, on_section))
}

pub(super) fn paint(
    painter: &egui::Painter,
    projector: &Projector,
    points: &[(f64, f64)],
    units: UnitSystem,
) {
    let screen_points: Vec<_> = points
        .iter()
        .map(|&point| project(projector, point))
        .collect();
    for section in screen_points.windows(2) {
        let line = [section[0], section[1]];
        painter.line_segment(
            line,
            egui::Stroke::new(4.0, egui::Color32::from_black_alpha(120)),
        );
        painter.line_segment(line, egui::Stroke::new(2.0, RULER_BLUE));
    }
    for &center in &screen_points {
        painter.circle_filled(center, 6.0, egui::Color32::WHITE);
        painter.circle_stroke(center, 6.0, egui::Stroke::new(2.0, RULER_BLUE));
    }
    let mut total_m = 0.0;
    for (section, screen) in points.windows(2).zip(screen_points.windows(2)) {
        let (lat1, lon1) = section[0];
        let (lat2, lon2) = section[1];
        let distance_m = haversine_distance_m(lat1, lon1, lat2, lon2);
        total_m += distance_m;
        super::paint_pill_label(
            painter,
            screen[0].lerp(screen[1], 0.5) - egui::vec2(0.0, 12.0),
            &format_ruler_distance(distance_m, units),
            egui::Color32::WHITE,
        );
    }
    if let [_, _, .., last] = screen_points.as_slice() {
        super::paint_pill_label(
            painter,
            *last + egui::vec2(0.0, 17.0),
            &format!("Total {}", format_ruler_distance(total_m, units)),
            egui::Color32::WHITE,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::{AnchorPress, Edit, capture_anchor, edit, paint};
    use crate::app::{format_ruler_distance, test_frame::RunTestFrame, units::UnitSystem};
    use crate::engine::terrain::haversine_distance_m;
    use eframe::egui;
    use walkers::{Map, MapMemory, Position, Projector};

    const VIEWPORT: egui::Rect =
        egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(800.0, 600.0));
    fn home() -> Position {
        Position::new(-122.336, 47.366)
    }

    struct RulerMap {
        ctx: egui::Context,
        memory: MapMemory,
        points: Vec<(f64, f64)>,
        anchor: Option<AnchorPress>,
    }

    impl RulerMap {
        fn new() -> Self {
            let mut memory = MapMemory::default();
            memory.center_at(home());
            memory.set_zoom(13.0).unwrap();
            let mut map = Self {
                ctx: egui::Context::default(),
                memory,
                points: vec![(47.366, -122.376), (47.366, -122.336), (47.386, -122.281)],
                anchor: None,
            };
            map.frame(vec![]);
            map
        }

        fn project(&self, index: usize) -> egui::Pos2 {
            let (lat, lon) = self.points[index];
            Projector::new(VIEWPORT, &self.memory, home())
                .project(Position::new(lon, lat))
                .to_pos2()
        }

        fn frame(&mut self, events: Vec<egui::Event>) -> (Edit, egui::FullOutput) {
            let mut result = Edit::None;
            let output = self.ctx.run_test_frame(
                egui::RawInput {
                    screen_rect: Some(VIEWPORT),
                    events,
                    ..Default::default()
                },
                |ui| {
                    egui::CentralPanel::default()
                        .frame(egui::Frame::NONE)
                        .show(ui, |ui| {
                            if self.anchor.is_none() {
                                self.anchor = capture_anchor(
                                    ui,
                                    VIEWPORT,
                                    &self.memory,
                                    home(),
                                    &self.points,
                                );
                            }
                            let buttons = if self.anchor.is_some() {
                                egui::DragPanButtons::empty()
                            } else {
                                egui::DragPanButtons::PRIMARY
                            };
                            Map::new(None, &mut self.memory, home())
                                .drag_pan_buttons(buttons)
                                .show(ui, |ui, response, projector, _| {
                                    result = edit(
                                        ui,
                                        response,
                                        projector,
                                        &mut self.points,
                                        &mut self.anchor,
                                        true,
                                    );
                                    paint(
                                        ui.painter(),
                                        projector,
                                        &self.points,
                                        UnitSystem::Metric,
                                    );
                                });
                        });
                },
            );
            (result, output)
        }
    }

    fn button(pos: egui::Pos2, pressed: bool) -> egui::Event {
        egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        }
    }

    #[test]
    fn ruler_click_deletes_and_drag_moves_without_panning() {
        let mut map = RulerMap::new();
        let initial = map.points.clone();
        let anchor = map.project(1);
        let press = anchor + egui::vec2(3.0, 0.0);
        let dragged = press + egui::vec2(20.0, 30.0);
        let first_anchor = map.project(0);

        assert_eq!(map.frame(vec![button(press, true)]).0, Edit::Captured);
        assert_eq!(map.points, initial);
        assert_eq!(
            map.frame(vec![egui::Event::PointerMoved(dragged)]).0,
            Edit::Captured
        );
        assert_eq!(map.frame(vec![button(dragged, false)]).0, Edit::Changed);
        assert_eq!(map.points.len(), 3);
        assert!(map.project(1).distance(anchor + (dragged - press)) < 0.5);
        assert_eq!(map.project(0), first_anchor);

        let moved_anchor = map.project(1);
        let jitter = moved_anchor + egui::vec2(1.0, 1.0);
        assert_eq!(
            map.frame(vec![
                button(moved_anchor, true),
                egui::Event::PointerMoved(jitter),
                button(jitter, false)
            ])
            .0,
            Edit::Changed
        );
        assert_eq!(map.points, vec![initial[0], initial[2]]);
    }

    #[test]
    fn ruler_click_inserts_on_the_section_and_paints_each_leg_distance() {
        let mut map = RulerMap::new();
        let initial = map.points.clone();
        let on_line = map.project(0).lerp(map.project(1), 0.25);
        let click = on_line + egui::vec2(0.0, 4.0);
        let (result, output) = map.frame(vec![button(click, true), button(click, false)]);
        assert_eq!(result, Edit::Changed);
        assert_eq!(map.points.len(), 4);
        assert_eq!(
            [map.points[0], map.points[2], map.points[3]],
            initial.as_slice()
        );
        assert!(map.project(1).distance(on_line) < 0.5);
        let distances: Vec<_> = map
            .points
            .windows(2)
            .map(|leg| haversine_distance_m(leg[0].0, leg[0].1, leg[1].0, leg[1].1))
            .collect();
        let mut expected: Vec<_> = distances
            .iter()
            .map(|&distance| format_ruler_distance(distance, UnitSystem::Metric))
            .collect();
        expected.push(format!(
            "Total {}",
            format_ruler_distance(distances.iter().sum(), UnitSystem::Metric)
        ));
        let labels: Vec<_> = output
            .shapes
            .iter()
            .filter_map(|shape| match &shape.shape {
                egui::Shape::Text(text) => Some(text.galley.job.text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(labels, expected);
    }
}
