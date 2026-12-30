//! Three-way review of a persisted draft against the current host snapshot.

use super::field_merge::{Field, SiteMerge, merge_site};
use super::{OnlineError, SharedData, Snapshot, WorkingFile, new_request_id, working_session};
use crate::app::online_api::{NodeChange, RecoveryContext, check_node_bytes};
use crate::graph::models::{NodeId, NodeProfile};
use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Choice {
    Host,
    Mine,
}

#[derive(Clone, Default, PartialEq, Eq)]
pub(super) struct Selection {
    pub(super) sites: BTreeMap<NodeId, Choice>,
    pub(super) fields: BTreeMap<NodeId, BTreeMap<Field, Choice>>,
    pub(super) settings: Option<Choice>,
    pub(super) include_unopposed: bool,
}

pub(super) struct SiteReview {
    pub(super) id: NodeId,
    pub(super) prior: Option<NodeProfile>,
    pub(super) mine: Option<NodeProfile>,
    pub(super) host: Option<NodeProfile>,
    pub(super) opposed: bool,
    pub(super) aim_identity_conflict: bool,
    pub(super) merge: Option<SiteMerge>,
    pub(super) catalog_changed: bool,
    pub(super) identity_only: bool,
    matching: bool,
}

impl SiteReview {
    pub(super) fn already_on_host(&self) -> bool {
        self.matching && !self.aim_identity_conflict
    }

    pub(super) fn conflicts(&self) -> &[Field] {
        self.merge.as_ref().map_or(&[], |merge| &merge.conflicts)
    }

    pub(super) fn needs_new_id(&self, next_id: NodeId) -> bool {
        self.mine.is_some()
            && !self.identity_only
            && ((self.prior.is_none() && self.host.is_some())
                || (self.host.is_none() && self.id < next_id))
    }

    pub(super) fn name(&self) -> String {
        let name = self
            .mine
            .as_ref()
            .or(self.host.as_ref())
            .or(self.prior.as_ref())
            .map(|site| site.name.trim())
            .filter(|name| !name.is_empty());
        name.map_or_else(
            || format!("Site #{}", self.id),
            |name| format!("{name} · Site #{}", self.id),
        )
    }
}

pub(super) struct SettingsReview {
    pub(super) prior: SharedData,
    pub(super) mine: SharedData,
    pub(super) host: SharedData,
    pub(super) opposed: bool,
    pub(super) aim_identity_conflict: bool,
}

impl SettingsReview {
    pub(super) fn already_on_host(&self) -> bool {
        same_settings(&self.mine, &self.host) && !self.aim_identity_conflict
    }
}

pub(super) struct Preview {
    pub(super) latest: Arc<Snapshot>,
    pub(super) sites: Vec<SiteReview>,
    pub(super) settings: Option<SettingsReview>,
    pub(super) epoch_changed: bool,
    pub(super) unknown_outcome: bool,
    replaced_epoch_sites: HashSet<NodeId>,
    baseline: Arc<Snapshot>,
    local: Arc<super::MeshState>,
}

pub(super) struct Plan {
    pub(super) file: WorkingFile,
    pub(super) shared: SharedData,
}

impl Preview {
    #[cfg(test)]
    pub(super) fn build(file: &WorkingFile, latest: Arc<Snapshot>) -> Result<Self, OnlineError> {
        Self::build_checked(file, latest, &AtomicBool::new(false))
    }

