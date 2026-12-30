//! Candidate score explanations use recorded weighted terms and frozen inputs.
use crate::engine::site_assumptions::SiteScanAssumptions;
use crate::jobs::SiteFinderResult;

/// Renders the score breakdown for `site`. `scan` is the scan's frozen assumptions, or `None`
/// for legacy imports that did not record them. Results without a recorded calculation or
/// diversity term get an explanatory note rather than a reconstructed (and possibly wrong) one.
///
/// The weights shown (1.0/0.5/0.1 by grade, -0.1 per unserved, 0.001 population tie-breaker)
/// restate the scoring in `SiteFinderResult`'s calculation; keep them in sync with it.
pub(crate) fn show(ui: &mut egui::Ui, site: &SiteFinderResult, scan: Option<&SiteScanAssumptions>) {
    let _ = show_inner(ui, site, scan);
}

fn show_inner(
    ui: &mut egui::Ui,
    site: &SiteFinderResult,
    scan: Option<&SiteScanAssumptions>,
) -> Option<egui::Rect> {
    ui.set_max_width(ui.available_width().min(480.0));
    ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Wrap);
    ui.strong("How this candidate's score was calculated");
    ui.label(format!(
        "Raw {:.3} → diversity-adjusted {:.3}",
        site.base_score, site.score
    ));
    let mut grid_rect = None;
    if let Some(target_calc) = &site.target_points {
        ui.separator();
        ui.strong(format!(
            "1. Target points score · {}",
            target_calc.direction.label()
        ));
        let mode_note = match target_calc.mode {
            crate::engine::site_assumptions::TargetScoringMode::Balanced => {
                "Each target scores usable fade margin from Marginal up to Good, plus 1% of headroom above Good as a tie-breaker."
            }
            crate::engine::site_assumptions::TargetScoringMode::Minimum => {
                "Candidate score equals the weakest fade margin (dB) across all selected targets."
            }
            crate::engine::site_assumptions::TargetScoringMode::Mean => {
                "Candidate score equals the arithmetic mean of fade margins (dB) across all selected targets."
            }
            crate::engine::site_assumptions::TargetScoringMode::UsableSum => {
                "Candidate score sums positive fade margin above the Marginal threshold across all targets."
            }
        };
        ui.small(mode_note);
        if let Some(min_db) = target_calc.min_fade_margin_db {
            ui.small(format!(
                "Minimum fade margin filter: every target ≥ {min_db:.1} dB."
            ));
        }
        let thresholds = scan.map_or([20.0, 10.0, 0.0], |snapshot| snapshot.thresholds_db);
        grid_rect = Some(target_contributions_grid(
            ui,
            target_calc,
            scan.and_then(|snapshot| snapshot.target_points.as_ref()),
            thresholds,
        ));
        ui.monospace(format!("Raw = {:.3}", target_calc.raw_score));
        if site.count_unavailable > 0 {
            ui.small(format!(
                "{} unavailable target path(s); scores are stored with f32 rounding.",
                site.count_unavailable
            ));
        } else {
            ui.small("Scores are stored with f32 rounding.");
        }
        ui.separator();
        ui.strong("Frozen grading inputs");
        if let Some(snapshot) = scan {
            let tx = &snapshot.radio.transmitter;
            let rx = &snapshot.radio.receiver;
            if target_calc.direction.downlink() {
                ui.monospace(format!(
                    "Candidate EIRP = TX {:.2} + gain {:.2} − loss {:.2} = {:.2} dBm",
                    tx.tx_power_dbm,
                    tx.antenna_gain_dbi,
                    tx.system_loss_db,
                    tx.eirp(),
                ));
            }
            if target_calc.direction.uplink() {
                ui.small(format!(
                    "On uplink the candidate receives, with baseline sensitivity {:.1} dBm.",
                    tx.rx_sensitivity_dbm
                ));
            }
            ui.monospace("Margin = RX level − receiver scoring floor");
            ui.small(format!(
                "Good ≥ {:.2} dB; fair ≥ {:.2}; marginal ≥ {:.2}; otherwise unserved.",
                snapshot.thresholds_db[0], snapshot.thresholds_db[1], snapshot.thresholds_db[2]
            ));
            ui.small(format!(
                "Reference RX sensitivity {:.2} dBm; NF {:.2} dB; bandwidth {:.1} kHz; radio nodes use their own profiles; environmental noise {}.",
                rx.rx_sensitivity_dbm,
                rx.receiver_noise_figure_db,
                rx.noise_equivalent_bandwidth_hz / 1000.0,
                if snapshot.factor_in_noise { "enabled" } else { "off" }
            ));
            ui.small(format!(
                "{} MHz; direct paths; {:?}; clutter {}; {:?} placement; {} backend.",
                snapshot.frequency_mhz,
                snapshot.propagation.model,
                snapshot.use_land_cover_clutter,
                snapshot.sampling,
                snapshot.backend
            ));
        } else {
            ui.small(
                "Frozen radio, model and target inputs are unavailable in this legacy import.",
            );
        }
        let noise_range = target_calc
            .targets
            .iter()
            .filter_map(|t| t.noise_floor_dbm)
            .fold(None::<(f64, f64)>, |acc, floor| {
                Some(acc.map_or((floor, floor), |(lo, hi)| (lo.min(floor), hi.max(floor))))
            });
        if let Some((min, max)) = noise_range {
            ui.monospace(format!("Receiver scoring floor: {min:.3}…{max:.3} dBm"));
        }
    } else if let Some(calculation) = site.calculation {
        ui.separator();
        ui.strong("1. Geographic score G");
        ui.small("Each usable sample is graded by received margin. Good, fair and marginal samples receive their recorded water/shore weight; unserved samples cost 0.1 each.");
        grid_rect = Some(score_contributions_grid(ui, site, calculation));
        let weights = calculation.weighted_samples;
        let geographic = calculation.geographic_score(site.count_none);
        ui.monospace(format!(
            "G = {:.3} + 0.5×{:.3} + 0.1×{:.3} − 0.1×{} = {:.3}",
            weights[0], weights[1], weights[2], site.count_none, geographic
        ));
        if let Some(population) = calculation.population {
            ui.strong("2. Population objective");
            ui.small("Area-weighted WorldPop density sums by grade. These ray sectors can overlap; this is a ranking value, not distinct people served. Water weighting enters the geographic tie-breaker.");
            ui.monospace(format!(
                "P = {:.3} + 0.5×{:.3} + 0.1×{:.3}",
                population[0], population[1], population[2]
            ));
            ui.monospace(format!(
                "Raw = P + 0.001×G = {:.3}",
                calculation.raw_score(site.count_none)
            ));
        } else {
            ui.monospace(format!("Raw = G = {geographic:.3}"));
            if scan.is_some_and(|snapshot| snapshot.grade_by_population) {
                ui.small("Population data was unavailable for this candidate; its recorded score uses the geographic fallback.");
            }
        }
        ui.small(format!(
            "{} unavailable samples contribute zero; scores are stored with f32 rounding.",
            site.count_unavailable
        ));
        ui.separator();
        ui.strong("Frozen grading inputs");
        if let Some(snapshot) = scan {
            let tx = &snapshot.radio.transmitter;
            let rx = &snapshot.radio.receiver;
            ui.monospace(format!(
                "EIRP = TX {:.2} + gain {:.2} − loss {:.2} = {:.2} dBm",
                tx.tx_power_dbm,
                tx.antenna_gain_dbi,
                tx.system_loss_db,
                tx.eirp()
            ));
            ui.monospace(format!(
                "RX = EIRP − path loss + {:.2} gain − {:.2} loss + directional response",
                rx.antenna_gain_dbi, rx.system_loss_db
            ));
            ui.monospace("Margin = RX − scoring floor");
            ui.small(format!(
                "Good ≥ {:.2} dB; fair ≥ {:.2}; marginal ≥ {:.2}; otherwise unserved.",
                snapshot.thresholds_db[0], snapshot.thresholds_db[1], snapshot.thresholds_db[2]
            ));
            ui.small(format!("RX sensitivity {:.2} dBm; NF {:.2} dB; bandwidth {:.1} kHz; environmental noise {}.", rx.rx_sensitivity_dbm, rx.receiver_noise_figure_db, rx.noise_equivalent_bandwidth_hz / 1000.0, if snapshot.factor_in_noise { "enabled" } else { "off" }));
            ui.small(format!(
                "{} MHz; range {:.0} m; {:?}; clutter {}; {:?} placement; {} backend.",
                snapshot.frequency_mhz,
                snapshot.range_m,
                snapshot.propagation.model,
                snapshot.use_land_cover_clutter,
                snapshot.sampling,
                snapshot.backend
            ));
            if snapshot.coastline_attenuation {
                ui.monospace(format!(
                    "Water w(d) = {:.3} + (1−{:.3})×exp(−d/{:.0} m)",
                    snapshot.water_weight,
                    snapshot.water_weight,
                    snapshot.coastline_falloff_m.max(100.0)
                ));
                ui.small("d is distance to land sampled along each ray; a ray with no land uses the water floor. Land has weight 1.");
            } else {
                ui.small(format!(
                    "Land weight 1; water weight {:.3}.",
                    snapshot.water_weight
                ));
            }
            if snapshot.coverage_exclusion.is_some() {
                ui.small(snapshot.coverage_cutoff_db.map_or_else(|| "Existing-network covered samples were excluded; this older scan did not record the cutoff.".into(), |cutoff| format!("Existing-network samples with SNR ≥ {cutoff:.2} dB were excluded before grading.")));
            }
        } else {
            ui.small(
                "Frozen radio, model and weighting inputs are unavailable in this legacy import.",
            );
        }
        if let (Some(min), Some(max)) = (
            calculation.noise_floor_min_dbm,
            calculation.noise_floor_max_dbm,
        ) {
            ui.monospace(format!("Actual scoring floor: {min:.3}…{max:.3} dBm"));
        }
    } else {
        ui.small("This older result has no recorded weighted contribution breakdown. Grade counts cannot recover its water or population sums.");
        ui.small(format!(
            "Grades: {} good, {} fair, {} marginal, {} unserved, {} unavailable.",
            site.count_good,
            site.count_fair,
            site.count_marg,
            site.count_none,
            site.count_unavailable
        ));
    }
    ui.separator();
    ui.strong("Live candidate diversity");
    if let Some(diversity) = site.diversity {
        let gap = ((diversity.neighbor_score - site.base_score) / diversity.neighbor_score)
            .clamp(0.0, 1.0);
        ui.small(format!(
            "Strongest better neighbor: raw {:.3}, hex ({}, {}), {} steps away; radius {}.",
            diversity.neighbor_score,
            diversity.neighbor_hex[0],
            diversity.neighbor_hex[1],
            diversity.distance,
            diversity.radius
        ));
        ui.monospace(format!(
            "gap = ({:.3}−{:.3})/{:.3} = {:.5}",
            diversity.neighbor_score, site.base_score, diversity.neighbor_score, gap
        ));
        ui.monospace(format!(
            "contrast = gap + {:.3}×(1−gap) = {:.5}",
            diversity.jealousy, diversity.contrast
        ));
        ui.monospace(format!(
            "t = 1−{}/({}+1); falloff = t²×(3−2t) = {:.5}",
            diversity.distance, diversity.radius, diversity.falloff
        ));
        ui.monospace(format!(
            "factor = 1−falloff×contrast = {:.5}",
            diversity.factor
        ));
        ui.monospace(format!(
            "Adjusted = {:.3}×{:.5} = {:.3}",
            site.base_score, diversity.factor, site.score
        ));
        ui.small("The strongest single reduction wins. Comparisons use raw scores in the same grid-resolution tier.");
    } else if site.score == site.base_score {
        ui.small("Factor 1: no reduction. Diversity is off, no better neighbor reduces this site, or its raw score is nonpositive.");
    } else {
        ui.small("This saved adjusted score has no recorded diversity calculation. Move the diversity controls to calculate it from raw scores.");
    }
    grid_rect
}

