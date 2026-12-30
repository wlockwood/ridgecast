//! The publish preview: which attributes a shared copy would include.

use super::super::SharedData;
use crate::app::online_api::MAX_NODES;
use crate::graph::models::SystemProfile;
use crate::graph::routing::MeshNetwork;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::mpsc;

pub(super) const MAX_ATTRIBUTE_FIELDS: usize = 128;
pub(super) const MAX_ATTRIBUTE_NAME_UNITS: usize = 256;

pub(super) enum PreviewState {
    Pending(mpsc::Receiver<PublishPreview>),
    Ready(PublishPreview),
    Failed,
}

#[derive(Default)]
pub(super) struct PublishPreview {
    pub(super) fields: Vec<(String, usize)>,
    pub(super) fields_omitted: bool,
    pub(super) too_many_nodes: bool,
    pub(super) missing_target: bool,
    pub(super) unmaterialized_builtin: bool,
}

impl PublishPreview {
    pub(super) fn collect(mesh: &MeshNetwork) -> Self {
        if mesh.node_count() > MAX_NODES {
            return Self {
                too_many_nodes: true,
                ..Self::default()
            };
        }
        let mut fields = BTreeMap::<&str, usize>::new();
        let target_missing = |id| mesh.get_node(id).is_none();
        let mut preview = Self {
            missing_target: mesh
                .systems
                .values()
                .any(|system| system.antenna_azimuth_target_id.is_some_and(target_missing)),
            ..Self::default()
        };
        for node in mesh.nodes() {
            preview.missing_target |= node.antenna_azimuth_target_id.is_some_and(target_missing);
            preview.unmaterialized_builtin |= node.system_id.as_ref().is_some_and(|id| {
                !mesh.systems.contains_key(id) && SystemProfile::builtin_by_id(id).is_some()
            });
            for key in node.attributes.keys() {
                if let Some(count) = fields.get_mut(key.as_str()) {
                    *count += 1;
                } else if fields.len() == MAX_ATTRIBUTE_FIELDS
                    || key
                        .encode_utf16()
                        .take(MAX_ATTRIBUTE_NAME_UNITS + 1)
                        .count()
                        > MAX_ATTRIBUTE_NAME_UNITS
                    || key.trim().is_empty()
                {
                    preview.fields_omitted = true;
                } else {
                    fields.insert(key, 1);
                }
            }
        }
        preview.fields = fields
            .into_iter()
            .map(|(key, count)| (key.to_owned(), count))
            .collect();
        preview
    }
}

pub(in crate::app::online_networks) fn filter_publish_attributes(
    data: &mut SharedData,
    included: &BTreeSet<String>,
) {
    for node in &mut data.nodes {
        node.attributes.retain(|key, _| included.contains(key));
    }
}