    pub(super) fn build_checked(
        file: &WorkingFile,
        latest: Arc<Snapshot>,
        cancel: &AtomicBool,
    ) -> Result<Self, OnlineError> {
        if latest.id != file.snapshot.id || latest.access != file.snapshot.access {
            return Err(OnlineError::InvalidResponse);
        }
        let mine = SharedData::project(&file.local)?;
        let baseline = &file.snapshot;
        let saved_review = file.recovery.as_deref();
        if saved_review.is_some_and(|review| {
            review.required_sites.len() > 2 * crate::app::online_api::MAX_NODES
        }) {
            return Err(OnlineError::TooLarge);
        }
        let epoch_changed = baseline.epoch != latest.epoch;
        let unknown_outcome = saved_review.is_none_or(|review| review.unknown_outcome);
        let compare_every_change = unknown_outcome || epoch_changed;
        let prior_upload = file.prepared.as_ref().filter(|_| compare_every_change);
        let sent_sites: BTreeMap<_, _> = prior_upload
            .into_iter()
            .flat_map(|request| {
                request.request().changes.iter().map(|change| match change {
                    NodeChange::Create { node } | NodeChange::Update { node, .. } => {
                        (node.id, change)
                    }
                    NodeChange::Delete { id, .. } => (*id, change),
                })
            })
            .collect();
        let before = sites_by_id(&baseline.data);
        let host = sites_by_id(&latest.data);
        let draft = sites_by_id(&mine);
        if draft.len() != mine.nodes.len()
            || host.len() != latest.data.nodes.len()
            || before.len() != baseline.data.nodes.len()
        {
            return Err(OnlineError::InvalidProfile(
                "Duplicate site IDs must be resolved before review.".into(),
            ));
        }
        let mut replaced_epoch_sites: HashSet<_> = before
            .iter()
            .filter(|(id, site)| epoch_changed && host.get(id) != Some(*site))
            .map(|(id, _)| *id)
            .chain(file.epoch_drafts.iter().copied())
            .collect();
        let before_rev: BTreeMap<_, _> = baseline
            .revisions
            .iter()
            .map(|row| (row.id, row.revision))
            .collect();
        let host_rev: BTreeMap<_, _> = latest
            .revisions
            .iter()
            .map(|row| (row.id, row.revision))
            .collect();
        let mut sites = Vec::new();
        let retained_ids = saved_review
            .into_iter()
            .flat_map(|review| review.required_sites.keys());
        let all_ids: std::collections::BTreeSet<_> = before
            .keys()
            .chain(draft.keys())
            .chain(sent_sites.keys())
            .chain(retained_ids)
            .chain(file.epoch_drafts.iter())
            .copied()
            .collect();
        for id in all_ids {
            if cancel.load(Ordering::Relaxed) {
                return Err(OnlineError::InvalidInput);
            }
            let before_site = before.get(&id).copied();
            let local_site = draft.get(&id).copied();
            let host_site = host.get(&id).copied();
            if before_site == local_site
                && !file.epoch_drafts.contains(&id)
                && !saved_review.is_some_and(|review| review.required_sites.contains_key(&id))
                && !sent_sites.contains_key(&id)
            {
                continue;
            }
            let stored = saved_review.and_then(|review| review.required_sites.get(&id));
            // Host profiles are wire-bounded. Drafts and retained priors can
            // come from a much larger working file. Bound the key union too.
            for node in local_site
                .into_iter()
                .chain(stored.and_then(Option::as_ref))
            {
                check_node_bytes(&node.attributes)?;
            }
            let prior = stored.map_or_else(|| before_site.cloned(), Clone::clone);
            if prior.as_ref().is_some_and(|node| node.id != id) {
                return Err(OnlineError::InvalidResponse);
            }
            // A retained creation has no shared ancestor. Rebasing the file
            // onto a host that used the same number never grants it one.
            // A restore can also free a previously shared ID for a same-ID
            // Create. Only offer adoption when that exact unconfirmed upload
            // matches both the current host and the saved draft in this epoch.
            if prior.is_none() {
                let submitted_match = unknown_outcome
                    && !epoch_changed
                    && file.epoch_drafts.contains(&id)
                    && local_site == host_site
                    && matches!(sent_sites.get(&id), Some(NodeChange::Create { node })
                        if Some(node.as_ref()) == host_site);
                if !submitted_match {
                    replaced_epoch_sites.remove(&id);
                }
            }
            let catalog_changed = local_site
                .is_some_and(|site| catalog_changed_for(site, &baseline.data, &latest.data));
            let merge = match (&prior, local_site, host_site) {
                (Some(base), Some(local), Some(remote))
                    if !compare_every_change && !replaced_epoch_sites.contains(&id) =>
                {
                    Some(merge_site(base, local, remote))
                }
                _ => None,
            };
            let opposed = compare_every_change
                || replaced_epoch_sites.contains(&id)
                || stored.is_some()
                || catalog_changed
                || local_site
                    .and_then(|site| site.antenna_azimuth_target_id)
                    .is_some_and(|target| !host.contains_key(&target))
                || merge.as_ref().map_or_else(
                    || {
                        before_rev.get(&id) != host_rev.get(&id)
                            || before_site != host_site
                            || (before_site.is_none() && id < latest.next_node_id)
                    },
                    |merge| !merge.conflicts.is_empty(),
                );
            // A lost reply can leave the host with exactly our values. That
            // does not establish which occupant owns local-only information.
            let identity_only = replaced_epoch_sites.contains(&id)
                && local_site.is_some()
                && local_site == host_site;
            sites.push(SiteReview {
                id,
                identity_only,
                matching: !identity_only
                    && (prior.is_some() || host_site.is_none())
                    && (local_site == host_site
                        || merge.as_ref().is_some_and(|merge| {
                            merge.conflicts.is_empty() && Some(&merge.automatic) == host_site
                        })),
                prior,
                mine: local_site.cloned(),
                host: host_site.cloned(),
                opposed,
                aim_identity_conflict: false,
                merge,
                catalog_changed,
            });
        }
        let ambiguous_aims: HashSet<_> = sites
            .iter()
            .filter(|site| !site.already_on_host() && site.needs_new_id(latest.next_node_id))
            .map(|site| site.id)
            .chain(replaced_epoch_sites.iter().copied())
            .collect();
        for site in &mut sites {
            if site.mine.as_ref().is_some_and(|draft| {
                draft
                    .antenna_azimuth_target_id
                    .is_some_and(|id| ambiguous_aims.contains(&id))
            }) {
                site.opposed = true;
                site.aim_identity_conflict = true;
                site.merge = None;
            }
        }

        let retained_settings = saved_review.and_then(|review| review.prior_settings.as_deref());
        let settings_aim_conflict = aims_at_any(&mine, &ambiguous_aims);
        let settings = (!same_settings(&baseline.data, &mine)
            || retained_settings.is_some()
            || settings_aim_conflict
            || prior_upload.is_some_and(|request| request.request().metadata.is_some()))
        .then(|| SettingsReview {
            prior: settings_only(retained_settings.unwrap_or(&baseline.data)),
            mine: settings_only(&mine),
            host: settings_only(&latest.data),
            opposed: compare_every_change
                || retained_settings.is_some()
                || baseline.metadata_revision != latest.metadata_revision
                || !same_settings(&baseline.data, &latest.data)
                || settings_aim_conflict,
            aim_identity_conflict: settings_aim_conflict,
        });
        Ok(Self {
            latest,
            sites,
            settings,
            epoch_changed,
            unknown_outcome,
            replaced_epoch_sites,
            baseline: file.snapshot.clone(),
            local: file.local.clone(),
        })
    }

