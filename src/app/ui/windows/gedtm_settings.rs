use crate::app::units::UnitSystem;
use crate::engine::terrain::TerrainManagerConfig;
use eframe::egui;

pub(super) struct Controls {
    pub enabled: egui::Response,
    pub offset: Option<egui::Response>,
}

impl Controls {
    pub fn changed(&self) -> bool {
        self.enabled.clicked() || self.offset.as_ref().is_some_and(egui::Response::changed)
    }

    pub fn calculation_inputs_committed(&self) -> bool {
        self.enabled.changed()
            || self.offset.as_ref().is_some_and(|offset| {
                offset.drag_stopped() || (offset.changed() && !offset.dragged())
            })
    }
}

pub(super) fn show(
    ui: &mut egui::Ui,
    config: &mut TerrainManagerConfig,
    units: UnitSystem,
) -> Controls {
    let enabled = ui.checkbox(&mut config.enable_gedtm30, "30m - GEDTM30 modeled ground (Global, experimental)")
        .on_hover_text("Opt in to OpenGeoHub's machine-learning estimate of ground elevation, ahead of GLO-30. This research dataset is not a survey; its predictions can contain terrain and vertical-datum errors. Tiles download on demand and use the EGM2008 vertical datum. Preparing one tile needs about 128 MiB of working memory even when the retained cache budget is smaller.");
    let offset = config.enable_gedtm30.then(|| crate::app::units::height_input(
        ui, units, &mut config.gedtm30_vertical_offset_m, -100.0..=100.0,
        "GEDTM30 vertical offset", 0.1,
        "Adjust GEDTM30 ground heights only when you have independently established an alignment to your other terrain data. A wrong offset shifts terrain profiles and can change predicted coverage and links; zero leaves the EGM2008 heights unchanged.",
    ));
    Controls { enabled, offset }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::test_frame::RunTestFrame;

    #[test]
    fn enabling_gedtm_exposes_editable_vertical_offset() {
        let ctx = egui::Context::default();
        let mut config = TerrainManagerConfig::default();
        let frame = |config: &mut TerrainManagerConfig, events| {
            let mut controls = None;
            let _ = ctx.run_test_frame(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(800., 400.),
                    )),
                    events,
                    ..Default::default()
                },
                |ui| controls = Some(show(ui, config, UnitSystem::Metric)),
            );
            controls.unwrap()
        };
        let first = frame(&mut config, vec![]);
        assert!(!config.enable_gedtm30);
        assert!(first.offset.is_none());
        let point = first.enabled.rect.center();
        for pressed in [true, false] {
            frame(
                &mut config,
                vec![
                    egui::Event::PointerMoved(point),
                    egui::Event::PointerButton {
                        pos: point,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
            );
        }
        assert!(config.enable_gedtm30);
        let after = frame(&mut config, vec![]);
        let field = after.offset.expect("enabled source exposes its offset");
        let target = field.rect.center();
        for pressed in [true, false] {
            frame(
                &mut config,
                vec![
                    egui::Event::PointerMoved(target),
                    egui::Event::PointerButton {
                        pos: target,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
            );
        }
        frame(&mut config, vec![egui::Event::Text("-2.75".into())]);
        frame(
            &mut config,
            vec![egui::Event::Key {
                key: egui::Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        assert_eq!(config.gedtm30_vertical_offset_m, -2.75);
    }
}