/// Renders the 5-column geographic score table without wrapping cells to the grid's minimum
/// column width. Returns the rendered grid rectangle.
fn score_contributions_grid(
    ui: &mut egui::Ui,
    site: &SiteFinderResult,
    calculation: crate::jobs::SiteScoreCalculation,
) -> egui::Rect {
    ui.scope(|ui| {
        ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
        egui::Grid::new("score-contributions")
            .num_columns(5)
            .min_col_width(0.0)
            .striped(true)
            .spacing(egui::vec2(10.0, 4.0))
            .show(ui, |ui| {
                for heading in [
                    "Grade",
                    "Samples",
                    "Σ weights",
                    "Multiplier",
                    "Contribution",
                ] {
                    ui.strong(heading);
                }
                ui.end_row();
                for (index, (name, count, multiplier)) in [
                    ("Good", site.count_good, 1.0),
                    ("Fair", site.count_fair, 0.5),
                    ("Marginal", site.count_marg, 0.1),
                ]
                .into_iter()
                .enumerate()
                {
                    let weight = calculation.weighted_samples[index];
                    ui.label(name);
                    ui.label(count.to_string());
                    ui.monospace(format!("{weight:.3}"));
                    ui.monospace(format!("× {multiplier}"));
                    ui.monospace(format!("{:.3}", weight * multiplier));
                    ui.end_row();
                }
                ui.label("Unserved");
                ui.label(site.count_none.to_string());
                ui.label("unweighted");
                ui.monospace("× −0.1");
                ui.monospace(format!("{:.3}", -0.1 * f64::from(site.count_none)));
                ui.end_row();
            })
            .response
            .rect
    })
    .inner
}