    pub(super) fn matches(&self, file: &WorkingFile) -> bool {
        Arc::ptr_eq(&self.baseline, &file.snapshot) && Arc::ptr_eq(&self.local, &file.local)
    }

    // Re-check every selected value against the newly fetched host. A bulk
    // approval must never silently expand to include newly unopposed sites.
    pub(super) fn carry(&self, old: &Preview, mut selection: Selection) -> Selection {
        if self.latest.id != old.latest.id
            || self.latest.epoch != old.latest.epoch
            || self.latest.access != old.latest.access
            || !Arc::ptr_eq(&old.local, &self.local)
            || !Arc::ptr_eq(&old.baseline, &self.baseline)
        {
            return Selection::default();
        }
        if self.latest != old.latest {
            selection.include_unopposed = false;
        }
        if self.replaced_epoch_sites != old.replaced_epoch_sites {
            return Selection::default();
        }
        let catalog_changed = !same_settings(&self.latest.data, &old.latest.data)
            || self.latest.metadata_revision != old.latest.metadata_revision;
        if catalog_changed
            || self.settings.as_ref().map(|s| s.aim_identity_conflict)
                != old.settings.as_ref().map(|s| s.aim_identity_conflict)
        {
            selection.settings = None;
        }
        let previous: BTreeMap<_, _> = old.sites.iter().map(|site| (site.id, site)).collect();
        let current: BTreeMap<_, _> = self.sites.iter().map(|site| (site.id, site)).collect();
        selection.sites.retain(|id, _| {
            let (Some(a), Some(b)) = (previous.get(id), current.get(id)) else {
                return false;
            };
            !catalog_changed
                && a.host == b.host
                && a.prior == b.prior
                && a.mine == b.mine
                && a.opposed == b.opposed
                && a.aim_identity_conflict == b.aim_identity_conflict
                && a.needs_new_id(old.latest.next_node_id)
                    == b.needs_new_id(self.latest.next_node_id)
                && b.conflicts().is_empty()
        });
        selection.fields.retain(|id, choices| {
            let (Some(a), Some(b)) = (previous.get(id), current.get(id)) else {
                return false;
            };
            let (Some(left), Some(right)) = (&a.host, &b.host) else {
                return false;
            };
            choices.retain(|field, _| {
                (!catalog_changed
                    || !matches!(
                        field,
                        Field::System | Field::Radio | Field::Groups | Field::Height | Field::Aim
                    ))
                    && b.conflicts().binary_search(field).is_ok()
                    && a.conflicts().binary_search(field).is_ok()
                    && field.same(left, right)
            });
            !choices.is_empty()
        });
        selection
    }

