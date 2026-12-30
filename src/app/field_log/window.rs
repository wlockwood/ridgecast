use super::*;
use egui_plot::{Bar, BarChart, Line, Plot, Points};

enum Action {
    Load,
    Compare,
    Apply(usize),
    Clear,
}
impl RidgeCastApp {
    pub(in crate::app) fn show_field_log(&mut self, ctx: &egui::Context) {
        if !self.field_log.open {
            return;
        }
        let selected = &self.selection.selected_nodes;
        let fallback = selected
            .iter()
            .next()
            .copied()
            .filter(|_| selected.len() == 1);
        let writable = self.can_edit_shared_catalog() && !self.is_online_network();
        let mut open = true;
        let mut action = None;
        egui::Window::new("Drive Test (experimental)")
            .default_width(530.)
            .vscroll(true)
            .open(&mut open)
            .show(ctx, |ui| {
                action = self.field_log.controls(ui, writable, fallback);
            });
        self.field_log.open = open;
        match action {
            Some(Action::Load) => self.field_log.load(ctx),
            Some(Action::Compare) => self.compare_field(ctx, fallback),
            Some(Action::Apply(i)) => self.prepare_correction(ctx, i),
            Some(Action::Clear) => {
                self.field_log.reset();
                self.field_log.open = true;
            }
            None => {}
        }
    }
}
impl State {
    fn controls(
        &mut self,
        ui: &mut egui::Ui,
        writable: bool,
        fallback: Option<u32>,
    ) -> Option<Action> {
        ui.label("Compare logged signals with the coverage test receiver at each position. Only cached paths are used.");
        ui.label(&self.status);
        if self.job.is_some() {
            if ui
                .button("Cancel")
                .on_hover_text("Discard this job. Close the file picker if it is still open.")
                .clicked()
            {
                self.cancel();
                self.status = "Canceled.".into();
            }
            return None;
        }
        let mut action = None;
        ui.horizontal(|ui| {
            if ui.button("Import CSV or GPX…").on_hover_text("Choose a UTF-8 file of up to 8 MiB and 25,000 readings. These observations stay in memory.").clicked() {
                action = Some(Action::Load);
            }
            if self.table.is_some() && ui.button("Clear log").on_hover_text("Forget this log and its map points. Saved system corrections remain in effect.").clicked() {
                action = Some(Action::Clear);
            }
        });
        let (Some(table), Some(request)) = (&self.table, &mut self.request) else {
            return action;
        };
        ui.strong(format!("{} readings", table.rows.len()));
        let old = *request;
        columns(ui, table, request);
        if let Some(id) = fallback {
            ui.label(format!(
                "Rows without a source use selected node #{id} on the next run."
            ));
        } else {
            ui.label(
                "Select one transmitting node on the map to include rows without a source ID.",
            );
        }
        let ready =
            request
                .mapping
                .validate(table.headers.len())
                .and_then(|_| match request.metric {
                    Metric::Rssi if request.mapping.rssi.is_none() => {
                        Err("Choose the RSSI column.".into())
                    }
                    Metric::Snr if request.mapping.snr.is_none() => {
                        Err("Choose the SNR column.".into())
                    }
                    _ if request.mapping.source.is_none() && fallback.is_none() => {
                        Err("Choose a source column or select one node.".into())
                    }
                    _ => Ok(()),
                });
        if ui
            .add_enabled(ready.is_ok(), egui::Button::new("Compare"))
            .on_hover_text("Model each path using the network frequency, source radio and coverage receiver. No missing tiles are downloaded.")
            .on_disabled_hover_text(ready.as_ref().err().cloned().unwrap_or_default())
            .clicked()
        {
            action = Some(Action::Compare);
        }
        if let Err(e) = ready {
            ui.small(e);
        }
        if old.metric != request.metric
            || old.mapping != request.mapping
            || old.noise_floor_dbm != request.noise_floor_dbm
        {
            self.clear_result();
            self.status = "Inputs changed. Compare again.".into();
        }
        if let Some(report) = &self.report {
            ui.separator();
            if let Some(i) = diagnostics(ui, report, &mut self.overlay, writable) {
                action = Some(Action::Apply(i));
            }
        }
        action
    }
}
fn columns(ui: &mut egui::Ui, table: &Table, req: &mut Request) {
    let m = &mut req.mapping;
    egui::Grid::new("field-columns").show(ui, |ui| {
        for (label, field, help) in [
            ("Latitude", &mut m.latitude, "WGS84 decimal degrees north."),
            (
                "Longitude",
                &mut m.longitude,
                "WGS84 decimal degrees east. West is negative.",
            ),
            ("RSSI", &mut m.rssi, "Received signal strength in dBm."),
            (
                "SNR",
                &mut m.snr,
                "Signal above the receiver noise floor in dB.",
            ),
            (
                "Source ID",
                &mut m.source,
                "Numeric RidgeCast node ID of the transmitter.",
            ),
            (
                "Time",
                &mut m.timestamp,
                "Optional timestamp to show on map hover.",
            ),
        ] {
            ui.label(label);
            egui::ComboBox::from_id_salt(label)
                .selected_text(
                    field
                        .and_then(|i| table.headers.get(i))
                        .map_or("Unmapped", String::as_str),
                )
                .show_ui(ui, |ui| {
                    ui.selectable_value(field, None, "Unmapped")
                        .on_hover_text("Leave this field unused.");
                    for (idx, name) in table.headers.iter().enumerate() {
                        ui.selectable_value(field, Some(idx), name)
                            .on_hover_text(help);
                    }
                })
                .response
                .on_hover_text(help);
            if let Some(cell) = field.and_then(|i| table.rows.first()?.get(i)) {
                ui.add(egui::Label::new(cell).truncate())
                    .on_hover_text("First row sample");
            }
            ui.end_row();
        }
    });
    ui.horizontal(|ui| {
        for metric in [Metric::Rssi, Metric::Snr] {
            ui.radio_value(&mut req.metric, metric, metric.unit()).on_hover_text("Use this measurement for the comparison and calibration.");
        }
        if req.metric == Metric::Snr {
            ui.add(egui::DragValue::new(&mut req.noise_floor_dbm).range(-250.0..=0.).prefix("Noise ").suffix(" dBm"))
                .on_hover_text("Enter the actual receiver noise floor. RidgeCast subtracts it from predicted RSSI. An incorrect value biases the fit.");
        }
    });
}
fn diagnostics(
    ui: &mut egui::Ui,
    report: &Comparison,
    overlay: &mut bool,
    writable: bool,
) -> Option<usize> {
    let stats = &report.stats;
    if let Some(id) = report.request.fallback_source {
        ui.small(format!("Fallback source for this run · #{id}"));
    }
    for (reason, n) in report.excluded.iter().take(10) {
        ui.label(format!("Excluded {n} · {reason}"));
    }
    if stats.count == 0 {
        ui.label(
            "No comparable paths. Check source IDs and prepare local terrain and clutter data.",
        );
        return None;
    }
    ui.strong(format!(
        "{} paths · bias {:+.2} · RMSE {:.2} · scatter {:.2} dB",
        stats.count,
        stats.bias_db,
        stats.rmse_db(),
        stats.scatter_db()
    ));
    ui.checkbox(overlay, "Map residuals · red below −3 dB, green within ±3, blue above +3")
        .on_hover_text("Observed minus predicted. Green is close. Red means weaker than expected. Close the window to inspect points on the 2D map.");
    if stats.count > 1500 {
        ui.small("Map and scatter show up to 1,500 readings. Summary and histogram include every comparable path.");
    }
    let mut low = f64::INFINITY;
    let mut high = f64::NEG_INFINITY;
    let points: Vec<_> = report
        .preview()
        .map(|s| {
            low = low.min(s.predicted).min(s.observed);
            high = high.max(s.predicted).max(s.observed);
            [s.predicted, s.observed]
        })
        .collect();
    Plot::new("field-scatter")
        .height(180.)
        .x_axis_label(format!("Predicted {}", report.request.metric.unit()))
        .y_axis_label("Observed")
        .show(ui, |p| {
            p.line(Line::new(
                "Exact agreement",
                vec![[low - 1., low - 1.], [high + 1., high + 1.]],
            ));
            p.points(Points::new("Readings", points).radius(2.5));
        })
        .response
        .on_hover_text(
            "The diagonal marks perfect agreement. Readings below it were weaker than expected.",
        );
    Plot::new("field-errors")
        .height(155.)
        .x_axis_label("Observed − predicted (dB)")
        .y_axis_label("Count")
        .show(ui, |p| {
            p.bar_chart(BarChart::new(
                "Residual",
                report
                    .bins
                    .iter()
                    .enumerate()
                    .map(|(i, n)| Bar::new(i as f64 - 20., *n as f64))
                    .collect(),
            ));
        })
        .response
        .on_hover_text("One-dB bins. The end bars also count readings outside ±20 dB.");
    if report.systems.is_empty() {
        ui.label("Assign a saved radio system to a source to fit its offset.");
        return None;
    }
    ui.label("Optional calibration affects every transmitter using this system. Check the noise floor and validate on a separate drive. Physical power is unchanged.");
    let mut apply = None;
    egui::ScrollArea::vertical().max_height(160.).show_rows(ui, 26., report.systems.len(), |ui, range| {
        for i in range {
            let item = &report.systems[i];
            ui.horizontal(|ui| {
                ui.label(format!("{} · {} samples · {:+.2} dB", item.name, item.stats.count, item.stats.bias_db));
                match item.proposed() {
                    Ok(value) => {
                        if ui
                            .add_enabled(writable, egui::Button::new(format!("Set offset to {:+.2} dB", value.value())))
                            .on_hover_text("Add this system’s mean residual to its current correction. This changes predictions for all its sites and can be undone.")
                            .on_disabled_hover_text("Apply corrections on a writable local network.")
                            .clicked()
                        {
                            apply = Some(i);
                        }
                    }
                    Err(e) => {
                        ui.label(e);
                    }
                }
            });
        }
    });
    apply
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::test_frame::RunTestFrame;
    #[test]
    fn mapping_and_plots_render_without_mutating_the_log() {
        let table = Table {
            headers: vec!["lat".into(), "lon".into(), "rssi".into()],
            rows: vec![vec!["43".into(), "-74".into(), "-76".into()]],
        };
        let mapping = Mapping::guess(&table);
        let req = Request {
            mapping,
            metric: Metric::Rssi,
            noise_floor_dbm: -100.,
            fallback_source: Some(1),
        };
        let report = Comparison {
            request: req,
            samples: vec![crate::analysis::field::Sample {
                source: 1,
                lat: 43.,
                lon: -74.,
                timestamp: None,
                observed: -76.,
                predicted: -76.,
            }],
            excluded: Default::default(),
            systems: vec![],
            stats: {
                let mut stats = crate::analysis::field::Stats::default();
                stats.count = 1;
                stats
            },
            bins: [0; 41],
        };
        let mut state = State {
            request: Some(req),
            table: Some(Arc::new(table)),
            report: Some(Arc::new(report)),
            overlay: true,
            ..Default::default()
        };
        let output = egui::Context::default().run_test_frame(Default::default(), |ui| {
            assert!(state.controls(ui, true, Some(1)).is_none());
        });
        assert!(!output.shapes.is_empty());
        assert_eq!(state.preview().unwrap().request.mapping, mapping);
        state.reset();
        assert!(state.preview().is_none());
    }
}
