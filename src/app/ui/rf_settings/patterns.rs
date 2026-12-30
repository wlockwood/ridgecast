//! A bounded, session-local shelf. Each editor owns its current assignment
//! and preview selection. Removing a shelf entry never changes the network.
use super::*;
use egui::{Color32, Pos2, Stroke, Vec2};

const LIMIT: usize = 64;

#[derive(Clone, Default)]
struct Library(Vec<Arc<MeasuredAntennaPattern>>);

impl Library {
    fn remember(&mut self, pattern: Arc<MeasuredAntennaPattern>) {
        self.0.retain(|p| p != &pattern);
        self.0.insert(0, pattern);
        self.0.truncate(LIMIT);
    }
}

fn shelf() -> egui::Id {
    egui::Id::new("session_pattern_library")
}

pub(super) fn remember(ui: &egui::Ui, pattern: Arc<MeasuredAntennaPattern>) {
    ui.ctx().data_mut(|data| {
        data.get_temp_mut_or_default::<Library>(shelf())
            .remember(pattern)
    });
}

pub(super) fn library(ui: &mut egui::Ui, assignment: &mut Option<Arc<MeasuredAntennaPattern>>) {
    let id = ui.make_persistent_id("pattern_library");
    let mut open = ui
        .ctx()
        .data_mut(|data| data.get_temp::<bool>(id))
        .unwrap_or(false);
    if ui
        .button("Pattern library…")
        .on_hover_text(
            "Compare measured azimuth cuts and assign a pattern from this session to this editor.",
        )
        .clicked()
    {
        open = true;
        if let Some(pattern) = assignment {
            remember(ui, pattern.clone());
        }
    }
    if !open {
        return;
    }
    let mut library = ui
        .ctx()
        .data_mut(|data| data.get_temp::<Library>(shelf()))
        .unwrap_or_default();
    let mut selected = ui
        .ctx()
        .data_mut(|data| data.get_temp::<Arc<MeasuredAntennaPattern>>(id.with("choice")))
        .filter(|p| library.0.iter().any(|item| Arc::ptr_eq(item, p)))
        .or_else(|| library.0.first().cloned());
    let mut applied = false;
    egui::Window::new("Pattern library").id(id.with("window")).open(&mut open)
        .default_width(350.).vscroll(true).show(ui.ctx(), |ui| {
        ui.label("Keeps the last 64 patterns for this session. Saved networks keep assigned copies.");
        if library.0.is_empty() {
            ui.label("Use Import measured cuts (experimental) in the antenna editor to add a pattern.");
            return;
        }
        egui::ScrollArea::vertical().max_height(108.).id_salt("entries").show(ui, |ui| {
            for item in &library.0 {
                let active = selected.as_ref().is_some_and(|p| Arc::ptr_eq(p,item));
                if ui.selectable_label(active, &item.name)
                    .on_hover_text(format!("Preview {} azimuth and {} elevation samples. Choose Assign to change the editor.",item.azimuth.len(),item.elevation.len())).clicked() {
                    selected = Some(item.clone());
                }
            }
        });
        let Some(item) = selected.clone() else { return; };
        ui.label(format!("{} azimuth and {} elevation samples",item.azimuth.len(),item.elevation.len()));
        let (area,response) = ui.allocate_exact_size(Vec2::splat(210.),egui::Sense::hover());
        draw(ui,area.center(),96.,&item,0.);
        response.on_hover_text("Azimuth cut with the antenna facing up. Angle increases clockwise. Rings mark 0, −10, −20 and −30 dB from the outside in.");
        ui.small("Azimuth • 0° up • 10 dB per ring • center ≤ −40 dB");
        ui.horizontal(|ui|{
            if ui.button("Assign").on_hover_text("Use this measured response here. Rated gain and antenna orientation stay unchanged.").clicked() {
                *assignment=Some(item.clone());
                applied=true;
            }
            if ui.button("Forget").on_hover_text("Remove this entry from the session library. All node and system assignments stay intact.").clicked() {
                library.0.retain(|other| !Arc::ptr_eq(other,&item));
                selected=library.0.first().cloned();
                ui.ctx().data_mut(|data|data.insert_temp(shelf(),library.clone()));
            }
        });
    });
    ui.ctx().data_mut(|data| {
        data.insert_temp(id, open && !applied);
        if open
            && !applied
            && let Some(selected) = selected
        {
            data.insert_temp(id.with("choice"), selected);
        } else {
            data.remove::<Arc<MeasuredAntennaPattern>>(id.with("choice"));
        }
    });
}

