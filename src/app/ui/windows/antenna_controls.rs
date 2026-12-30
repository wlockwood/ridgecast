use super::{AZIMUTH_TOOLTIP, FRONT_TO_BACK_TOOLTIP};
use crate::app::RidgeCastApp;
use eframe::egui;

type AzimuthTargets = Vec<(crate::graph::models::NodeId, String)>;

#[derive(Clone, PartialEq, Eq)]
struct AzimuthTargetKey {
    identity: crate::graph::routing::NodeListIdentity,
    epoch: u64,
    document_revision: u64,
    topology_revision: u64,
    exclude: Option<crate::graph::models::NodeId>,
}

#[derive(Default)]
struct AzimuthTargetSlot {
    key: Option<AzimuthTargetKey>,
    generation: u64,
    worker: crate::app::background_cache::LatestCache<u64, AzimuthTargets>,
}

/// Independent slots let both editors stay open without canceling each
/// other's different self-exclusion requests.
#[derive(Default)]
pub(crate) struct AzimuthTargetCache {
    node: AzimuthTargetSlot,
    systems: AzimuthTargetSlot,
}

impl AzimuthTargetCache {
    fn frame(
        &mut self,
        mesh: &crate::graph::routing::MeshNetwork,
        document: &crate::app::network_document::NetworkDocumentState,
        exclude: Option<crate::graph::models::NodeId>,
        ctx: &egui::Context,
    ) -> Option<std::sync::Arc<AzimuthTargets>> {
        let slot = if exclude.is_some() {
            &mut self.node
        } else {
            &mut self.systems
        };
        let key = AzimuthTargetKey {
            identity: mesh.node_list_identity(),
            epoch: document.epoch,
            document_revision: document.revision,
            topology_revision: mesh.topology_revision(),
            exclude,
        };
        if slot.key.as_ref() != Some(&key) {
            slot.key = Some(key);
            slot.generation = slot.generation.wrapping_add(1);
        }
        slot.worker.update_with(Some(slot.generation), |_, cancel| {
            let source = mesh.node_list_source();
            let ctx = ctx.clone();
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let mesh = source.into_mesh();
                let mut choices = Vec::new();
                for node in mesh.nodes() {
                    if cancel.is_canceled() {
                        ctx.request_repaint();
                        return;
                    }
                    if Some(node.id) != exclude {
                        let label = node.active_name().to_owned();
                        choices.push((label.to_lowercase(), node.id, label));
                    }
                }
                drop(mesh);
                choices.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
                if !cancel.is_canceled() {
                    let result = choices
                        .into_iter()
                        .map(|(_, id, label)| (id, label))
                        .collect();
                    let _ = tx.send(Some(result));
                }
                ctx.request_repaint();
            });
            rx
        })
    }
}

