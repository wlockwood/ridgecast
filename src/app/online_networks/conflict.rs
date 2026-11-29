//! Three-way review of a persisted draft against the current host snapshot.

use super::{OnlineError, SharedData, Snapshot, WorkingFile, new_request_id, working_session};
use crate::app::online_api::{NodeChange, RecoveryContext};
use crate::graph::models::{NodeId, NodeProfile};
use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Choice {
    Host,
    Mine,
}

#[derive(Clone, Default)]
pub(super) struct Selection {
    pub(super) sites: BTreeMap<NodeId, Choice>,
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
}

impl SiteReview {
    pub(super) fn already_on_host(&self) -> bool {
        self.mine == self.host && !self.aim_identity_conflict
    }

    pub(super) fn needs_new_id(&self, next_id: NodeId) -> bool {
        self.mine.is_some()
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
    pub(super) checked_at: Option<u64>,
    pub(super) sites: Vec<SiteReview>,
    pub(super) settings: Option<SettingsReview>,
    pub(super) epoch_changed: bool,
    pub(super) unknown_outcome: bool,
    replaced_epoch_sites: HashSet<NodeId>,
}

impl Preview {
    pub(super) fn build(file: &WorkingFile, latest: Arc<Snapshot>) -> Result<Self, OnlineError> {
        if latest.id != file.snapshot.id || latest.access != file.snapshot.access {
            return Err(OnlineError::InvalidResponse);
        }
        let checked_at = working_session::unix_seconds();
        let mine = SharedData::project(&file.local)?;
        let baseline = &file.snapshot;
        let saved_review = file.recovery.as_deref();
        let epoch_changed = baseline.epoch != latest.epoch;
        let unknown_outcome = saved_review.is_none_or(|review| review.unknown_outcome);
        let compare_every_change = unknown_outcome || epoch_changed;
        let prior_upload = file.prepared.as_ref().filter(|_| compare_every_change);
        let sent_sites: HashSet<_> = prior_upload
            .into_iter()
            .flat_map(|request| {
                request.request().changes.iter().map(|change| match change {
                    NodeChange::Create { node } | NodeChange::Update { node, .. } => node.id,
                    NodeChange::Delete { id, .. } => *id,
                })
            })
            .collect();
        let before = sites_by_id(&baseline.data);
        let host = sites_by_id(&latest.data);
        let draft = sites_by_id(&mine);
        let replaced_epoch_sites: HashSet<_> = before
            .iter()
            .filter(|(id, site)| epoch_changed && host.get(id) != Some(*site))
            .map(|(id, _)| *id)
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
            .chain(sent_sites.iter())
            .chain(retained_ids)
            .copied()
            .collect();
        for id in all_ids {
            let before_site = before.get(&id).copied();
            let local_site = draft.get(&id).copied();
            let host_site = host.get(&id).copied();
            if before_site == local_site
                && !saved_review.is_some_and(|review| review.required_sites.contains_key(&id))
                && !sent_sites.contains(&id)
            {
                continue;
            }
            let stored = saved_review.and_then(|review| review.required_sites.get(&id));
            let prior = stored.map_or_else(|| before_site.cloned(), Clone::clone);
            let opposed = compare_every_change
                || stored.is_some()
                || before_rev.get(&id) != host_rev.get(&id)
                || before_site != host_site
                || (before_site.is_none() && id < latest.next_node_id)
                || local_site.is_some_and(|site| {
                    catalog_changed_for(site, &baseline.data, &latest.data)
                        || site.antenna_azimuth_target_id.is_some_and(|target| {
                            !host.contains_key(&target)
                                && before_site.and_then(|site| site.antenna_azimuth_target_id)
                                    != Some(target)
                        })
                });
            sites.push(SiteReview {
                id,
                prior,
                mine: local_site.cloned(),
                host: host_site.cloned(),
                opposed,
                aim_identity_conflict: false,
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
            checked_at,
            sites,
            settings,
            epoch_changed,
            unknown_outcome,
            replaced_epoch_sites,
        })
    }

    /// Build one request from the approved subset and keep the rest in the local state.
    /// A later race can still reject this request atomically at the host.
    pub(super) fn apply(
        &self,
        mut file: WorkingFile,
        selection: &Selection,
        receipt_scope: [u8; 32],
    ) -> Result<WorkingFile, OnlineError> {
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
        for site in &self.sites {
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
                    set_site(&mut rows, site, &remap);
                }
                None => retained.push(site),
            }
        }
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
                set_settings(&mut outbound, &settings.mine, &remap);
            }
            choice.is_none()
        });

        let mut discarded_aims = retained_without_identity.clone();
        discarded_aims.extend(
            self.replaced_epoch_sites
                .difference(&kept_draft_identities)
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
            .filter(|site| site.needs_new_id(self.latest.next_node_id))
            .map(|site| site.id)
            .chain(discarded_aims)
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
            !settings.already_on_host()
                && retained_settings.is_none()
                && selection.settings != Some(Choice::Host)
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
                    .filter(|site| site.opposed)
                    .map(|site| (site.id, site.prior.clone()))
                    .collect(),
                prior_settings: retained_settings
                    .filter(|settings| settings.opposed)
                    .map(|settings| Arc::new(settings.prior.clone())),
                unknown_outcome: false,
            })
        });
        for site in retained {
            set_site(&mut rows, site, &remap);
        }
        if let Some(settings) = retained_settings {
            set_settings(&mut outbound, &settings.mine, &remap);
        }
        outbound.nodes = rows.into_values().collect();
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
        let independently_matched: HashSet<_> = if self.epoch_changed {
            let host = sites_by_id(&self.latest.data);
            file.snapshot
                .data
                .nodes
                .iter()
                .filter(|site| host.get(&site.id).copied() == Some(*site))
                .map(|site| site.id)
                .chain(remap.values().copied())
                .collect()
        } else {
            workspace.nodes.iter().map(|site| site.id).collect()
        };
        let durable_ids = independently_matched
            .difference(&retained_without_identity)
            .copied()
            .collect();
        super::preserve_workspace_for_ids(&mut state, &workspace, &durable_ids);
        file.snapshot = self.latest.clone();
        file.local = Arc::new(state);
        file.last_loaded_at = working_session::unix_seconds();
        file.sync_blocked = prepared.is_none() && recovery.is_some();
        file.prepared_scope = prepared.as_ref().map(|_| receipt_scope);
        file.prepared = prepared;
        file.recovery = recovery;
        Ok(file)
    }

    fn site_choice(&self, site: &SiteReview, selection: &Selection) -> Option<Choice> {
        if site.already_on_host() {
            Some(Choice::Host)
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