// Retain each measurement, even a deep null between integer degrees.
// Interpolate sparse sectors in dB so a flat pattern draws a circle.
fn polar(pattern: &MeasuredAntennaPattern, azimuth: f64) -> Vec<Vec2> {
    let mut points = Vec::with_capacity(pattern.azimuth.len() + 180);
    for (a, b) in pattern
        .azimuth
        .iter()
        .zip(pattern.azimuth.iter().cycle().skip(1))
    {
        let delta = (b.angle_deg - a.angle_deg).rem_euclid(360.);
        let steps = (delta / 2.).ceil() as usize;
        for i in 0..steps {
            let t = i as f64 / steps as f64;
            let angle = (azimuth + a.angle_deg + t * delta).to_radians();
            let gain = a.relative_gain_db + t * (b.relative_gain_db - a.relative_gain_db);
            let radius = (1. + gain / 40.).clamp(0., 1.) as f32;
            points.push(Vec2::new(angle.sin() as f32, -angle.cos() as f32) * radius);
        }
    }
    points
}

pub(crate) fn draw(
    ui: &egui::Ui,
    center: Pos2,
    radius: f32,
    pattern: &MeasuredAntennaPattern,
    azimuth: f64,
) {
    if !azimuth.is_finite()
        || !ui.is_rect_visible(egui::Rect::from_center_size(
            center,
            Vec2::splat(radius * 2.),
        ))
    {
        return;
    }
    let paint = ui.painter();
    for ring in 1..=4 {
        paint.circle_stroke(
            center,
            radius * ring as f32 / 4.,
            Stroke::new(1., Color32::from_black_alpha(105)),
        );
    }
    let points = polar(pattern, azimuth)
        .into_iter()
        .map(|v| center + v * radius)
        .collect::<Vec<_>>();
    if points.len() >= 3 {
        paint.add(egui::Shape::closed_line(
            points.clone(),
            Stroke::new(4., Color32::from_black_alpha(185)),
        ));
        paint.add(egui::Shape::closed_line(
            points,
            Stroke::new(2., Color32::from_rgb(255, 181, 43)),
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn example() -> Arc<MeasuredAntennaPattern> {
        Arc::new(crate::graph::antenna_pattern::parse_pattern_csv(
            b"cut,angle_deg,relative_gain_db\nazimuth,0,0\nazimuth,0.1,-55\nazimuth,90,-20\nazimuth,180,-10\n",
            "test",&AtomicBool::new(false)).unwrap())
    }
    #[test]
    fn eastward_beam_preserves_narrow_null_and_sidelobe() {
        let points = polar(&example(), 90.);
        assert!((points[0] - Vec2::X).length() < 1e-5);
        assert_eq!(points[1], Vec2::ZERO);
        assert!(points.iter().any(|p| (*p - Vec2::Y * 0.5).length() < 1e-5));
    }
    #[test]
    fn library_deduplicates_equal_cuts_and_eviction_preserves_assignments() {
        let mut shelf = Library::default();
        let assigned = example();
        shelf.remember(assigned.clone());
        shelf.remember(example());
        assert_eq!(shelf.0.len(), 1);
        for n in 0..LIMIT {
            let mut other = assigned.clone();
            Arc::make_mut(&mut other).name = n.to_string();
            shelf.remember(other);
        }
        assert_eq!(shelf.0.len(), LIMIT);
        assert!(!shelf.0.contains(&assigned));
        assert_eq!(assigned.name, "test");
    }
}