/// Draws the azimuth and front-to-back rows shared by the Systems Manager and
/// the node editor.
///
/// `targets` is the `(id, label)` list offered by the "Select target…" button.
/// `live_bearing_deg` is the bearing the lock currently resolves to; pass
/// `None` where there is no single answer (a system is shared by many nodes, so
/// its lock resolves differently for each one).
///
/// Returns true when the user changed something.
pub(super) fn directional_antenna_ui(
    ui: &mut egui::Ui,
    id_salt: &str,
    azimuth_deg: &mut f64,
    target_id: &mut Option<crate::graph::models::NodeId>,
    front_to_back_db: &mut f64,
    targets: Option<&[(crate::graph::models::NodeId, String)]>,
    live_bearing_deg: Option<f64>,
) -> bool {
    let mut changed = false;
    let locked = target_id.is_some();

    if locked && let Some(bearing) = live_bearing_deg {
        // Keep the stored azimuth in step with the target so anything reading
        // the raw profile sees the same heading the lock is enforcing.
        if (*azimuth_deg - bearing).abs() > 1e-6 {
            *azimuth_deg = bearing;
            changed = true;
        }
    }

    ui.horizontal(|ui| {
        ui.label("Azimuth:").on_hover_text(AZIMUTH_TOOLTIP);
        let azimuth_response = ui
            .add_enabled(
                !locked,
                crate::app::ui::drag_value(azimuth_deg)
                    .speed(1.0)
                    .range(0.0..=360.0)
                    .suffix("°"),
            )
            .on_disabled_hover_text(
                "The antenna follows its target. Clear the target to enter a fixed bearing.",
            );
        if azimuth_response.changed() {
            changed = true;
        }
        azimuth_response.on_hover_text(AZIMUTH_TOOLTIP);

        let button_label = match *target_id {
            Some(id) => {
                let label = targets
                    .unwrap_or_default()
                    .iter()
                    .find(|(target, _)| *target == id)
                    .map(|(_, label)| label.clone())
                    .unwrap_or_else(|| id.to_string());
                format!("🔒 {}", label)
            }
            None => "Select target…".to_string(),
        };
        let button_hover = if locked {
            "Locked onto this unit. Pick a different one to re-aim the antenna."
        } else {
            "Keep this antenna aimed at another unit as either one moves."
        };

        ui.menu_button(button_label, |ui| {
            let Some(targets) = targets else {
                ui.spinner();
                ui.weak("Preparing target sites…");
                return;
            };
            let filter_id = egui::Id::new((id_salt, "azimuth_target_filter"));
            let mut filter: String = ui.data(|d| d.get_temp(filter_id).unwrap_or_default());
            if ui
                .add(
                    egui::TextEdit::singleline(&mut filter)
                        .hint_text("Filter…")
                        .desired_width(180.0),
                )
                .on_hover_text("Filter the available aiming targets by name or ID.")
                .changed()
            {
                ui.data_mut(|d| d.insert_temp(filter_id, filter.clone()));
            }

            let needle = filter.to_lowercase();
            let mut any_shown = false;
            egui::ScrollArea::vertical()
                .max_height(240.0)
                .show(ui, |ui| {
                    for (id, label) in targets {
                        if !needle.is_empty() && !label.to_lowercase().contains(&needle) {
                            continue;
                        }
                        any_shown = true;
                        let selected = *target_id == Some(*id);
                        if ui.selectable_label(selected, label).on_hover_text("Aim the antenna at this unit and track its position when either site moves.").clicked() {
                            *target_id = Some(*id);
                            changed = true;
                            ui.close();
                        }
                    }
                });
            if !any_shown {
                ui.weak(if targets.is_empty() {
                    "No other units to aim at."
                } else {
                    "No units match the filter."
                });
            }
        })
        .response
        .on_hover_text(button_hover);

        if locked
            && ui
                .button("❌")
                .on_hover_text("Clear the lock and set the azimuth by hand.")
                .clicked()
        {
            *target_id = None;
            changed = true;
        }
    });

    if locked && live_bearing_deg.is_none() {
        ui.weak("Azimuth is computed separately for each node using this system.");
    }

    ui.horizontal(|ui| {
        ui.label("Front-to-back:")
            .on_hover_text(FRONT_TO_BACK_TOOLTIP);
        if ui
            .add(
                crate::app::ui::drag_value(front_to_back_db)
                    .speed(0.5)
                    .range(0.0..=60.0)
                    .suffix(" dB"),
            )
            .on_hover_text(FRONT_TO_BACK_TOOLTIP)
            .changed()
        {
            changed = true;
        }
    });

    changed
}

impl RidgeCastApp {
    /// Worker-prepared choices; warm frames only share the completed array.
    pub(super) fn azimuth_target_choices(
        &mut self,
        exclude: Option<crate::graph::models::NodeId>,
        ctx: &egui::Context,
    ) -> Option<std::sync::Arc<AzimuthTargets>> {
        self.azimuth_targets
            .frame(&self.mesh, &self.network_document, exclude, ctx)
    }
}

