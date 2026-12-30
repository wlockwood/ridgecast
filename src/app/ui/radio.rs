//! System timing inputs and the shared, session-only advisory screen.
use super::drag_value;
use crate::analysis::radio_check::RadioCheck;
use crate::graph::{
    lora::{BANDWIDTHS, LoRaPhy},
    models::{NodeProfile, SystemProfile},
    regulatory::{Region, Screen, Service},
};

pub(super) fn lora_ui(ui: &mut egui::Ui, phy: &mut Option<LoRaPhy>) -> bool {
    let before = *phy;
    let mut enabled = phy.is_some();
    if ui
        .checkbox(&mut enabled, "LoRa packet timing")
        .on_hover_text("Use this system's transmitter airtime in latency routing and radio checks. This does not change link budgets or receiver bandwidth.")
        .changed()
    {
        *phy = enabled.then_some(LoRaPhy::MESHTASTIC);
    }
    if let Some(packet) = phy {
        ui.horizontal_wrapped(|ui| {
            for (name, settings) in [("Meshtastic Long Fast", LoRaPhy::MESHTASTIC), ("MeshCore narrow", LoRaPhy::MESHCORE)] {
                if ui
                    .button(name)
                    .on_hover_text(format!(
                        "Set SF{}, {} kHz, coding 4/{} and {} preamble symbols. Keep packet size, traffic, delays and hop limit.",
                        settings.spreading_factor,
                        settings.bandwidth_hz as f64 / 1000.,
                        settings.coding_denominator,
                        settings.preamble_symbols
                    ))
                    .clicked()
                {
                    *packet = LoRaPhy {
                        payload_bytes: packet.payload_bytes,
                        transmissions_per_hour: packet.transmissions_per_hour,
                        hop_limit: packet.hop_limit,
                        extra_delay_ms: packet.extra_delay_ms,
                        ..settings
                    };
                }
            }
        });
        egui::Grid::new("timing").show(ui, |ui| {
            ui.label("Spreading factor");
            ui.add(drag_value(&mut packet.spreading_factor).range(7..=12)).on_hover_text("Chips per symbol grow as 2 to the power SF. Higher values take longer on air.");
            ui.end_row();
            ui.label("Bandwidth");
            let label = |hz| format!("{} kHz", f64::from(hz) / 1000.);
            egui::ComboBox::from_id_salt("lora_bw")
                .selected_text(label(packet.bandwidth_hz))
                .show_ui(ui, |ui| {
                    for hz in BANDWIDTHS {
                        ui.selectable_value(&mut packet.bandwidth_hz, hz, label(hz)).on_hover_text("Wider modulation shortens each symbol and may cross a sub-band edge.");
                    }
                })
                .response
                .on_hover_text("LoRa modulation width used for timing and advisory band edges. Receiver noise bandwidth is separate.");
            ui.end_row();
            ui.label("Coding rate");
            ui.add(drag_value(&mut packet.coding_denominator).range(5..=8).prefix("4/")).on_hover_text("A larger denominator adds error correction and airtime.");
            ui.end_row();
            ui.label("Preamble symbols");
            ui.add(drag_value(&mut packet.preamble_symbols).range(6..=65535)).on_hover_text("Configured preamble. RidgeCast adds 4.25 synchronization symbols.");
            ui.end_row();
            ui.label("Payload bytes");
            ui.add(drag_value(&mut packet.payload_bytes).range(1..=255))
                .on_hover_text("Count all bytes sent to the modem including protocol overhead. Explicit LoRa header and payload CRC are added separately.");
            ui.end_row();
            ui.label("Transmissions/hour");
            ui.add(drag_value(&mut packet.transmissions_per_hour).range(0..=3600000))
                .on_hover_text("Per radio, include forwarded packets and retries. Each transmission uses this packet size. Zero models a silent transmitter.");
            ui.end_row();
            ui.label("Hop limit");
            ui.add(drag_value(&mut packet.hop_limit).range(1..=255))
                .on_hover_text("Maximum directed transmissions from this source, including the first. Used for warnings only. Convert relay-only limits before entering.");
            ui.end_row();
            ui.label("Extra delay per hop");
            ui.add(drag_value(&mut packet.extra_delay_ms).range(0..=3600000).suffix(" ms"))
                .on_hover_text("Add typical processing or waiting time to each outgoing hop. Waiting does not use airtime.");
            ui.end_row();
        });
        if let (Some(ms), Some(duty)) = (packet.airtime_ms(), packet.duty_percent()) {
            ui.label(format!("{ms:.3} ms on air • {duty:.3}% duty per radio"));
        }
    }
    before != *phy
}

const DISCLAIMER: &str = "Advisory — verify with your regulator";

