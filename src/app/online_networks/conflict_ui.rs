use super::conflict::{Choice, Preview, Selection, SettingsReview, SiteReview};
use super::{
    Job, OnlineError, Reply, RidgeCastApp, SharedData, Snapshot, SyncState, WorkingFile,
    working_session,
};
use crate::graph::models::{NodeId, NodeProfile};
use egui::{Context, Ui};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Clone)]
pub(super) struct PreparedReview {
    pub(super) preview: Arc<Preview>,
    selection: Selection,
    refreshed: bool,
    details: Arc<ReviewDetails>,
    staged: Option<Arc<FinalPreview>>,
}

struct FinalPreview {
    file: WorkingFile,
    shared: DetailPages,
    count: usize,
    changes: usize,
}

impl PreparedReview {
    pub(super) fn matches(&self, file: &WorkingFile) -> bool {
        self.preview.matches(file)
    }

    fn rebuild(
        file: &WorkingFile,
        latest: Snapshot,
        previous: Option<&Self>,
        selection: Selection,
        cancel: &AtomicBool,
    ) -> Result<Self, OnlineError> {
        let preview = Arc::new(Preview::build_checked(file, Arc::new(latest), cancel)?);
        let refreshed = previous.is_some_and(|old| old.preview.latest != preview.latest);
        let selection = match previous {
            Some(old) => preview.carry(&old.preview, selection),
            None => Selection::default(),
        };
        let details = Arc::new(ReviewDetails::build(&preview, cancel));
        Ok(Self {
            preview,
            selection,
            refreshed,
            details,
            staged: None,
        })
    }
}

#[derive(Default)]
struct ReviewDetails {
    sites: BTreeMap<NodeId, [Option<DetailPages>; 3]>,
    fields: BTreeMap<NodeId, Vec<[DetailPages; 3]>>,
    settings: [Option<DetailPages>; 3],
}

