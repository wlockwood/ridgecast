use super::conflict::{Choice, Preview, Selection, SettingsReview, SiteReview};
use super::{
    Job, MeshState, Reply, RidgeCastApp, SharedData, Snapshot, SyncState, WorkingFile,
    working_session,
};
use crate::graph::models::{NodeId, NodeProfile};
use egui::{Context, Ui};
use std::collections::BTreeMap;
use std::sync::Arc;

pub(super) struct PreparedReview {
    pub(super) preview: Arc<Preview>,
    baseline: Arc<Snapshot>,
    local: Arc<MeshState>,
    details: Arc<ReviewDetails>,
}

impl PreparedReview {
    pub(super) fn matches(&self, file: &WorkingFile) -> bool {
        Arc::ptr_eq(&self.baseline, &file.snapshot) && Arc::ptr_eq(&self.local, &file.local)
    }
}

#[derive(Default)]
struct ReviewDetails {
    sites: BTreeMap<NodeId, [Option<DetailPages>; 3]>,
    settings: [Option<DetailPages>; 3],
}

impl ReviewDetails {
    fn build(preview: &Preview) -> Self {
        let sites = preview
            .sites
            .iter()
            .map(|site| {
                let profiles = [&site.prior, &site.mine, &site.host]
                    .map(|profile| profile.as_ref().and_then(display_value));
                (site.id, profiles)
            })
            .collect();
        let settings = preview
            .settings
            .as_ref()
            .map_or_else(Default::default, |settings| {
                [&settings.prior, &settings.mine, &settings.host].map(display_value)
            });
        Self { sites, settings }
    }
}

struct DetailPages {
    formatted: String,
    starts: Vec<usize>,
}

impl DetailPages {
    fn new(formatted: String) -> Self {
        const PAGE_BYTES: usize = 4096;
        let mut starts = vec![0];
        let mut page_start = 0;
        while formatted.len() - page_start > PAGE_BYTES {
            let mut page_end = page_start + PAGE_BYTES;
            while !formatted.is_char_boundary(page_end) {
                page_end -= 1;
            }
            if let Some(newline) = formatted[page_start..page_end].rfind('\n')
                && newline >= PAGE_BYTES / 2
            {
                page_end = page_start + newline + 1;
            }
            starts.push(page_end);
            page_start = page_end;
        }
        Self { formatted, starts }
    }

    fn page(&self, index: usize) -> &str {
        let end = self
            .starts
            .get(index + 1)
            .copied()
            .unwrap_or(self.formatted.len());
        &self.formatted[self.starts[index]..end]
    }

    fn show(&self, ui: &mut Ui) {
        let id = ui.make_persistent_id("conflict-review-page");
        let count = self.starts.len();
        let mut page = ui
            .data(|data| data.get_temp::<usize>(id).unwrap_or_default())
            .min(count - 1);
        if count > 1 {
            ui.horizontal(|ui| {
                if ui
                    .add_enabled(page > 0, egui::Button::new("Previous page"))
                    .on_hover_text("Read the preceding portion of these details.")
                    .on_disabled_hover_text("This is the first page.")
                    .clicked()
                {
                    page -= 1;
                }
                ui.label(format!("{} of {count}", page + 1));
                if ui
                    .add_enabled(page + 1 < count, egui::Button::new("Next page"))
                    .on_hover_text("Read the following portion of these details.")
                    .on_disabled_hover_text("This is the last page.")
                    .clicked()
                {
                    page += 1;
                }
            });
            ui.data_mut(|data| data.insert_temp(id, page));
        }
        ui.monospace(self.page(page));
    }
}

fn display_value(value: &impl serde::Serialize) -> Option<DetailPages> {
    serde_json::to_string_pretty(value)
        .ok()
        .map(DetailPages::new)
}

#[derive(Default)]
pub(super) struct ConflictReview {
    selection: Selection,
    showing: Option<Arc<Preview>>,
}