fn screen_id() -> egui::Id {
    egui::Id::new("regional_screen")
}
pub(super) fn screen(ctx: &egui::Context) -> Screen {
    ctx.data_mut(|data| data.get_temp::<Screen>(screen_id()))
        .unwrap_or_default()
}

pub(super) fn selector(ui: &mut egui::Ui) -> Screen {
    let mut choice = screen(ui.ctx());
    ui.horizontal_wrapped(|ui| {
        ui.label("Region");
        for region in [Region::None, Region::Us, Region::Eu] {
            ui.selectable_value(&mut choice.region, region, region.label()).on_hover_text(match region {
                Region::None => "Turn off regional warnings. EIRP and ERP remain visible.",
                Region::Us => "Check a selected US service. Verify license, equipment approval and channel conditions separately.",
                Region::Eu => "Screen selected EU non-specific short-range device bands for peak ERP and duty cycle. Check national rules.",
            });
        }
    });
    if choice.region == Region::Us {
        egui::ComboBox::from_label("US service")
            .selected_text(choice.service.label())
            .show_ui(ui, |ui| {
                for service in Service::ALL {
                    ui.selectable_value(&mut choice.service, service, service.label())
                        .on_hover_text("Select the actual service and station class. Each service uses different channels and power limits.");
                }
            })
            .response
            .on_hover_text("Pick the applicable US rule. Only this screening assumption changes.");
    }
    ui.ctx()
        .data_mut(|data| data.insert_temp(screen_id(), choice));
    choice
}

pub(super) fn badge(
    ui: &mut egui::Ui,
    node: &NodeProfile,
    system: &SystemProfile,
    frequency: f64,
    experimental: bool,
) {
    let resolved = node.resolve(Some(system));
    if !experimental {
        ui.label(format!("Peak EIRP {:.2} dBm • ERP {:.2} dBm", resolved.eirp(), resolved.erp_dbm()))
            .on_hover_text("Transmitter output plus rated peak antenna gain minus system loss. ERP references a half-wave dipole and is 2.15 dB lower.");
        return;
    }
    let choice = selector(ui);
    let advice = choice.evaluate(&resolved, resolved.radio.mhz(frequency), system.lora);
    ui.label(format!("Peak EIRP {:.2} dBm • ERP {:.2} dBm", resolved.eirp(), resolved.erp_dbm()))
        .on_hover_text("Transmitter output plus rated peak antenna gain minus system loss. ERP references a half-wave dipole and is 2.15 dB lower.");
    if choice.region != Region::None {
        ui.strong(DISCLAIMER);
        if advice.warning {
            ui.colored_label(ui.visuals().warn_fg_color, format!("⚠ {}", advice.message));
        } else {
            ui.label(advice.message);
        }
    }
}

fn rule(screen: Screen) -> &'static str {
    match screen.region {
        Region::None => "Off",
        Region::Eu => "Non-specific SRD",
        Region::Us => screen.service.label(),
    }
}

pub(super) fn report_ui(ui: &mut egui::Ui, result: &RadioCheck, names: &[String], key: egui::Id) {
    ui.strong(DISCLAIMER);
    ui.label(format!(
        "Project {} MHz • {} • {}",
        result.frequency_mhz,
        result.screen.region.label(),
        rule(result.screen)
    ));
    if screen(ui.ctx()) != result.screen {
        ui.colored_label(
            ui.visuals().warn_fg_color,
            "The region or service changed. Run Radio Checks again.",
        );
    }
    ui.label(format!("Busiest carrier utilization {:.3}% • {} radios with unknown traffic excluded", result.utilization_percent, result.missing_traffic))
        .on_hover_text("Highest sum of configured transmitter airtime among center frequencies. Tones share airtime. Over 100% means more airtime was requested than exists. Spatial reuse and collisions are omitted.");
    if let Some(target) = result.target {
        ui.label(format!(
            "Fewest transmissions to {} under the margin policy",
            names.get(target as usize).map_or("?", String::as_str)
        ));
    } else {
        ui.label("For hop counts, calculate links and select one destination before running.");
    }
    let indices = super::analysis_panel::analysis_result_page(ui, key, result.rows.len());
    egui::Grid::new("radio_rows").striped(true).show(ui, |ui| {
        for title in [
            "Radio",
            "Hops / limit",
            "Air ms",
            "Duty %",
            "EIRP / ERP dBm",
            "Advisory",
        ] {
            ui.strong(title);
        }
        ui.end_row();
        for i in indices {
            let row = &result.rows[i];
            ui.label(format!(
                "{}\n{} MHz",
                names.get(i).map_or("?", String::as_str),
                row.frequency_mhz
            ));
            let hops = row.hops.map_or_else(
                || {
                    if result.target.is_some() {
                        "No route".to_owned()
                    } else {
                        "—".to_owned()
                    }
                },
                |v| v.to_string(),
            );
            let text = format!(
                "{hops} / {}",
                row.limit.map_or_else(|| "—".to_owned(), |n| n.to_string())
            );
            if row.over_limit() {
                ui.colored_label(ui.visuals().warn_fg_color, format!("⚠ {text}"));
            } else {
                ui.label(text);
            }
            for v in [row.airtime_ms, row.duty_percent] {
                ui.label(v.map_or_else(|| "—".into(), |v| format!("{v:.3}")));
            }
            ui.label(format!("{:.2} / {:.2}", row.eirp_dbm, row.erp_dbm));
            ui.vertical(|ui| {
                ui.set_max_width(290.);
                if row.advisory.warning {
                    ui.colored_label(
                        ui.visuals().warn_fg_color,
                        format!("⚠ {}", row.advisory.message),
                    );
                } else {
                    ui.label(&row.advisory.message);
                }
            });
            ui.end_row();
        }
    });
}

