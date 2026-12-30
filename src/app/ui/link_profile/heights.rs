use crate::app::link_profile_jobs::{HeightProposal, search_step};
use crate::app::units::UnitSystem;
use crate::link_profile::ProfileSnapshot;
use crate::solve_height::{
    SolveHeightEndpoints, SolveHeightParams, SolveHeightState, SolveHeightTarget,
};

#[derive(Default)]
pub(crate) struct HeightActions {
    pub solve: bool,
    pub cancel: bool,
    pub apply: bool,
}
pub(crate) fn show_heights(
    ui: &mut egui::Ui,
    snapshot: &ProfileSnapshot,
    solve: &mut SolveHeightState,
    proposal: Option<&HeightProposal>,
    units: UnitSystem,
    edit_nodes: bool,
) -> HeightActions {
    let mut actions = HeightActions::default();
    ui.strong("Compare configured mounting heights");
    ui.label("Search changes the mounting height above each site's retained Ground or Surface reference.");
    egui::ComboBox::from_id_salt("height_endpoints")
        .width(ui.available_width())
        .truncate()
        .selected_text(solve.endpoints.label(
            &format!("A · {}", snapshot.input.source.name),
            &format!("B · {}", snapshot.input.target.name),
        ))
        .show_ui(ui, |ui| {
            for mode in [
                SolveHeightEndpoints::Source,
                SolveHeightEndpoints::Target,
                SolveHeightEndpoints::BothEqual,
                SolveHeightEndpoints::BothIndependent,
            ] {
                ui.selectable_value(
                    &mut solve.endpoints,
                    mode,
                    mode.label(
                        &format!("A · {}", snapshot.input.source.name),
                        &format!("B · {}", snapshot.input.target.name),
                    ),
                )
                .on_hover_text(
                    "Only these endpoints may change when the reviewed proposal is applied.",
                );
            }
        })
        .response
        .on_hover_text("Choose which endpoint mounting heights the search may change.");
    ui.radio_value(&mut solve.target_mode, 0, "60% Fresnel clearance")
        .on_hover_text(
            "Find the first tested heights meeting the 60% first-Fresnel clearance target.",
        );
    crate::app::ui::enabled_group(
        ui,
        snapshot.budgets[0].is_ok(),
        "The forward link budget is unavailable. Resolve its missing inputs to use a margin target.",
        |ui| {
            ui.radio_value(&mut solve.target_mode,1,"Forward margin: A → B").on_hover_text("Search only the forward A to B receiver margin. This does not guarantee the reverse direction.");
            if solve.target_mode == 1 {
                ui.add(
                    crate::app::ui::drag_value(&mut solve.target_fade_margin_db)
                        .range(-30.0..=60.0)
                        .suffix(" dB"),
                )
                .on_hover_text(
                    "Required forward A to B margin over the retained receiver reference.",
                );
            }
        },
    );
    if snapshot.budgets[0].is_err() {
        ui.small("Forward margin Unknown; clearance search remains available.");
    }
    let mut maximum = units.height_unit(solve.max_height_m);
    if ui.add(crate::app::ui::drag_value(&mut maximum).range(units.height_unit(1.)..=units.height_unit(200.)).speed(1.).suffix(format!(" {} maximum",units.short_unit()))).on_hover_text("Maximum tested mounting height for each endpoint allowed to change; the search can lower an existing height.").changed() {solve.max_height_m=units.meters_from_short_unit(maximum);}
    let params = SolveHeightParams {
        endpoints: solve.endpoints,
        target: SolveHeightTarget::Fresnel60,
        max_height_m: solve.max_height_m,
        effective_noise_or_sens: 0.,
    };
    ui.small(format!("Tested step: {}. Lowest satisfying tested candidate in the search order; not an exact continuous optimum.",units.height(search_step(params))));
    ui.horizontal_wrapped(|ui| {
        actions.solve=ui.add_enabled(!solve.running&&(solve.target_mode==0||snapshot.budgets[0].is_ok()),egui::Button::new("Solve heights")).on_hover_text("Run the finite-step search on the retained path and receiver reference without changing the network.")
            .on_disabled_hover_text(if solve.running { "Wait for this height search or cancel it." } else if snapshot.budgets[0].is_err() && solve.target_mode != 0 { "Forward margin is unavailable. Select the Fresnel clearance target to search this path." } else { "Refresh the profile to search with current inputs." }).clicked();
        actions.cancel=ui.add_enabled(solve.running,egui::Button::new("Cancel search")).on_hover_text("Stop searching and discard this pending proposal.")
            .on_disabled_hover_text("Cancel is available while a height search runs.").clicked();
    });
    if solve.running {
        ui.spinner();
        ui.label("Searching retained path…");
    }
    if let Some(status) = &solve.search_status {
        ui.label(status);
    }
    if let Some(proposal) = proposal {
        ui.separator();
        ui.strong(if proposal.result.solved {
            "Proposed heights"
        } else {
            "Target not reached within these limits"
        });
        if !proposal.result.solved {
            ui.small("Try increasing the maximum height, allowing the other endpoint to change, or changing the target.");
        }
        for i in 0..2 {
            let current = &snapshot.geometry.endpoints[i];
            let proposed = &proposal.geometry.endpoints[i];
            ui.label(format!(
                "{} · {}",
                if i == 0 { "A" } else { "B" },
                current.node.name
            ))
            .on_hover_text(&current.node.name);
            ui.label(format!(
                "{} → {} (change {}) {}",
                units.height(current.configured_height_m()),
                units.height(proposed.configured_height_m()),
                units.height(proposed.configured_height_m() - current.configured_height_m()),
                super::annotations::reference_label(current.height_reference())
            ));
            ui.small(format!(
                "Resolved antenna: {} → {}",
                units.height(current.antenna_m),
                units.height(proposed.antenna_m)
            ));
        }
        ui.label(format!(
            "Proposed path loss: {:.1} dB",
            proposal.evaluation.path_loss_db
        ));
        ui.small(format!(
            "Search step used: {}",
            units.height(proposal.search_step_m)
        ));
        for (i, direction) in proposal.budgets.iter().enumerate() {
            let text = match direction {
                Ok(value) => format!("{:.1} dB", value.budget.fade_margin_db),
                Err(_) => "Unknown".into(),
            };
            ui.label(format!(
                "Proposed {} margin: {text}",
                if i == 0 { "A → B" } else { "B → A" }
            ));
        }
        actions.apply = ui
            .add_enabled(
                edit_nodes && proposal.result.solved && !solve.applied,
                egui::Button::new("Apply heights to network"),
            )
            .on_hover_text(
                "Apply only the endpoints owned by this reviewed search; undo with Ctrl+Z.",
            )
            .on_disabled_hover_text(if !edit_nodes {
                crate::app::ui::windows::VIEW_ONLY_NETWORK
            } else if solve.applied {
                "These heights are already applied."
            } else if !proposal.result.solved {
                "Only a proposal that meets the selected target can be applied."
            } else {
                "Refresh the profile before applying a height proposal."
            })
            .clicked();
        if solve.applied {
            ui.small("Applied; undo with Ctrl+Z.");
        }
    }
    actions
}