    #[cfg(test)]
    pub(super) fn apply(
        &self,
        file: WorkingFile,
        selection: &Selection,
        receipt_scope: [u8; 32],
    ) -> Result<WorkingFile, OnlineError> {
        self.stage(file, selection, receipt_scope, &AtomicBool::new(false))
            .map(|plan| plan.file)
    }

    /// Build one request from the approved subset and keep the rest in the local state.
    /// A later race can still reject this request atomically at the host.
    pub(super) fn stage(
        &self,
        mut file: WorkingFile,
        selection: &Selection,
        receipt_scope: [u8; 32],
        cancel: &AtomicBool,
    ) -> Result<Plan, OnlineError> {
        if !self.matches(&file) {
            return Err(OnlineError::InvalidResponse);
        }
        let mut outbound = self.latest.data.clone();
        let mut rows: BTreeMap<_, _> = outbound
            .nodes
            .drain(..)
            .map(|site| (site.id, site))
            .collect();
        let mut retained = Vec::new();
        let mut next_id = self.latest.next_node_id;
        let mut reserved: HashSet<_> = rows.keys().copied().collect();
        reserved.extend(self.sites.iter().map(|site| site.id));
        let mut remap = BTreeMap::new();
        for site in self.sites.iter().filter(|site| {
            self.site_choice(site, selection) == Some(Choice::Mine)
                && site.needs_new_id(self.latest.next_node_id)
        }) {
            while reserved.contains(&next_id) {
                next_id = next_id.checked_add(1).ok_or(OnlineError::TooLarge)?;
            }
            remap.insert(site.id, next_id);
            next_id = next_id.checked_add(1).ok_or(OnlineError::TooLarge)?;
        }
        let mut retained_without_identity = HashSet::new();
        let mut kept_draft_identities = HashSet::new();
        let mut draft_sources = HashSet::new();
        for site in &self.sites {
            if cancel.load(Ordering::Relaxed) {
                return Err(OnlineError::InvalidInput);
            }
            match self.site_choice(site, selection) {
                Some(Choice::Host)
                    if (site.prior.is_none() || site.host.is_none()) && !site.already_on_host() =>
                {
                    retained_without_identity.insert(site.id);
                }
                Some(Choice::Host) => {}
                Some(Choice::Mine) => {
                    if site.mine.is_some() {
                        kept_draft_identities.insert(site.id);
                    }
                    if let (Some(merge), Some(mine)) = (&site.merge, &site.mine) {
                        let merged = merge
                            .resolve(mine, selection.fields.get(&site.id))
                            .ok_or(OnlineError::InvalidInput)?;
                        // A host aim can point to the host occupant of a
                        // colliding ID. Only remap a draft's own aim.
                        rows.insert(site.id, merged);
                    } else {
                        if site.mine.is_some() {
                            draft_sources.insert(remap.get(&site.id).copied().unwrap_or(site.id));
                        }
                        set_site(&mut rows, site, &remap);
                    }
                }
                None => retained.push(site),
            }
        }
        let mut sending_settings = false;
        let retained_settings = self.settings.as_ref().filter(|settings| {
            let choice = if settings.already_on_host() {
                Some(Choice::Host)
            } else {
                selection.settings.or({
                    if selection.include_unopposed && !settings.opposed {
                        Some(Choice::Mine)
                    } else {
                        None
                    }
                })
            };
            if choice == Some(Choice::Mine) {
                sending_settings = true;
                set_settings(&mut outbound, &settings.mine, &remap);
            }
            choice.is_none()
        });

        let deferred_ids: HashSet<_> = retained.iter().map(|site| site.id).collect();
        let mut surviving_drafts = kept_draft_identities.clone();
        surviving_drafts.extend(
            retained
                .iter()
                .filter_map(|site| site.mine.as_ref().map(|mine| mine.id)),
        );
        let mut discarded_aims = retained_without_identity;
        discarded_aims.extend(
            self.replaced_epoch_sites
                .difference(&surviving_drafts)
                .copied(),
        );
        if retained.iter().any(|site| {
            site.mine.as_ref().is_some_and(|draft| {
                draft
                    .antenna_azimuth_target_id
                    .is_some_and(|id| discarded_aims.contains(&id))
            })
        }) || retained_settings
            .is_some_and(|settings| aims_at_any(&settings.mine, &discarded_aims))
        {
            return Err(OnlineError::InvalidProfile(
                "A draft site or radio system still aims at a site whose identity changed. Keep the target site, or update the affected aim in your draft before applying the review.".into(),
            ));
        }

        let unsafe_targets: HashSet<_> = retained
            .iter()
            .filter(|site| {
                site.needs_new_id(self.latest.next_node_id)
                    || self.replaced_epoch_sites.contains(&site.id)
            })
            .map(|site| site.id)
            .chain(discarded_aims.iter().copied())
            .collect();
        let uses_unsafe_target =
            |target: Option<NodeId>| target.is_some_and(|id| unsafe_targets.contains(&id));
        if self.sites.iter().any(|site| {
            self.site_choice(site, selection) == Some(Choice::Mine)
                && site
                    .mine
                    .as_ref()
                    .is_some_and(|mine| uses_unsafe_target(mine.antenna_azimuth_target_id))
        }) || self.settings.as_ref().is_some_and(|settings| {
            sending_settings
                && settings
                    .mine
                    .systems
                    .values()
                    .any(|system| uses_unsafe_target(system.antenna_azimuth_target_id))
        }) {
            return Err(OnlineError::InvalidProfile(
                "Resolve the referenced draft site before sending an antenna aim that uses it."
                    .into(),
            ));
        }

        outbound.nodes = rows.values().cloned().collect();
        // Check the other direction as well. A host aim can survive in a
        // merged site even when the draft profile never had an aim. IDs alone
        // cannot distinguish the two occupants once we overlay a deferred row.
        let shadowed: HashSet<_> = retained
            .iter()
            .filter(|site| {
                site.host.is_some()
                    && site.mine.is_some()
                    && (site.prior.is_none() || self.replaced_epoch_sites.contains(&site.id))
            })
            .map(|site| site.id)
            .collect();
        let overwritten: HashSet<_> = self
            .sites
            .iter()
            .filter(|site| {
                self.replaced_epoch_sites.contains(&site.id)
                    && kept_draft_identities.contains(&site.id)
                    && !remap.contains_key(&site.id)
                    && rows.get(&site.id) != site.host.as_ref()
            })
            .map(|site| site.id)
            .collect();
        let host_aim_rebound = outbound.nodes.iter().any(|node| {
            node.antenna_azimuth_target_id.is_some_and(|target| {
                (shadowed.contains(&target) && !deferred_ids.contains(&node.id))
                    || (overwritten.contains(&target) && !draft_sources.contains(&node.id))
            })
        }) || (!sending_settings
            && (aims_at_any(&outbound, &overwritten)
                || (retained_settings.is_none() && aims_at_any(&outbound, &shadowed))));
        if host_aim_rebound {
            return Err(OnlineError::InvalidProfile(
                "A host antenna would aim at a different site in your working file. Resolve the target site's identity before applying these changes.".into(),
            ));
        }
        outbound.validate_review()?;
        let request = self.latest.diff(&outbound, new_request_id()?)?;
        let prepared = if request.is_empty() {
            None
        } else {
            Some(Arc::new(request.prepare()?))
        };
        let recovery = (!retained.is_empty() || retained_settings.is_some()).then(|| {
            Arc::new(RecoveryContext {
                required_sites: retained
                    .iter()
                    .filter(|site| site.opposed || site.prior != site.host)
                    .map(|site| {
                        // A matching same-ID Create now has an observed host
                        // profile. Keep it as the next comparison baseline
                        // when the old request is retired, still requiring a
                        // decision. A never-shared creation stays absent.
                        let prior = if site.identity_only && site.prior.is_none() {
                            site.host.clone()
                        } else {
                            site.prior.clone()
                        };
                        (site.id, prior)
                    })
                    .collect(),
                prior_settings: retained_settings
                    .filter(|settings| settings.opposed)
                    .map(|settings| Arc::new(settings.prior.clone())),
                unknown_outcome: self.unknown_outcome || self.epoch_changed,
            })
        });
        let shared = outbound.clone();
        for site in retained {
            set_site(&mut rows, site, &remap);
        }
        if let Some(settings) = retained_settings {
            set_settings(&mut outbound, &settings.mine, &remap);
        }
        outbound.nodes = rows.into_values().collect();
        outbound.validate_review()?;
        let highest_id = outbound
            .nodes
            .last()
            .map_or(1, |site| site.id.saturating_add(1));
        let mut state = outbound.into_mesh_state(next_id.max(highest_id));
        let mut workspace = (*file.local).clone();
        // A different host site can now occupy the draft site's original ID.
        // Move local node settings to the new ID along with the approved site.
        for site in &mut workspace.nodes {
            if let Some(id) = remap.get(&site.id) {
                site.id = *id;
            }
        }
        if !remap.is_empty() {
            remap_workspace(&mut workspace.config, &remap);
        }
        // Filter original identities before mapping them. A kept or deferred
        // draft owns its private fields, even across a changed host epoch.
        let durable_ids = file
            .local
            .nodes
            .iter()
            .filter(|node| !discarded_aims.contains(&node.id))
            .map(|node| remap.get(&node.id).copied().unwrap_or(node.id))
            .collect();
        super::preserve_workspace_for_ids(&mut state, &workspace, &durable_ids);
        crate::graph::radio::validate_sites(&state.nodes).map_err(OnlineError::InvalidProfile)?;
        file.snapshot = self.latest.clone();
        // Explicitly keeping an identical profile needs no new receipt. An
        // unrelated upload must not prolong that site's recovery marker.
        file.epoch_drafts = Arc::new(
            overwritten
                .into_iter()
                .chain(
                    self.replaced_epoch_sites
                        .intersection(&deferred_ids)
                        .filter(|id| surviving_drafts.contains(id))
                        .copied(),
                )
                .collect(),
        );
        file.local = Arc::new(state);
        file.last_loaded_at = working_session::unix_seconds();
        file.sync_blocked = prepared.is_none() && recovery.is_some();
        file.prepared_scope = prepared.as_ref().map(|_| receipt_scope);
        file.prepared = prepared;
        file.recovery = recovery;
        Ok(Plan { file, shared })
    }

