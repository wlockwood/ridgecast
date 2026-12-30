//! Coordination record editor and conflict table.
use super::drag_value;
use crate::{
    analysis::repeater_conflicts::Conflicts,
    graph::repeater::{Access, MAX_HZ, Repeater},
};

pub(super) fn editor(
    ui: &mut egui::Ui,
    local: &mut Option<Repeater>,
    inherited: Option<Repeater>,
    frequency_mhz: f64,
) -> bool {
    let before = *local;
    let mut enabled = local.is_some();
    if ui
        .checkbox(&mut enabled, "Local repeater record")
        .on_hover_text("Add coordination data for conflict screening and CHIRP export. Clearing the record restores any system assignment. Network propagation frequency stays unchanged.")
        .changed()
    {
        let hz = ((frequency_mhz * 1e6).round() as u64).clamp(1, MAX_HZ);
        *local = enabled.then(|| inherited.unwrap_or(Repeater { output_hz: hz, input_hz: hz, access: Access::Open }));
    }
    if let Some(channel) = local {
        ui.small("Directory only • output is the subscriber's receive frequency");
        egui::Grid::new("repeater_record").show(ui, |ui| {
            let mut output = channel.output_mhz();
            ui.label("Output MHz");
            if ui
                .add(super::mhz_input(&mut output).range(0.000001..=100000.))
                .on_hover_text("Repeater transmit frequency. The input frequency stays fixed when you change this.")
                .changed()
            {
                channel.output_hz = (output * 1e6).round() as u64;
            }
            let mut input = channel.input_mhz();
            ui.end_row();
            ui.label("Input MHz");
            if ui.add(super::mhz_input(&mut input).range(0.000001..=100000.)).on_hover_text("Repeater receive frequency. A subscriber transmits here.").changed() {
                channel.input_hz = (input * 1e6).round() as u64;
            }
            ui.end_row();
            let mut shift = channel.input_mhz() - channel.output_mhz();
            ui.label("Signed offset MHz");
            if ui
                .add(super::mhz_input(&mut shift).range((0.000001 - output)..=(100000. - output)))
                .on_hover_text("Input minus output. Changing the offset adjusts input frequency. Use zero for simplex.")
                .changed()
            {
                channel.input_hz = (((output + shift) * 1e6).round() as u64).clamp(1, MAX_HZ);
            }
            ui.end_row();
            access_fields(ui,&mut channel.access);
        });
    } else if let Some(channel) = inherited {
        ui.label(format!(
            "Inherited {:.6} out / {:.6} in • {}",
            channel.output_mhz(),
            channel.input_mhz(),
            channel.access.label()
        ));
    }
    before != *local
}

pub(super) fn report(ui: &mut egui::Ui, r: &Conflicts, names: &[String], key: egui::Id) {
    ui.label(format!(
        "{} repeaters • {} co-channel pairs by direction • {} possible conflicts",
        r.repeaters,
        r.comparisons,
        r.rows.len()
    ));
    ui.label(format!(
        "Grid at {} MHz, margin ≥ {:.1} dB. {} comparisons used distance alone (≤ {:.1} km).",
        r.frequency_mhz, r.margin_db, r.distance_checks, r.fallback_km
    ));
    ui.small("Grid overlap uses current network predictions. Unmeasured areas can hide conflicts. Different access codes do not separate RF signals.");
    let range = super::analysis_panel::analysis_result_page(ui, key, r.rows.len());
    egui::Grid::new("repeater_conflicts").striped(true).show(ui, |ui| {
        for heading in ["A", "B", "MHz", "Access A / B", "Evidence"] {
            ui.strong(heading);
        }
        ui.end_row();
        for ix in range {
            let row = &r.rows[ix];
            for site in row.sites {
                ui.label(names.get(site as usize).map_or("?", String::as_str));
            }
            ui.label(format!("{} {:.6}", if row.output { "Out" } else { "In" }, row.channel_hz as f64 / 1e6));
            let [a, b] = row.access;
            let text = format!("{} / {}", a.label(), b.label());
            if a.shared(b) {
                ui.colored_label(ui.visuals().warn_fg_color, format!("⚠ {text}")).on_hover_text("Same access or open analog squelch. Check the actual input and output tones.");
            } else {
                ui.label(text);
            }
            ui.label(format!("{} • {:.1} km", if row.shared_cell.is_some() { "Grid overlap" } else { "Distance only" }, row.distance_km));
            ui.end_row();
        }
    });
}

