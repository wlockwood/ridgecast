//! Validate a pair against the saved builds without deriving any RF evidence.
use super::{CancellationToken, MAX_ARTIFACT_BYTES, SimError, SimulationRequest, check};
use crate::{
    analysis::alternative::{SiteEdit, baseline_digest, preview_cancellable},
    graph::{models::NodeType, routing::MeshNetwork},
    network_file::BoundedOutput,
    vector_layers::VectorStorageMode,
};

pub(super) struct FrozenBuild {
    base: MeshNetwork,
    index: usize,
    expected: [[u8; 32]; 2],
}

const SIZE: SimError = SimError::InvalidInput(
    "Expected at most 64 project nodes per build and 4 MiB of authored inputs",
);

impl SimulationRequest {
    /// Opt in to one participant per enabled, non-marker project radio, with
    /// identical numeric IDs. Both artifacts must specify transmit power.
    /// Capture a single bounded session snapshot before the job is enqueued.
    pub fn with_enabled_radio_builds(
        mut self,
        mesh: &MeshNetwork,
        alternative_id: u32,
        expected: [[u8; 32]; 2],
        cancel: &CancellationToken,
    ) -> Result<Self, SimError> {
        check(cancel)?;
        if self.variants.len() != 2
            || self.variants.iter().any(|v| {
                v.scenario()
                    .endpoints
                    .iter()
                    .any(|e| e.radio.and_then(|r| r.tx_power_dbm).is_none())
            })
        {
            return Err(SimError::InvalidInput(
                "Saved builds require two scenarios with explicit transmit powers",
            ));
        }
        if mesh.node_count() > 64
            || mesh.config.alternatives.len() > crate::analysis::alternative::MAX_OPTIONS
        {
            return Err(SIZE);
        }
        let config = &mesh.config;
        let mut matching = config
            .alternatives
            .iter()
            .enumerate()
            .filter(|(_, option)| option.id == alternative_id);
        let Some((index, option)) = matching.next().filter(|_| matching.next().is_none()) else {
            return Err(SimError::InvalidInput(
                "Expected a unique saved alternative ID",
            ));
        };
        let added = option
            .edits
            .iter()
            .filter(|e| matches!(e, SiteEdit::Add { .. }))
            .count();
        if mesh.node_count() + added > 64 {
            return Err(SIZE);
        }

        // Bound borrowed data before copying configuration or building C5's
        // canonical value trees. Count skipped extensions and loaded geometry
        // explicitly. Never serialize or copy a solved graph or its link cache.
        let mut budget = BoundedOutput::new(MAX_ARTIFACT_BYTES);
        serde_json::to_writer(
            &mut budget,
            &(
                config,
                &config.file_extensions,
                &config.manifest_extensions,
                &mesh.groups,
                &mesh.systems,
            ),
        )
        .map_err(|_| SIZE)?;
        for layer in &config.vector_overlays {
            check(cancel)?;
            serde_json::to_writer(&mut budget, &layer.load_error).map_err(|_| SIZE)?;
            if layer.storage_mode != VectorStorageMode::Embedded {
                serde_json::to_writer(&mut budget, &(&layer.features, &layer.routes_v1))
                    .map_err(|_| SIZE)?;
            }
        }
        for node in mesh.nodes() {
            check(cancel)?;
            serde_json::to_writer(&mut budget, &(node, &node.external_key)).map_err(|_| SIZE)?;
        }
        check(cancel)?;
        let mut base = mesh.graph_edit_snapshot();
        base.clear_links();
        base.config = config.clone();
        self.build = Some(Box::new(FrozenBuild {
            base,
            index,
            expected,
        }));
        Ok(self)
    }

    pub(super) fn validate_build(&self, cancel: &CancellationToken) -> Result<(), SimError> {
        let Some(build) = &self.build else {
            return Ok(());
        };
        check(cancel)?;
        let canceled = || cancel.is_canceled();
        let option = &build.base.config.alternatives[build.index];
        // Preview failures may contain names and coordinates. Keep those local.
        let preview = preview_cancellable(&build.base, option, &canceled);
        check(cancel)?;
        let preview = preview.map_err(|_| {
            SimError::InvalidInput(
                "Stale or invalid saved build. Review the alternative against the current network",
            )
        })?;
        let digest = baseline_digest(&preview.network, &canceled);
        check(cancel)?;
        if !digest.is_ok_and(|d| [option.baseline, d] == build.expected) {
            return Err(SimError::InvalidInput("Authored build digest mismatch"));
        }
        for (mesh, variant) in [&build.base, &preview.network]
            .into_iter()
            .zip(&self.variants)
        {
            let mut ids: Vec<_> = mesh
                .nodes()
                .filter(|node| node.enabled && node.node_type != NodeType::Marker)
                .map(|node| u64::from(node.id))
                .collect();
            ids.sort_unstable();
            if ids
                .into_iter()
                .ne(variant.scenario().endpoints.iter().map(|e| e.id))
            {
                return Err(SimError::InvalidInput(
                    "Participants must match all enabled radio IDs in each build",
                ));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        analysis::alternative::{AlternativeV1, preview_apply},
        graph::models::NodeProfile,
        headless::simulation::ScenarioArtifact,
    };

    #[test]
    fn simulation_saved_build_freezes_and_checks_edits_before_trials() {
        let token = CancellationToken::new();
        let mut base = MeshNetwork::new();
        for id in 101..=104 {
            base.add_node(NodeProfile {
                id,
                ..Default::default()
            });
        }
        let before = base.get_node(102).unwrap();
        let mut after = before.clone();
        after.antenna_height_agl = Some(5.);
        let edit = SiteEdit::change(before, &after);
        let option = AlternativeV1::new(&base, "Height".into(), vec![edit], &|| false).unwrap();
        let preview = preview_apply(&base, &option).unwrap();
        let expected = [
            option.baseline,
            baseline_digest(&preview.network, &|| false).unwrap(),
        ];
        base.config.alternatives = vec![option].into();
        let prepare = |mesh: &MeshNetwork| {
            let mut a = ScenarioArtifact::example("relay-v1").unwrap();
            for e in &mut a.scenario.endpoints {
                e.radio.as_mut().unwrap().tx_power_dbm = Some(14.);
            }
            SimulationRequest::new(vec![a.clone(), a], vec![11], 0, &token)
                .unwrap()
                .with_enabled_radio_builds(mesh, 1, expected, &token)
        };
        let frozen = prepare(&base).unwrap();
        let SiteEdit::Change { expected, .. } =
            &mut std::sync::Arc::make_mut(&mut base.config.alternatives)[0].edits[0]
        else {
            panic!()
        };
        expected.lat = 1.;
        assert!(prepare(&base).unwrap().run(&token).is_err());
        assert_eq!(frozen.run(&token).unwrap().paired_delta, Some(0.));
        let canceled = CancellationToken::new();
        canceled.cancel();
        assert_eq!(frozen.run(&canceled).unwrap_err(), SimError::Canceled);
        let mut large = base.clone();
        large.add_node(NodeProfile {
            id: 5,
            name: "x".repeat(MAX_ARTIFACT_BYTES as usize),
            ..Default::default()
        });
        assert!(matches!(prepare(&large), Err(SIZE)));
        for id in 1..=61 {
            base.add_node(NodeProfile {
                id,
                ..Default::default()
            });
        }
        assert!(matches!(prepare(&base), Err(SIZE)));
    }
}