/// Renders the 5-column Target Points per-target breakdown without wrapping cells to the grid's
/// minimum column width. Returns the rendered grid rectangle.
fn target_contributions_grid(
    ui: &mut egui::Ui,
    calc: &crate::jobs::TargetPointsCalculation,
    assumptions: Option<&crate::engine::site_assumptions::TargetPointsAssumptions>,
    thresholds_db: [f64; 3],
) -> egui::Rect {
    let min_margin = if calc.mode == crate::engine::site_assumptions::TargetScoringMode::Minimum {
        calc.targets
            .iter()
            .filter_map(|target| target.fade_margin_db)
            .fold(None::<f64>, |acc, m| {
                Some(acc.map_or(m, |prev| prev.min(m)))
            })
    } else {
        None
    };
    ui.scope(|ui| {
        ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
        egui::Grid::new("target-score-contributions")
            .num_columns(5)
            .min_col_width(0.0)
            .striped(true)
            .spacing(egui::vec2(10.0, 4.0))
            .show(ui, |ui| {
                for heading in ["Target", "Distance", "Fade margin", "Grade", "Contribution"] {
                    ui.strong(heading);
                }
                ui.end_row();
                for record in &calc.targets {
                    let target_meta =
                        assumptions.and_then(|tp| tp.targets.get(record.target_index));
                    let name = target_meta.map_or_else(
                        || format!("Target {}", record.target_index + 1),
                        |target| {
                            if target.uses_node_radio {
                                format!("{} (node radio)", target.label)
                            } else {
                                target.label.clone()
                            }
                        },
                    );
                    let distance = if record.distance_m >= 1000.0 {
                        format!("{:.2} km", record.distance_m / 1000.0)
                    } else {
                        format!("{:.0} m", record.distance_m)
                    };
                    ui.label(name);
                    ui.monospace(distance);
                    if let Some(margin) = record.fade_margin_db {
                        let grade = if margin >= thresholds_db[0] {
                            "Good"
                        } else if margin >= thresholds_db[1] {
                            "Fair"
                        } else if margin >= thresholds_db[2] {
                            "Marginal"
                        } else {
                            "Unserved"
                        };
                        let contribution = crate::engine::site_finder::target_margin_contribution(
                            margin,
                            calc.mode,
                            thresholds_db,
                            calc.targets.len(),
                        );
                        let margin_label = ui.monospace(format!("{margin:+.1} dB"));
                        if let Some((downlink, uplink)) = record.downlink_margin_db.zip(record.uplink_margin_db) {
                            margin_label.on_hover_text(format!(
                                "Downlink {downlink:+.1} dB · Uplink {uplink:+.1} dB. The weaker path sets the score."
                            ));
                        }
                        ui.label(grade);
                        if calc.mode == crate::engine::site_assumptions::TargetScoringMode::Minimum
                        {
                            let is_min = min_margin.is_some_and(|m| (margin - m).abs() < 1e-6);
                            ui.monospace(if is_min {
                                format!("{contribution:+.2} (min)")
                            } else {
                                "—".to_string()
                            });
                        } else {
                            ui.monospace(format!("{contribution:+.2}"));
                        }
                    } else {
                        ui.label("—");
                        ui.label("Unavailable");
                        ui.label("—");
                    }
                    ui.end_row();
                }
            })
            .response
            .rect
    })
    .inner
}