    fn site_choice(&self, site: &SiteReview, selection: &Selection) -> Option<Choice> {
        if site.already_on_host() {
            Some(Choice::Host)
        } else if !site.conflicts().is_empty() {
            selection
                .fields
                .get(&site.id)
                .filter(|choices| {
                    site.conflicts()
                        .iter()
                        .all(|field| choices.contains_key(field))
                })
                .map(|_| Choice::Mine)
        } else {
            selection.sites.get(&site.id).copied().or({
                if selection.include_unopposed && !site.opposed {
                    Some(Choice::Mine)
                } else {
                    None
                }
            })
        }
    }
}

fn settings_only(data: &SharedData) -> SharedData {
    SharedData {
        frequency_mhz: data.frequency_mhz,
        systems: data.systems.clone(),
        groups: data.groups.clone(),
        nodes: Vec::new(),
    }
}

fn same_settings(left: &SharedData, right: &SharedData) -> bool {
    left.frequency_mhz == right.frequency_mhz
        && left.systems == right.systems
        && left.groups == right.groups
}

fn aims_at_any(settings: &SharedData, sites: &HashSet<NodeId>) -> bool {
    settings.systems.values().any(|system| {
        system
            .antenna_azimuth_target_id
            .is_some_and(|id| sites.contains(&id))
    })
}