impl RidgeCastApp {
    pub(super) fn online_conflict_ui(&mut self, ui: &mut Ui, review: &mut ConflictReview) {
        ui.heading("Review Sync Conflict");
        let busy = self.online_networks.is_busy()
            || self.network_document.loading
            || self.network_document.transition.is_some();
        let Some(active) = self.online_networks.active.as_ref() else {
            return;
        };
        let dirty = active.written_revision != self.network_document.revision;
        let online_reason = if busy {
            Some("Wait for the current online network operation to finish.")
        } else if !self.online_permitted() {
            Some("Turn off Work Offline to check the current host data.")
        } else if active.client.is_none() || active.revoked {
            Some("Reconnect with an active credential to check the host data.")
        } else if dirty {
            Some("Save your latest edits in the working file before reviewing.")
        } else {
            None
        };
        let preview = self
            .online_networks
            .conflict_preview
            .as_ref()
            .filter(|preview| preview.matches(&active.file))
            .map(|prepared| (prepared.preview.clone(), prepared.details.clone()));
        if let Some((preview, details)) = preview {
            if !review
                .showing
                .as_ref()
                .is_some_and(|shown| Arc::ptr_eq(shown, &preview))
            {
                review.selection = Selection::default();
                review.showing = Some(preview.clone());
            }
            show_preview(ui, &preview, &details, &mut review.selection);
            let already_on_host = preview.sites.iter().any(SiteReview::already_on_host)
                || preview
                    .settings
                    .as_ref()
                    .is_some_and(SettingsReview::already_on_host);
            let has_selection = !review.selection.sites.is_empty()
                || review.selection.settings.is_some()
                || review.selection.include_unopposed
                || already_on_host
                || (preview.sites.is_empty() && preview.settings.is_none());
            let reason = online_reason.or((!has_selection)
                .then_some("Choose changes to apply or leave them in the working file."));
            if action(
                ui,
                "Apply Reviewed Changes",
                "Rebase these choices against the displayed host revisions. Unresolved changes stay in your working file.",
                reason,
            ) {
                self.apply_conflict_review(ui.ctx(), &review.selection);
            }
            if action(
                ui,
                "Check Host Again",
                "Fetch the current host data again. Review choices reset if you do so.",
                online_reason,
            ) {
                self.fetch_conflict_review(ui.ctx());
            }
        } else {
            ui.label("Your edits are saved in this working file. Load the host’s current data to compare it with your draft.");
            if action(
                ui,
                "Load Host Version",
                "Compare the current shared sites and settings with your saved draft.",
                online_reason,
            ) {
                self.fetch_conflict_review(ui.ctx());
            }
            if dirty
                && action(
                    ui,
                    "Save Working File",
                    "Save your latest edits to this file before reviewing. Sync stays paused.",
                    busy.then_some("Wait for the current online network operation to finish."),
                )
            {
                self.request_online_save(ui.ctx());
            }
        }
        if action(
            ui,
            "Export My Draft…",
            "Save a separate, standalone RidgeCast copy of the draft.",
            busy.then_some("Wait for the current online network operation to finish."),
        ) {
            self.request_online_copy(ui.ctx());
        }
    }

    fn fetch_conflict_review(&mut self, ctx: &Context) {
        let Some(active) = &self.online_networks.active else {
            return;
        };
        let Some(client) = active.client.clone() else {
            return;
        };
        if active.revoked
            || active.sync != SyncState::Conflict
            || active.written_revision != self.network_document.revision
        {
            return;
        }
        let file = active.file.clone();
        if !self.start_online_action() {
            return;
        }
        self.online_networks.spawn(
            ctx,
            self.network_document.epoch,
            Job::ReviewConflict,
            move || match client
                .open(&file.snapshot.id)
                .and_then(|latest| Preview::build(&file, Arc::new(latest)))
            {
                Ok(preview) => {
                    let details = Arc::new(ReviewDetails::build(&preview));
                    Reply::ReviewReady(Box::new(PreparedReview {
                        preview: Arc::new(preview),
                        baseline: file.snapshot,
                        local: file.local,
                        details,
                    }))
                }
                Err(error) => Reply::Failed(error),
            },
        );
    }

    fn apply_conflict_review(&mut self, ctx: &Context, selection: &Selection) {
        let Some(active) = &self.online_networks.active else {
            return;
        };
        let Some(review) = self.online_networks.conflict_preview.as_ref() else {
            return;
        };
        let Some(client) = active.client.clone() else {
            return;
        };
        if active.revoked
            || active.sync != SyncState::Conflict
            || active.written_revision != self.network_document.revision
            || !review.matches(&active.file)
        {
            return;
        }
        let file = active.file.clone();
        let path = active.path.clone();
        let preview = review.preview.clone();
        let selection = selection.clone();
        if !self.start_online_action() {
            return;
        }
        let request = self.network_document.begin_load();
        let cancel = self.network_document.load_cancel.clone();
        self.online_networks.spawn(
            ctx,
            self.network_document.epoch,
            Job::ApplyConflict { request },
            move || {
                let staged = preview.apply(file, &selection, client.receipt_scope());
                if cancel.load(std::sync::atomic::Ordering::Relaxed) {
                    return Reply::Cancelled;
                }
                match staged {
                    Ok(file) => {
                        let mut opened =
                            working_session::open_file(file, path, Some(client), true, true);
                        opened.checked_at = preview.checked_at;
                        Reply::Opened(Box::new(opened))
                    }
                    Err(error) => Reply::Failed(error),
                }
            },
        );
    }
}

