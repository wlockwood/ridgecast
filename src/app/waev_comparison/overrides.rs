use super::{NodeId, Proposal, page};
use crate::analysis::waev_solver::ProposedSite;
use crate::app::units::UnitSystem;
use std::collections::HashSet;
use std::sync::Arc;

/// All/none toggles and worker snapshots don't need to walk the site list.
#[derive(Clone, Debug)]
pub(super) struct Overrides {
    pub pin: bool,
    all: bool,
    exceptions: Arc<HashSet<NodeId>>,
    changed_exceptions: usize,
    roof_exceptions: usize,
}

impl Default for Overrides {
    fn default() -> Self {
        Self {
            pin: true,
            all: true,
            exceptions: Arc::default(),
            changed_exceptions: 0,
            roof_exceptions: 0,
        }
    }
}

impl Overrides {
    pub fn includes(&self, site: &ProposedSite) -> bool {
        (self.pin || site.changed) && self.all != self.exceptions.contains(&site.id)
    }

    fn toggle(&mut self, site: &ProposedSite) {
        let ids = Arc::make_mut(&mut self.exceptions);
        if ids.insert(site.id) {
            self.changed_exceptions += usize::from(site.changed);
            self.roof_exceptions += usize::from(site.provisional_roof);
        } else {
            ids.remove(&site.id);
            self.changed_exceptions -= usize::from(site.changed);
            self.roof_exceptions -= usize::from(site.provisional_roof);
        }
    }

    fn count(&self, total: usize, exceptions: usize) -> usize {
        if self.all {
            total - exceptions
        } else {
            exceptions
        }
    }

    pub fn show(
        &mut self,
        ui: &mut egui::Ui,
        proposal: &Proposal,
        units: UnitSystem,
        blocked: Option<&str>,
    ) -> bool {
        let mut apply = false;
        ui.separator();
        ui.strong("Node overrides");
        ui.label("Review the estimates before applying. The fit and validation scores cover all sites together. Applying a subset can give different results.");
        ui.add_enabled_ui(blocked.is_none(), |ui| {
            ui.checkbox(&mut self.pin, "Pin all fitted values, including inherited matches")
                .on_hover_text("Save the height and reference together and each fitted radio value as node overrides, even when equal to the system profile. Clear to write only changed fields. Fixed radio settings and TX power at receive-only sites are always preserved.");
            ui.horizontal_wrapped(|ui| {
                for (all, label, tip) in [
                    (true, "Select all", "Include all eligible sites across all pages in the edit."),
                    (false, "Clear selection", "Clear the selection across all pages so you can choose individual sites."),
                ] {
                    if ui.button(label).on_hover_text(tip).clicked() {
                        *self = Self { all, pin: self.pin, ..Self::default() };
                    }
                }
                let n = if self.pin {
                    self.count(proposal.sites.len(), self.exceptions.len())
                } else {
                    self.count(proposal.changed_sites, self.changed_exceptions)
                };
                let roofs = self.count(proposal.provisional_roof_sites, self.roof_exceptions);
                let mut label = format!("Apply as node overrides ({n})");
                if roofs > 0 {
                    label.push_str(&format!(" including {roofs} provisional roofs"));
                }
                apply = ui.add_enabled(n > 0, egui::Button::new(label))
                    .on_hover_text("Write only the selected sites as one undoable edit. Shared profiles stay unchanged. Links recalculate automatically. Recalculate coverage separately.")
                    .on_disabled_hover_text(blocked.unwrap_or("Select a site to apply, or enable pinning to override matching inherited values."))
                    .clicked();
            });
        });
        if let Some(reason) = blocked {
            ui.small(reason);
        }
        ui.label(
            "Changed sites appear first. Estimates from one or two peers are especially uncertain.",
        );
        egui::ScrollArea::vertical()
            .id_salt("waev_fitted_sites")
            .max_height(340.0)
            .show(ui, |ui| {
                let rows = page(ui, egui::Id::new("waev_solver_sites_page"), proposal.sites.len());
                for site in &proposal.sites[rows] {
                    ui.push_id(site.id, |ui| {
                        let mut checked = self.includes(site);
                        let enabled = blocked.is_none() && (self.pin || site.changed);
                        let checkbox = egui::Checkbox::new(&mut checked, site_label(site, units));
                        if ui.add_enabled(enabled, checkbox)
                            .on_hover_text("Include this site in the override edit. This does not refit the network.")
                            .on_disabled_hover_text(blocked.unwrap_or("This site's settings match. Enable pinning to save them as overrides."))
                            .changed()
                        {
                            self.toggle(site);
                        }
                        site_details(ui, site, units);
                        ui.separator();
                    });
                }
            });
        apply
    }
}

