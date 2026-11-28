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
    ui.set_max_width(ui.available_width().min(480.0));
    ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Wrap);
    ui.strong("How this candidate's score was calculated");
    ui.label(format!(
        "Raw {:.3} → diversity-adjusted {:.3}",
        site.base_score, site.score
    ));
    if let Some(calculation) = site.calculation {
        ui.separator();
        ui.strong("1. Geographic score G");
        ui.small("Each usable sample is graded by received margin. Good, fair and marginal samples receive their recorded water/shore weight; unserved samples cost 0.1 each.");
        egui::Grid::new("score-contributions")
            .striped(true)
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
            });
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
}