fn action(ui: &mut Ui, label: &str, tip: &str, inhibited: Option<&str>) -> bool {
    ui.add_enabled(inhibited.is_none(), egui::Button::new(label))
        .on_hover_text(tip)
        .on_disabled_hover_text(inhibited.unwrap_or_default())
        .clicked()
}

fn show_preview(
    ui: &mut Ui,
    preview: &Preview,
    details: &ReviewDetails,
    selection: &mut Selection,
) {
    if preview.epoch_changed {
        ui.label("The host’s network version changed. Review each edit before sending it with the new version.");
    }
    if preview.unknown_outcome {
        ui.label("RidgeCast could not confirm the previous upload. Compare the current host data with your draft before choosing what to send.");
    }
    for (index, site) in preview
        .sites
        .iter()
        .filter(|site| site.opposed && !site.already_on_host())
        .enumerate()
    {
        if index == 0 {
            ui.strong("Sites to review");
        }
        let header = egui::CollapsingHeader::new(site.name())
            .id_salt(("opposed-site", site.id))
            .default_open(index == 0);
        header
            .show(ui, |ui| {
                site_review_ui(
                    ui,
                    site,
                    preview.latest.next_node_id,
                    &details.sites[&site.id],
                    selection,
                );
            })
            .header_response
            .on_hover_text("Compare all versions of this site and choose how to resolve it.");
    }
    if let Some(settings) = &preview.settings
        && settings.opposed
        && !settings.already_on_host()
    {
        egui::CollapsingHeader::new("Shared settings to review")
            .default_open(true)
            .show(ui, |ui| {
                settings_summary(ui, "Previous host", &settings.prior, &details.settings[0]);
                settings_summary(ui, "Your draft", &settings.mine, &details.settings[1]);
                settings_summary(ui, "Current host", &settings.host, &details.settings[2]);
                if settings.aim_identity_conflict {
                    ui.label("A radio system aims at a site whose identity changed on the host.");
                }
                choice_buttons(ui, &mut selection.settings, "Keep my change", "Send your draft frequency, radio systems, and groups with the current host revision.");
            }).header_response.on_hover_text("Compare the shared frequency, radio systems, and groups.");
    }
    let unopposed_sites = preview
        .sites
        .iter()
        .filter(|site| !site.opposed && !site.already_on_host());
    let unopposed_settings = preview
        .settings
        .as_ref()
        .filter(|settings| !settings.opposed && !settings.already_on_host());
    if unopposed_sites.clone().next().is_some() || unopposed_settings.is_some() {
        ui.separator();
        ui.strong("Unrelated changes");
        for site in unopposed_sites {
            let summary = match (&site.prior, &site.mine) {
                (_, None) => "Delete",
                (None, Some(_)) => "Add",
                (Some(_), Some(_)) => "Update",
            };
            egui::CollapsingHeader::new(format!("{summary} {}", site.name()))
                .id_salt(("unopposed", site.id))
                .show(ui, |ui| {
                    site_summary(
                        ui,
                        "Previous host",
                        site.prior.as_ref(),
                        &details.sites[&site.id][0],
                    );
                    site_summary(
                        ui,
                        "Your draft",
                        site.mine.as_ref(),
                        &details.sites[&site.id][1],
                    );
                })
                .header_response
                .on_hover_text("Preview what this approved change will send.");
        }
        if let Some(settings) = unopposed_settings {
            egui::CollapsingHeader::new("Update shared settings")
                .show(ui, |ui| {
                    settings_summary(ui, "Previous host", &settings.prior, &details.settings[0]);
                    settings_summary(ui, "Your draft", &settings.mine, &details.settings[1]);
                })
                .header_response
                .on_hover_text("Preview the shared settings that would be sent.");
        }
        ui.checkbox(&mut selection.include_unopposed, "Send these unrelated changes")
            .on_hover_text("Approve all listed changes whose host revisions are unchanged. Other choices remain in your working file.");
    }
    let matching: Vec<_> = preview
        .sites
        .iter()
        .filter(|site| site.already_on_host())
        .collect();
    let matching_settings = preview
        .settings
        .as_ref()
        .is_some_and(SettingsReview::already_on_host);
    if !matching.is_empty() || matching_settings {
        egui::CollapsingHeader::new("Draft changes already match the host")
            .show(ui, |ui| {
                for site in matching {
                    ui.label(site.name());
                }
                if matching_settings {
                    ui.label("Shared settings");
                }
            })
            .header_response
            .on_hover_text("Show draft changes whose values are already on the host.");
    } else if preview.sites.is_empty() && preview.settings.is_none() {
        ui.label("The saved draft has no shared edits to send. Applying this review will load the latest host data.");
    }
}