pub(super) fn report_csv(result: &RadioCheck) -> String {
    // Numeric project IDs avoid ambiguous or formula-like imported display names.
    let mut csv = csv::Writer::from_writer(Vec::new());
    let target = result
        .target
        .and_then(|ix| result.rows.get(ix as usize))
        .map(|r| r.id);
    for row in &result.rows {
        if csv
            .serialize(CsvRow {
                node_id: row.id,
                frequency_mhz: row.frequency_mhz,
                region: result.screen.region.label(),
                rule: rule(result.screen),
                target_id: target,
                hops: row.hops,
                limit: row.limit,
                over_limit: row.over_limit(),
                airtime_ms: row.airtime_ms,
                transmissions_per_hour: row.transmissions_per_hour,
                duty_percent: row.duty_percent,
                channel_percent: row.channel_percent,
                missing_traffic: result.missing_traffic,
                eirp_dbm: row.eirp_dbm,
                erp_dbm: row.erp_dbm,
                warning: row.advisory.warning,
                advisory: &row.advisory.message,
                notice: DISCLAIMER,
            })
            .is_err()
        {
            return String::new();
        }
    }
    csv.into_inner()
        .ok()
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .unwrap_or_default()
}

#[derive(serde::Serialize)]
struct CsvRow<'a> {
    node_id: crate::graph::models::NodeId,
    frequency_mhz: f64,
    region: &'a str,
    rule: &'a str,
    target_id: Option<crate::graph::models::NodeId>,
    hops: Option<u16>,
    limit: Option<u8>,
    over_limit: bool,
    airtime_ms: Option<f64>,
    transmissions_per_hour: Option<u32>,
    duty_percent: Option<f64>,
    channel_percent: f64,
    missing_traffic: usize,
    eirp_dbm: f64,
    erp_dbm: f64,
    warning: bool,
    advisory: &'a str,
    notice: &'a str,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis::{
        builder::{SnapshotOptions, build_snapshot},
        fixtures::any_link,
        jobs::CancellationToken,
        radio_check::analyze,
    };
    use crate::app::test_frame::RunTestFrame;
    use crate::graph::routing::MeshNetwork;

    #[test]
    fn radio_check_widgets_and_csv_retain_run_settings() {
        let system = SystemProfile {
            id: "a".into(),
            lora: Some(LoRaPhy::MESHCORE),
            ..Default::default()
        };
        let node = NodeProfile {
            id: 1,
            system_id: Some(system.id.clone()),
            ..Default::default()
        };
        let mut mesh = MeshNetwork::new();
        mesh.add_node(node.clone());
        mesh.add_system(system.clone());
        mesh.frequency_mhz = 869.525;
        let (snapshot, _) = build_snapshot(&mesh, &SnapshotOptions::default());
        let eu = Screen {
            region: Region::Eu,
            ..Default::default()
        };
        let report = analyze(
            &mesh,
            &snapshot,
            &any_link(),
            None,
            eu,
            &CancellationToken::default(),
        )
        .unwrap();
        let ctx = egui::Context::default();
        let mut timing = system.lora;
        for region in [Region::None, Region::Us, Region::Eu] {
            ctx.data_mut(|d| d.insert_temp(screen_id(), Screen { region, ..eu }));
            let frame = ctx.run_test_frame(Default::default(), |ui| {
                assert!(!lora_ui(ui, &mut timing));
                badge(ui, &node, &system, mesh.frequency_mhz, true);
                report_ui(ui, &report, &["Node".into()], egui::Id::new("report"));
            });
            assert!(!frame.shapes.is_empty());
            assert_eq!(screen(&ctx).region, region);
            let csv = report_csv(&report);
            let mut reader = csv::Reader::from_reader(csv.as_bytes());
            let row = reader.records().next().unwrap().unwrap();
            assert_eq!(row.get(2), Some("EU"));
            assert!(row.iter().any(|field| field == DISCLAIMER));
        }
    }
}