pub(super) fn csv(r: &Conflicts) -> String {
    use std::fmt::Write;
    // Fields contain only numeric values, fixed labels and formatted codes.
    let mut result = String::from(
        "node_a,node_b,direction,mhz,access_a,access_b,shared_access,distance_km,evidence,network_mhz,minimum_margin_db,fallback_km\n",
    );
    for row in &r.rows {
        let [a, b] = row.access;
        let _ = writeln!(
            result,
            "{},{},{},{:.6},{},{},{},{:.3},{},{},{},{}",
            row.ids[0],
            row.ids[1],
            if row.output { "output" } else { "input" },
            row.channel_hz as f64 / 1e6,
            a.label(),
            b.label(),
            a.shared(b),
            row.distance_km,
            if row.shared_cell.is_some() {
                "overlap"
            } else {
                "distance"
            },
            r.frequency_mhz,
            r.margin_db,
            r.fallback_km
        );
    }
    result
}

pub(super) fn access_fields(ui: &mut egui::Ui, access: &mut Access) {
    ui.label("Access");
    egui::ComboBox::from_id_salt("repeater_access")
                .selected_text(access.label())
                .show_ui(ui, |ui| {
                    for (name, example) in [("Open", Access::Open), ("CTCSS", Access::Ctcss(885)), ("DCS", Access::Dcs(23)), ("DMR", Access::Dmr(1)), ("P25", Access::P25(0x293))] {
                        let active = std::mem::discriminant(access) == std::mem::discriminant(&example);
                        if ui.selectable_label(active, name).on_hover_text("Choose one access method for this channel. Adjust its code below.").clicked() && !active {
                            *access = example;
                        }
                    }
                })
                .response
                .on_hover_text("Input access method. Different tones can reduce unintended opening but do not prevent interference.");
    ui.end_row();
    match access {
        Access::Open => return,
        Access::Ctcss(t) => {
            ui.label("CTCSS Hz");
            let mut value = f64::from(*t) / 10.;
            if ui
                .add(
                    drag_value(&mut value)
                        .range(50.1..=299.9)
                        .speed(0.1)
                        .fixed_decimals(1),
                )
                .on_hover_text(
                    "Analog access tone in Hz, to the nearest tenth. Verify support on your radio.",
                )
                .changed()
            {
                *t = (value * 10.).round() as u16;
            }
        }
        Access::Dcs(code) => {
            ui.label("DCS code");
            // Keep all three displayed digits octal while moving through the codes.
            let mut value = (*code / 100) * 64 + (*code / 10 % 10) * 8 + *code % 10;
            if ui
                .add(
                    drag_value(&mut value)
                        .range(0..=511)
                        .custom_formatter(|n, _| format!("{:03o}", n as u16))
                        .custom_parser(|s| u16::from_str_radix(s.trim(), 8).ok().map(f64::from)),
                )
                .on_hover_text("Three octal digits 000–777. CHIRP export assumes normal polarity.")
                .changed()
            {
                *code = value / 64 * 100 + value / 8 % 8 * 10 + value % 8;
            }
        }
        Access::Dmr(code) => {
            ui.label("Color code");
            ui.add(drag_value(code).range(0..=15)).on_hover_text(
                "DMR color code from 0 to 15. CHIRP receives this as a comment only.",
            );
        }
        Access::P25(code) => {
            ui.label("NAC (hex)");
            ui.add(drag_value(code).range(0..=4095).hexadecimal(3, false, true)).on_hover_text("P25 network access code in hexadecimal from 000 to FFF. Exported as a comment.");
        }
    }
    ui.end_row();
}