#[cfg(test)]
mod azimuth_target_cache_tests {
    use super::AzimuthTargetCache;
    use crate::app::network_document::NetworkDocumentState;
    use crate::graph::{models::NodeProfile, routing::MeshNetwork};
    use eframe::egui;
    use std::sync::Arc;

    fn wait_for_choices(
        cache: &mut AzimuthTargetCache,
        mesh: &MeshNetwork,
        document: &NetworkDocumentState,
        exclude: Option<u32>,
        ctx: &egui::Context,
    ) -> Arc<super::AzimuthTargets> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            if let Some(choices) = cache.frame(mesh, document, exclude, ctx) {
                return choices;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "target worker did not finish"
            );
            std::thread::yield_now();
        }
    }

    #[test]
    fn warm_target_choices_share_results_and_live_node_edits_invalidate_them() {
        let mut mesh = MeshNetwork::new();
        for (id, name) in [(1, "Zulu"), (2, "alpha"), (3, "Bravo")] {
            mesh.add_node(NodeProfile {
                id,
                name: name.into(),
                ..Default::default()
            });
        }
        let document = NetworkDocumentState::default();
        let ctx = egui::Context::default();
        let mut cache = AzimuthTargetCache::default();
        let first = wait_for_choices(&mut cache, &mesh, &document, Some(1), &ctx);
        assert_eq!(first.as_ref(), &[(2, "alpha".into()), (3, "Bravo".into())]);
        for _ in 0..10 {
            assert!(Arc::ptr_eq(
                &first,
                &cache.frame(&mesh, &document, Some(1), &ctx).unwrap()
            ));
        }
        // The system editor's different exclusion cannot cancel the node list.
        let all = wait_for_choices(&mut cache, &mesh, &document, None, &ctx);
        assert_eq!(all.len(), 3);
        assert!(Arc::ptr_eq(
            &first,
            &cache.frame(&mesh, &document, Some(1), &ctx).unwrap()
        ));
        let mut edited = mesh.get_node(3).unwrap().clone();
        edited.name = "Aardvark".into();
        mesh.update_node(3, edited);
        assert!(cache.frame(&mesh, &document, Some(1), &ctx).is_none());
        let changed = wait_for_choices(&mut cache, &mesh, &document, Some(1), &ctx);
        assert_eq!(changed[0], (3, "Aardvark".into()));
        assert!(!Arc::ptr_eq(&first, &changed));
    }

    #[test]
    fn document_revision_and_replacement_invalidate_same_topology_target_choices() {
        let mut mesh = MeshNetwork::new();
        mesh.add_node(NodeProfile {
            id: 1,
            name: "Original".into(),
            ..Default::default()
        });
        let mut document = NetworkDocumentState::default();
        let ctx = egui::Context::default();
        let mut cache = AzimuthTargetCache::default();
        let first = wait_for_choices(&mut cache, &mesh, &document, None, &ctx);
        document.revision = document.revision.wrapping_add(1);
        assert!(cache.frame(&mesh, &document, None, &ctx).is_none());
        let revised = wait_for_choices(&mut cache, &mesh, &document, None, &ctx);
        assert!(!Arc::ptr_eq(&first, &revised));
        let mut replacement = MeshNetwork::new();
        replacement.add_node(NodeProfile {
            id: 1,
            name: "Replacement".into(),
            ..Default::default()
        });
        assert_eq!(replacement.topology_revision(), mesh.topology_revision());
        assert!(cache.frame(&replacement, &document, None, &ctx).is_none());
        let replaced = wait_for_choices(&mut cache, &replacement, &document, None, &ctx);
        assert_eq!(replaced[0], (1, "Replacement".into()));
        document.epoch = document.epoch.wrapping_add(1);
        assert!(cache.frame(&replacement, &document, None, &ctx).is_none());
    }
}