fn site_review_ui(
    ui: &mut Ui,
    site: &SiteReview,
    next_id: NodeId,
    details: &[Option<DetailPages>; 3],
    selection: &mut Selection,
) {
    site_summary(ui, "Previous host", site.prior.as_ref(), &details[0]);
    site_summary(ui, "Your draft", site.mine.as_ref(), &details[1]);
    site_summary(ui, "Current host", site.host.as_ref(), &details[2]);
    let mut selected = selection.sites.get(&site.id).copied();
    let (label, tip) = if site.mine.is_none() {
        (
            "Keep my change",
            "Send a deletion of the current host site. This removes it for everyone who opens the network.",
        )
    } else if site.needs_new_id(next_id) {
        (
            "Keep my change",
            "Add your draft as a new site. This leaves any site now using the original ID alone.",
        )
    } else {
        (
            "Keep my change",
            "Send your draft site over the displayed host version. A newer host edit can still make the host reject it.",
        )
    };
    if site.mine.is_none() {
        ui.label("Your change deletes this site.");
    } else if site.needs_new_id(next_id) {
        ui.label("Keeping your change will add your draft as a new site.");
    } else if site.host.is_none() {
        ui.label("The host removed this site.");
    }
    if site.aim_identity_conflict {
        ui.label("This antenna aims at a site whose identity changed on the host.");
    }
    choice_buttons(ui, &mut selected, label, tip);
    if let Some(selected) = selected {
        selection.sites.insert(site.id, selected);
    } else {
        selection.sites.remove(&site.id);
    }
}

fn choice_buttons(ui: &mut Ui, selected: &mut Option<Choice>, mine_label: &str, mine_tip: &str) {
    ui.horizontal_wrapped(|ui| {
        ui.selectable_value(selected, Some(Choice::Host), "Use host version")
            .on_hover_text("Keep the current host version and remove this edit from your draft when you apply.");
        ui.selectable_value(selected, Some(Choice::Mine), mine_label)
            .on_hover_text(mine_tip);
        ui.selectable_value(selected, None, "Decide later")
            .on_hover_text("Keep your edit in the working file without sending it.");
    });
}

fn site_summary(
    ui: &mut Ui,
    label: &str,
    site: Option<&NodeProfile>,
    details: &Option<DetailPages>,
) {
    let Some(site) = site else {
        ui.label(format!("{label} — Site absent"));
        return;
    };
    let description = format!("{label} — {} ({:.5}, {:.5})", site.name, site.lat, site.lon);
    egui::CollapsingHeader::new(description)
        .id_salt(label)
        .show(ui, |ui| {
            if let Some(details) = details {
                details.show(ui);
            }
        })
        .header_response
        .on_hover_text(
            "Show this site's shared profile, including its radio and antenna settings.",
        );
}

fn settings_summary(
    ui: &mut Ui,
    label: &str,
    settings: &SharedData,
    details: &Option<DetailPages>,
) {
    let description = format!(
        "{label} — {} MHz · {} radio systems · {} groups",
        settings.frequency_mhz,
        settings.systems.len(),
        settings.groups.len()
    );
    egui::CollapsingHeader::new(description)
        .id_salt(label)
        .show(ui, |ui| {
            if let Some(details) = details {
                details.show(ui);
            }
        })
        .header_response
        .on_hover_text("Show the radio systems and groups in this version.");
}

#[cfg(test)]
mod tests {
    use super::DetailPages;

    #[test]
    fn profile_review_pages_include_the_entire_record_at_utf8_boundaries() {
        let mut profile = "élevation sample\n".repeat(512);
        profile.push_str(&"標".repeat(4000));
        profile.push_str("\nfinal antenna offset");
        let pages = DetailPages::new(profile.clone());
        assert!(pages.starts.len() > 3);
        let displayed: String = (0..pages.starts.len())
            .map(|index| {
                let page = pages.page(index);
                assert!(page.len() <= 4096);
                page
            })
            .collect();
        assert_eq!(displayed, profile);
    }
}
