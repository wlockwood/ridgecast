use eframe::egui;

pub(super) fn layout(ui: &mut egui::Ui, max_width: f32) {
    let viewport_width = ui.ctx().content_rect().width();
    ui.set_width((viewport_width - 24.0).clamp(1.0, max_width));
    ui.spacing_mut().item_spacing = egui::vec2(12.0, 4.0);
    ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Wrap);
}

pub(super) fn section(ui: &mut egui::Ui, heading: &str) {
    ui.add_space(2.0);
    ui.separator();
    ui.strong(heading);
}

pub(super) fn row(
    ui: &mut egui::Ui,
    label: &str,
    value: impl Into<egui::RichText>,
) -> egui::Response {
    row_with_detail(ui, label, value, None)
}

pub(super) fn row_with_detail(
    ui: &mut egui::Ui,
    label: &str,
    value: impl Into<egui::RichText>,
    detail: Option<&str>,
) -> egui::Response {
    let label_width = (ui.available_width() * 0.42).min(116.0);
    ui.horizontal_top(|ui| {
        let label = ui
            .allocate_ui_with_layout(
                egui::vec2(label_width, 0.0),
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    ui.set_width(label_width);
                    ui.label(label)
                },
            )
            .inner;
        let value = ui
            .vertical(|ui| {
                let response = ui.strong(value);
                match detail {
                    Some(detail) => response.union(ui.small(detail)),
                    None => response,
                }
            })
            .inner;
        label.union(value)
    })
    .inner
}