fn site_label(site: &ProposedSite, units: UnitSystem) -> String {
    let c = site.candidate;
    let reference = match c.height_reference {
        crate::graph::models::HeightReference::Ground => "above ground",
        crate::graph::models::HeightReference::Surface => "above surface",
    };
    let roof = if site.provisional_roof {
        " · provisional roof"
    } else {
        ""
    };
    let status = if site.changed { "" } else { " · unchanged" };
    let power = if site.fit.power_fitted {
        ""
    } else {
        " (fixed)"
    };
    let gain = if site.fit.gain_fitted { "" } else { " (fixed)" };
    format!(
        "{} (node {}) · {} {reference} · {:.2} dBm{power} · {:.2} dBi{gain}{roof}{status}",
        site.name,
        site.id,
        units.height(c.height_m),
        c.tx_dbm,
        c.gain_dbi
    )
}

fn site_details(ui: &mut egui::Ui, site: &ProposedSite, units: UnitSystem) {
    let fit = site.fit;
    ui.small(format!("{} distinct peer(s) · {} heard here · {} heard this site · mean predicted minus observed {:+.1} dB",site.peers,site.incoming,site.outgoing,fit.excess_db))
        .on_hover_text("Positive values mean signals were weaker than predicted on average. Check path obstructions, cable losses and station matches. This difference is never applied as a node setting.");
    if let Some(range) = fit.heights {
        let label = if range.count == 1 {
            format!(
                "One height within 1 dB of best · {}",
                units.height(range.low_m)
            )
        } else {
            format!(
                "{} heights within 1 dB of best · {} to {}",
                range.count,
                units.height(range.low_m),
                units.height(range.high_m)
            )
        };
        ui.small(label).on_hover_text("Keeps peers fixed and retries the allowed power and gain at each height. Shows the lowest and highest tested heights within 1 dB of the best mean absolute error. There can be gaps. This check excludes fitting preferences and does not prove the installed height.");
        if let Some(preferred) = fit.preferred_heights {
            if preferred.count < range.count {
                let subset = if preferred.count == 1 {
                    units.height(preferred.low_m)
                } else {
                    format!(
                        "{} to {}",
                        units.height(preferred.low_m),
                        units.height(preferred.high_m)
                    )
                };
                ui.small(format!("With preferred radios · {} of those heights · {subset}", preferred.count))
                    .on_hover_text("These heights meet the same error threshold using only power and gain in the preferred ranges for this site. Fixed settings and peers stay unchanged.");
            }
        } else if fit.compared_preferences {
            ui.small("No height meets that threshold with preferred radio settings.");
        }
        if range.touches_limit {
            ui.colored_label(
                egui::Color32::YELLOW,
                "The height range reaches a search limit.",
            );
        }
    }
    if fit.outside_preference {
        ui.small("Radio estimate outside the preferred range.");
    }
    if site.outgoing == 0 {
        ui.small("No outgoing readings. TX power kept.");
    } else if site.incoming == 0 && fit.power_fitted && fit.gain_fitted {
        ui.small(format!("Outgoing only · TX power + gain = {:.2} dBm before losses",site.candidate.tx_dbm+site.candidate.gain_dbi))
            .on_hover_text("At the same height, 1 dB more power and 1 dB less gain produce the same outgoing signal. Verify the split before applying.");
    }
    if let Some(a) = site.height_agreement {
        let text = if a.comparable_folds == 0 {
            "No withheld fit could vary this height.".into()
        } else {
            format!(
                "Height agreement in {}/{} eligible fits",
                a.agreeing_folds, a.comparable_folds
            )
        };
        ui.small(text).on_hover_text("An eligible fit can vary this height after withholding a group of station pairs. Agreement means the same height reference and within 4.5 m (about 15 ft).");
    }
}