#[cfg(test)]
mod tests {
    use crate::app::test_frame::RunTestFrame;
    use crate::jobs::{SiteExplanation, SiteFinderResult, SiteScoreCalculation};
    use std::sync::Arc;

    #[test]
    fn score_contributions_grid_does_not_collapse_columns_under_wrap_mode() {
        let calculation = SiteScoreCalculation {
            weighted_samples: [1000.0, 400.0, 100.0],
            population: None,
            noise_floor_min_dbm: None,
            noise_floor_max_dbm: None,
        };
        let site = SiteFinderResult {
            explanation: Arc::new(SiteExplanation {
                calculation: Some(calculation),
                target_points: None,
                ..Default::default()
            }),
            lat: 46.8746,
            lon: -123.6168,
            score: 1227.8,
            base_score: 1227.8,
            count_good: 1000,
            count_fair: 400,
            count_marg: 100,
            count_none: 50,
            count_unavailable: 0,
            resolution_m: 100.0,
        };
        let context = egui::Context::default();
        let mut grid_rect = egui::Rect::NOTHING;
        for _ in 0..4 {
            context.run_test_frame(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(600.0, 600.0),
                    )),
                    ..Default::default()
                },
                |ui| {
                    ui.set_max_width(480.0);
                    ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Wrap);
                    grid_rect = super::score_contributions_grid(ui, &site, calculation);
                },
            );
        }
        assert!(
            grid_rect.height() < 150.0,
            "score contributions grid wrapped rows unexpectedly: {grid_rect:?}"
        );
        assert!(
            grid_rect.width() > 260.0,
            "score contributions grid collapsed columns unexpectedly: {grid_rect:?}"
        );
    }

    #[test]
    fn site_score_tooltip_keeps_score_table_single_line() {
        let calculation = SiteScoreCalculation {
            weighted_samples: [2063.0, 479.0, 1014.0],
            population: None,
            noise_floor_min_dbm: Some(-99.757),
            noise_floor_max_dbm: Some(-99.757),
        };
        let site = SiteFinderResult {
            explanation: Arc::new(SiteExplanation {
                calculation: Some(calculation),
                target_points: None,
                ..Default::default()
            }),
            lat: 46.8746,
            lon: -123.6168,
            score: 165.611,
            base_score: 491.500,
            count_good: 2063,
            count_fair: 479,
            count_marg: 1014,
            count_none: 19124,
            count_unavailable: 0,
            resolution_m: 100.0,
        };
        let scan = crate::engine::site_assumptions::test_snapshot();
        let context = egui::Context::default();
        let mut grid_rect = None;
        let mut tooltip_rect = None;
        for _ in 0..4 {
            context.run_test_frame(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(1200.0, 900.0),
                    )),
                    events: vec![egui::Event::PointerMoved(egui::pos2(20.0, 20.0))],
                    ..Default::default()
                },
                |ui| {
                    let layer_id =
                        egui::LayerId::new(egui::Order::Tooltip, egui::Id::new("sf_hover_test"));
                    let shown = egui::Tooltip::always_open(
                        ui.ctx().clone(),
                        layer_id,
                        egui::Id::new("sf_hover_test_id"),
                        egui::PopupAnchor::Pointer,
                    )
                    .gap(12.0)
                    .show(|ui| super::show_inner(ui, &site, Some(&scan)));
                    if let Some(resp) = shown {
                        grid_rect = resp.inner;
                        tooltip_rect = Some(resp.response.rect);
                    }
                },
            );
        }
        let grid_rect = grid_rect.expect("score-contributions grid rendered inside tooltip");
        let tooltip_rect = tooltip_rect.expect("tooltip rendered");
        assert!(
            grid_rect.height() < 140.0,
            "tooltip score grid wrapped rows unexpectedly: {grid_rect:?}"
        );
        assert!(
            grid_rect.width() > 300.0,
            "tooltip score grid collapsed columns unexpectedly: {grid_rect:?}"
        );
        assert!(
            tooltip_rect.width() >= grid_rect.width(),
            "tooltip frame {tooltip_rect:?} clipped score grid {grid_rect:?}"
        );
    }

    #[test]
    fn target_points_tooltip_keeps_target_table_single_line() {
        use crate::engine::site_assumptions::{
            ResolvedSiteTarget, SiteFinderRadioAssumptions, TargetPointsAssumptions,
            TargetScoringMode,
        };
        use crate::jobs::{TargetPointMargin, TargetPointsCalculation};

        let target_calc = TargetPointsCalculation {
            mode: TargetScoringMode::Balanced,
            direction: Default::default(),
            min_fade_margin_db: Some(10.0),
            targets: vec![
                TargetPointMargin {
                    target_index: 0,
                    fade_margin_db: Some(24.5),
                    downlink_margin_db: None,
                    uplink_margin_db: None,
                    noise_floor_dbm: Some(-100.0),
                    distance_m: 1450.0,
                },
                TargetPointMargin {
                    target_index: 1,
                    fade_margin_db: Some(12.2),
                    downlink_margin_db: None,
                    uplink_margin_db: None,
                    noise_floor_dbm: Some(-98.5),
                    distance_m: 3820.0,
                },
            ],
            raw_score: 22.245,
        };
        let site = SiteFinderResult {
            explanation: Arc::new(SiteExplanation {
                calculation: None,
                target_points: Some(target_calc),
                ..Default::default()
            }),
            lat: 46.8746,
            lon: -123.6168,
            score: 22.245,
            base_score: 22.245,
            count_good: 1,
            count_fair: 1,
            count_marg: 0,
            count_none: 0,
            count_unavailable: 0,
            resolution_m: 100.0,
        };
        let mut scan = crate::engine::site_assumptions::test_snapshot();
        let rx = SiteFinderRadioAssumptions::default().receiver;
        scan.target_points = Some(TargetPointsAssumptions {
            mode: TargetScoringMode::Balanced,
            direction: Default::default(),
            min_fade_margin_db: Some(10.0),
            targets: vec![
                ResolvedSiteTarget {
                    label: "North Ridge".into(),
                    lat: 46.89,
                    lon: -123.62,
                    source_node_id: Some(1),
                    uses_node_radio: true,
                    receiver: rx.clone(),
                },
                ResolvedSiteTarget {
                    label: "Point 1".into(),
                    lat: 46.85,
                    lon: -123.59,
                    source_node_id: None,
                    uses_node_radio: false,
                    receiver: rx,
                },
            ],
        });
        let context = egui::Context::default();
        let mut grid_rect = None;
        let mut tooltip_rect = None;
        for _ in 0..4 {
            context.run_test_frame(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(1200.0, 900.0),
                    )),
                    events: vec![egui::Event::PointerMoved(egui::pos2(20.0, 20.0))],
                    ..Default::default()
                },
                |ui| {
                    let layer_id =
                        egui::LayerId::new(egui::Order::Tooltip, egui::Id::new("sf_tp_hover_test"));
                    let shown = egui::Tooltip::always_open(
                        ui.ctx().clone(),
                        layer_id,
                        egui::Id::new("sf_tp_hover_test_id"),
                        egui::PopupAnchor::Pointer,
                    )
                    .gap(12.0)
                    .show(|ui| super::show_inner(ui, &site, Some(&scan)));
                    if let Some(resp) = shown {
                        grid_rect = resp.inner;
                        tooltip_rect = Some(resp.response.rect);
                    }
                },
            );
        }
        let grid_rect = grid_rect.expect("target-score grid rendered inside tooltip");
        let tooltip_rect = tooltip_rect.expect("tooltip rendered");
        assert!(
            grid_rect.height() < 120.0,
            "target tooltip grid wrapped rows unexpectedly: {grid_rect:?}"
        );
        assert!(
            grid_rect.width() > 300.0,
            "target tooltip grid collapsed columns unexpectedly: {grid_rect:?}"
        );
        assert!(
            tooltip_rect.width() >= grid_rect.width(),
            "tooltip frame {tooltip_rect:?} clipped target grid {grid_rect:?}"
        );
    }
}