impl ReviewDetails {
    fn build(preview: &Preview, cancel: &AtomicBool) -> Self {
        let mut fields = BTreeMap::new();
        let sites = preview
            .sites
            .iter()
            .take_while(|_| !cancel.load(Ordering::Relaxed))
            .map(|site| {
                if let (Some(prior), Some(mine), Some(host)) = (&site.prior, &site.mine, &site.host)
                {
                    fields.insert(
                        site.id,
                        site.conflicts()
                            .iter()
                            .map(|field| {
                                [prior, mine, host]
                                    .map(|node| DetailPages::new(field.display(node)))
                            })
                            .collect(),
                    );
                }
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
        Self {
            sites,
            fields,
            settings,
        }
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
        let page = Self::select_page(ui, self.starts.len());
        ui.monospace(self.page(page));
    }

    fn select_page(ui: &mut Ui, count: usize) -> usize {
        let id = ui.make_persistent_id("conflict-review-page");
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
        page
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

#[derive(PartialEq, Eq)]
enum Step {
    Fetch,
    Preview,
    Apply,
}

impl RidgeCastApp {
    pub(super) fn online_conflict_ui(&mut self, ui: &mut Ui, review: &mut ConflictReview) {
        ui.heading("Review Sync Conflict");
        if self
            .online_networks
            .pending
            .as_ref()
            .is_some_and(|job| matches!(job.kind, Job::ApplyConflict { .. }))
            && action(
                ui,
                "Cancel Review",
                "Stop this check and keep your saved draft and previous choices.",
                None,
            )
        {
            self.network_document.cancel_load();
            self.online_networks.pending = None;
            return;
        }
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
            .filter(|preview| preview.matches(&active.file));
        if let Some(prepared) = preview {
            let preview = prepared.preview.clone();
            if !review
                .showing
                .as_ref()
                .is_some_and(|shown| Arc::ptr_eq(shown, &preview))
            {
                review.selection.clone_from(&prepared.selection);
                review.showing = Some(preview.clone());
            }
            if prepared.refreshed {
                ui.strong("The host changed. Check the updated values and any remaining choices before continuing.");
            }
            ui.add_enabled_ui(online_reason.is_none(), |ui| {
                show_preview(ui, &preview, &prepared.details, &mut review.selection);
            });
            let already_on_host = preview.sites.iter().any(SiteReview::already_on_host)
                || preview
                    .settings
                    .as_ref()
                    .is_some_and(SettingsReview::already_on_host);
            let has_selection = !review.selection.sites.is_empty()
                || !review.selection.fields.is_empty()
                || review.selection.settings.is_some()
                || review.selection.include_unopposed
                || already_on_host
                || (preview.sites.is_empty() && preview.settings.is_none());
            let incomplete = preview.sites.iter().any(|site| {
                review
                    .selection
                    .fields
                    .get(&site.id)
                    .is_some_and(|choices| choices.len() != site.conflicts().len())
            });
            let reason = online_reason
                .or(incomplete.then_some(
                    "Choose all disputed fields for this site, or leave all of them for later.",
                ))
                .or((!has_selection)
                    .then_some("Choose changes to apply or leave them in the working file."));
            if let Some(plan) = prepared
                .staged
                .as_ref()
                .filter(|_| prepared.selection == review.selection)
            {
                ui.strong(format!(
                    "Final shared network · {} sites · {} site changes",
                    plan.count, plan.changes
                ));
                if plan.file.recovery.is_some() {
                    ui.label("Undecided changes will stay in your working file.");
                }
                egui::CollapsingHeader::new("Preview final sites and settings")
                    .show(ui, |ui| plan.shared.show(ui)).header_response
                    .on_hover_text("Inspect the complete shared network after applying these choices and assigning new IDs.");
                if action(
                    ui,
                    "Apply Reviewed Changes",
                    "Verify the host again and apply this preview. Unresolved edits stay in your working file.",
                    reason,
                ) {
                    self.conflict_step(ui.ctx(), &review.selection, Step::Apply);
                }
            } else if action(
                ui,
                "Preview Final Network",
                "Check the selected sites, radio systems and antenna targets before applying.",
                reason,
            ) {
                self.conflict_step(ui.ctx(), &review.selection, Step::Preview);
            }
            if action(
                ui,
                "Check Host Again",
                "Fetch current data again and retain only choices that still match the reviewed values.",
                online_reason,
            ) {
                self.conflict_step(ui.ctx(), &review.selection, Step::Fetch);
            }
        } else {
            ui.label("Your edits are saved in this working file. Load the host’s current data to compare it with your draft.");
            if action(
                ui,
                "Load Host Version",
                "Compare the current shared sites and settings with your saved draft.",
                online_reason,
            ) {
                self.conflict_step(ui.ctx(), &Selection::default(), Step::Fetch);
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

    fn conflict_step(&mut self, ctx: &Context, selection: &Selection, step: Step) {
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
        let path = active.path.clone();
        let previous = self
            .online_networks
            .conflict_preview
            .as_ref()
            .filter(|review| review.matches(&file))
            .cloned();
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
                let result = client.open(&file.snapshot.id).and_then(|latest| {
                    if cancel.load(Ordering::Relaxed) {
                        return Ok(Reply::Cancelled);
                    }
                    let Some(mut review) = previous.filter(|old| old.matches(&file)) else {
                        return PreparedReview::rebuild(&file, latest, None, selection, &cancel)
                            .map(|review| Reply::ReviewReady(Box::new(review)));
                    };
                    if step == Step::Fetch || latest != *review.preview.latest {
                        return PreparedReview::rebuild(
                            &file,
                            latest,
                            Some(&review),
                            selection,
                            &cancel,
                        )
                        .map(|review| Reply::ReviewReady(Box::new(review)));
                    }
                    if step == Step::Apply {
                        let plan = review
                            .staged
                            .filter(|_| review.selection == selection)
                            .ok_or(OnlineError::InvalidInput)?;
                        let opened = working_session::open_file(
                            plan.file.clone(),
                            path,
                            Some(client),
                            true,
                            true,
                        );
                        return Ok(Reply::Opened(Box::new(opened)));
                    }
                    let plan =
                        review
                            .preview
                            .stage(file, &selection, client.receipt_scope(), &cancel)?;
                    let changes = plan
                        .file
                        .prepared
                        .as_ref()
                        .map_or(0, |req| req.request().changes.len());
                    review.staged = Some(Arc::new(FinalPreview {
                        count: plan.shared.nodes.len(),
                        changes,
                        shared: display_value(&plan.shared).ok_or(OnlineError::InvalidInput)?,
                        file: plan.file,
                    }));
                    review.selection = selection;
                    review.refreshed = false;
                    Ok(Reply::ReviewReady(Box::new(review)))
                });
                if cancel.load(Ordering::Relaxed) {
                    Reply::Cancelled
                } else {
                    result.unwrap_or_else(Reply::Failed)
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
                site_review_ui(ui, site, preview.latest.next_node_id, details, selection);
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
                    if site.prior != site.host {
                        site_summary(
                            ui,
                            "Current host",
                            site.host.as_ref(),
                            &details.sites[&site.id][2],
                        );
                        ui.label("The preview combines the independent changes.");
                    }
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
            .on_hover_text("Approve the listed independent changes, including edits to different fields of the same site.");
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
    review: &ReviewDetails,
    selection: &mut Selection,
) {
    let details = &review.sites[&site.id];
    site_summary(ui, "Previous host", site.prior.as_ref(), &details[0]);
    site_summary(ui, "Your draft", site.mine.as_ref(), &details[1]);
    site_summary(ui, "Current host", site.host.as_ref(), &details[2]);
    if site.catalog_changed {
        ui.label("A referenced radio system or group changed on the host. Check the catalog in the final preview.");
    }
    if !site.conflicts().is_empty() {
        ui.label("Choose every disputed field to include this site, or leave all for later. Independent edits are combined.");
        let choices = selection.fields.entry(site.id).or_default();
        const FIELDS_PER_PAGE: usize = 8;
        let page = DetailPages::select_page(ui, site.conflicts().len().div_ceil(FIELDS_PER_PAGE));
        for (field, values) in site
            .conflicts()
            .iter()
            .zip(&review.fields[&site.id])
            .skip(page * FIELDS_PER_PAGE)
            .take(FIELDS_PER_PAGE)
        {
            ui.push_id(field, |ui| {
                ui.strong(field.label());
                for (label, value) in ["Previous host", "Your draft", "Current host"]
                    .into_iter()
                    .zip(values)
                {
                    ui.push_id(label, |ui| {
                        ui.label(label);
                        value.show(ui);
                    });
                }
                let mut selected = choices.get(field).copied();
                field_choice(ui, &mut selected);
                if let Some(choice) = selected {
                    choices.insert(field.clone(), choice);
                } else {
                    choices.remove(field);
                }
            });
        }
        if choices.is_empty() {
            selection.fields.remove(&site.id);
        }
        return;
    }
    let mut selected = selection.sites.get(&site.id).copied();
    let (label, tip) = if site.identity_only {
        identity_options(ui)
    } else if site.mine.is_none() {
        (
            "Delete host site",
            "Send a deletion of the current host site. This removes it for everyone who opens the network.",
        )
    } else if site.needs_new_id(next_id) {
        (
            "Add as new site",
            "Add your draft as a new site. This leaves any site now using the original ID alone.",
        )
    } else if site.merge.is_some() {
        (
            "Keep merged changes",
            "Combine independent edits with the current host version.",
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

fn identity_options(ui: &mut Ui) -> (&'static str, &'static str) {
    ui.label("The shared values match, but this ID may refer to another site after a host restore. Keep your identity to retain the inventory key, local settings and references. Use the host version to discard them.");
    (
        "Keep my site identity",
        "Treat the current host site as your draft and retain its private settings without uploading the matching values again.",
    )
}

fn field_choice(ui: &mut Ui, selected: &mut Option<Choice>) {
    choice_buttons(
        ui,
        selected,
        "Keep my value",
        "Keep your draft value for this field or related set of fields.",
    );
}

fn choice_buttons(ui: &mut Ui, selected: &mut Option<Choice>, mine_label: &str, mine_tip: &str) {
    ui.horizontal_wrapped(|ui| {
        ui.radio_value(selected, Some(Choice::Host), "Use host version")
            .on_hover_text("Keep the current host version and remove this edit from your draft when you apply.");
        ui.radio_value(selected, Some(Choice::Mine), mine_label)
            .on_hover_text(mine_tip);
        ui.radio_value(selected, None, "Decide later")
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
    use super::{Choice, DetailPages, choice_buttons, field_choice, identity_options};
    use crate::app::test_frame::RunTestFrame;
    use egui::{Event, Key, Modifiers, Shape};

    #[test]
    fn online_three_way_fields_controls() {
        check_choices(field_choice, "Keep my value", "Keep your draft value");
    }

    #[test]
    fn online_epoch_record_identity_controls() {
        check_choices(
            |ui, choice| {
                let (label, tip) = identity_options(ui);
                choice_buttons(ui, choice, label, tip);
            },
            "Keep my site identity",
            "retain its private settings",
        );
    }

    fn check_choices(draw: fn(&mut egui::Ui, &mut Option<Choice>), label: &str, tooltip: &str) {
        let ctx = egui::Context::default();
        ctx.set_pixels_per_point(2.);
        ctx.all_styles_mut(|s| {
            s.animation_time = 0.;
            s.interaction.tooltip_delay = 0.;
        });
        let mut selected = None;
        let mut frame = |enabled, events| {
            let output = ctx.run_test_frame(
                egui::RawInput {
                    time: Some(ctx.input(|i| i.time) + 0.2),
                    events,
                    ..Default::default()
                },
                |ui| {
                    ui.add_enabled_ui(enabled, |ui| draw(ui, &mut selected));
                },
            );
            (selected, output)
        };
        frame(false, vec![]);
        let pos = frame(false, vec![])
            .1
            .shapes
            .into_iter()
            .find_map(|s| match s.shape {
                Shape::Text(t) if t.galley.text() == label => {
                    Some(t.visual_bounding_rect().center())
                }
                _ => None,
            })
            .unwrap();
        let pointer = |pressed| Event::PointerButton {
            pos,
            pressed,
            button: egui::PointerButton::Primary,
            modifiers: Modifiers::NONE,
        };
        frame(false, vec![Event::PointerMoved(pos), pointer(true)]);
        assert!(frame(false, vec![pointer(false)]).0.is_none());
        frame(true, vec![Event::PointerMoved(pos)]);
        frame(true, vec![]);
        assert!(
            frame(true, vec![])
                .1
                .shapes
                .iter()
                .any(|s| matches!(&s.shape, Shape::Text(t) if t.galley.text().contains(tooltip)))
        );
        frame(true, vec![pointer(true)]);
        assert!(frame(true, vec![pointer(false)]).0 == Some(Choice::Mine));
        let key = |key| Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        };
        frame(true, vec![key(Key::Tab)]);
        frame(true, vec![]);
        assert!(frame(true, vec![key(Key::Enter)]).0 != Some(Choice::Mine));
    }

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