fn sites_by_id(data: &SharedData) -> BTreeMap<NodeId, &NodeProfile> {
    data.nodes.iter().map(|site| (site.id, site)).collect()
}

fn catalog_changed_for(site: &NodeProfile, before: &SharedData, latest: &SharedData) -> bool {
    site.system_id.as_ref().is_some_and(|id| {
        !latest.systems.contains_key(id) || before.systems.get(id) != latest.systems.get(id)
    }) || site
        .groups
        .iter()
        .any(|id| !latest.groups.contains_key(id) || before.groups.get(id) != latest.groups.get(id))
}

fn set_site(
    rows: &mut BTreeMap<NodeId, NodeProfile>,
    site: &SiteReview,
    remap: &BTreeMap<NodeId, NodeId>,
) {
    if let Some(mine) = &site.mine {
        let mut mine = mine.clone();
        mine.id = remap.get(&mine.id).copied().unwrap_or(mine.id);
        remap_target(&mut mine.antenna_azimuth_target_id, remap);
        rows.insert(mine.id, mine);
    } else {
        rows.remove(&site.id);
    }
}

fn set_settings(outbound: &mut SharedData, mine: &SharedData, remap: &BTreeMap<NodeId, NodeId>) {
    outbound.frequency_mhz = mine.frequency_mhz;
    outbound.systems.clone_from(&mine.systems);
    for system in outbound.systems.values_mut() {
        remap_target(&mut system.antenna_azimuth_target_id, remap);
    }
    outbound.groups.clone_from(&mine.groups);
}

fn remap_target(target: &mut Option<NodeId>, remap: &BTreeMap<NodeId, NodeId>) {
    if let Some(id) = target
        && let Some(new_id) = remap.get(id)
    {
        *id = *new_id;
    }
}

fn remap_workspace(
    config: &mut crate::graph::routing::NetworkConfig,
    remap: &BTreeMap<NodeId, NodeId>,
) {
    let replace = |id: &mut NodeId| {
        if let Some(replacement) = remap.get(id) {
            *id = *replacement;
        }
    };
    if let Some(coverage) = &mut config.coverage_workspace {
        for id in coverage
            .selected_nodes
            .iter_mut()
            .chain(&mut coverage.selection_order)
        {
            replace(id);
        }
    }
    for link in Arc::make_mut(&mut config.directed_link_assumptions) {
        replace(&mut link.source_id);
        replace(&mut link.target_id);
    }
    if let Some(facilities) = &mut config.facilities {
        for facility in Arc::make_mut(facilities) {
            if let crate::analysis::facilities::FacilityServiceMode::GraphNode { node_id } =
                &mut facility.service
            {
                replace(node_id);
            }
        }
    }
}
