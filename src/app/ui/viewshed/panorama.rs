use super::*;
use crate::app::units::UnitSystem;
use egui_plot::{Line, Plot, PlotPoint, Points, Text};

pub(super) fn show(ui: &mut egui::Ui, data: &Viewshed, generation: u64, units: UnitSystem) {
    ui.separator();
    ui.strong("360° horizon");
    ui.small("North 0° · East 90° · South 180° · West 270° · Gaps mean unknown terrain");
    let bin_width = 360. / data.horizon_deg.len() as f64;
    let plot = Plot::new(("viewshed-horizon", generation))
        .height(230.)
        .include_x(0.)
        .include_x(360.)
        .include_y(0.)
        .x_axis_label("Bearing (°)")
        .y_axis_label("Elevation angle (°)");
    plot.show(ui, |plot| {
        let mut segment = Vec::new();
        for i in 0..=data.horizon_deg.len() {
            if let Some(angle) = data.horizon_deg[i % data.horizon_deg.len()] {
                segment.push([i as f64 * bin_width, angle]);
            }
            if (data.horizon_deg[i % data.horizon_deg.len()].is_none() || i == data.horizon_deg.len()) && !segment.is_empty() {
                let points = std::mem::take(&mut segment);
                if points.len() == 1 {
                    plot.points(Points::new("Horizon", points).id(egui::Id::new(("sample", i))));
                } else {
                    plot.line(Line::new("Horizon", points).id(egui::Id::new(("ridge", i))).color(egui::Color32::from_rgb(73, 159, 205)));
                }
            }
        }
        // Every visible station remains a dot. Space labels at screen scale and
        // leave the full list below the plot for coincident sites.
        let mut occupied = Vec::<egui::Rect>::new();
        let mut sites = [Vec::new(), Vec::new()];
        let colors = [egui::Color32::from_rgb(47, 184, 125), egui::Color32::from_rgb(230, 147, 50)];
        for (index, label) in data.labels.iter().enumerate() {
            let kind = usize::from(label.catalog);
            sites[kind].push([label.bearing_deg, label.angle_deg]);
            if occupied.len() >= 32 {
                continue;
            }
            let location = PlotPoint::new(label.bearing_deg, label.angle_deg);
            let screen = plot.screen_from_plot(location);
            if !plot.response().rect.contains(screen) {
                continue;
            }
            let caption: String = label.name.chars().take(18).collect();
            let box_size = egui::vec2(caption.chars().count() as f32 * 8. + 12., 21.);
            let area = egui::Rect::from_center_size(screen, box_size);
            if !occupied.iter().any(|rect| rect.intersects(area)) {
                occupied.push(area);
                plot.text(Text::new("Station", location, caption).id(egui::Id::new(("station", index))).anchor(egui::Align2::CENTER_BOTTOM).color(colors[kind]));
            }
        }
        for (i, points) in sites.into_iter().enumerate() {
            if !points.is_empty() {
                plot.points(Points::new(["Network", "FCC"][i], points).color(colors[i]).radius(3.));
            }
        }
    })
    .response
    .on_hover_text("Zoom or drag to inspect bearings. Double-click to reset. A nearby site can be visible below a more distant ridge.");
    ui.label(format!("{} visible sites · green network · orange FCC locations", data.labels.len()))
        .on_hover_text("Only unclustered FCC locations loaded for the map are included. A license address is not proof of a transmitter.");
    if data.evidence.labels_truncated {
        ui.colored_label(
            ui.visuals().warn_fg_color,
            "Showing the first 2,000 visible sites. Reduce the radius for a smaller set.",
        );
    }
    let row_height = ui.text_style_height(&egui::TextStyle::Body);
    egui::ScrollArea::vertical().max_height(120.).show_rows(
        ui,
        row_height,
        data.labels.len(),
        |ui, range| {
            for entry in &data.labels[range] {
                ui.label(format!(
                    "{:05.1}° · {:+.2}° · {} · {} {}",
                    entry.bearing_deg,
                    entry.angle_deg,
                    units.distance(entry.distance_m),
                    if entry.catalog { "FCC" } else { "Network" },
                    entry.name
                ))
                .on_hover_text(
                    "Bearing clockwise from north, elevation angle, distance and site label.",
                );
            }
        },
    );
}
