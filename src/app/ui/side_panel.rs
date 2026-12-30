//! Planning panel layout and map tool entry points.
use super::companion_guide;
use crate::app::RidgeCastApp;
use eframe::egui;

const MAP_MIN_WIDTH: f32 = 300.0;
const NETWORK_MIN_WIDTH: f32 = 200.0;
const COVERAGE_MIN_WIDTH: f32 = 280.0;

/// Traffic uses the space normally occupied by Coverage. Measure the map only
/// after reserving this space so its tools and hit testing stay inside it.
fn traffic_dock(available: egui::Vec2) -> egui::Panel {
    if available.x >= 900.0 {
        egui::Panel::right("traffic_workbench")
            .default_size(410.0)
            .min_size(330.0)
            .max_size((available.x - MAP_MIN_WIDTH).min(620.0))
            .resizable(true)
    } else {
        let height = available.y.max(0.0);
        egui::Panel::bottom("traffic_sheet")
            .default_size(height * 0.55)
            .min_size((height * 0.48).min(280.0))
            .max_size((height * 0.75).min((height - 150.0).max(height * 0.55)))
            .resizable(true)
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum CompactPane {
    #[default]
    Map,
    Network,
    Coverage,
}

/// Whether the Layers drawer may dock as a panel given the width left after the other panels.
fn pin_drawer_in_available_space(requested: bool, map_space: f32) -> bool {
    // Reserve at least 300 points for the map and 260 for Layers. Remember
    // the preference while using a floating drawer on narrower windows.
    requested && map_space >= 560.0
}

impl RidgeCastApp {
    /// Lays out the left navigator, right coverage workbench, the Layers drawer (docked beside
    /// the map when pinned and wide enough, otherwise floating) and the map tool strip.
    /// Panels must be added before `available_rect_before_wrap` so `map_rect` is the map's area.
    pub fn show_side_panel(&mut self, ui: &mut egui::Ui) {
        let wide = ui.available_width() >= MAP_MIN_WIDTH + 380.0 + 460.0;
        let traffic = self.packet_delivery.traffic_active();
        if wide {
            egui::Panel::left("network_panel")
                .resizable(true)
                .default_size(250.0)
                .min_size(NETWORK_MIN_WIDTH)
                .max_size(380.0)
                .show(ui, |ui| self.show_network_navigator(ui));
        }
        if traffic {
            traffic_dock(ui.available_size()).show(ui, |ui| self.show_traffic_panel(ui));
        } else if wide {
            egui::Panel::right("coverage_workbench")
                .resizable(true)
                .default_size(340.0)
                .min_size(COVERAGE_MIN_WIDTH)
                .max_size(460.0)
                .show(ui, |ui| self.show_coverage_pane(ui));
        } else {
            let pane_id = ui.id().with("compact_workspace_pane");
            let mut pane =
                ui.data_mut(|data| data.get_temp::<CompactPane>(pane_id).unwrap_or_default());
            egui::Panel::top("compact_workspace_tabs").show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    for (value, label, help) in [
                        (
                            CompactPane::Map,
                            "Map",
                            "Hide the side panes to give the map more space.",
                        ),
                        (
                            CompactPane::Network,
                            "Network",
                            "Show or hide the Network panel.",
                        ),
                        (
                            CompactPane::Coverage,
                            "Coverage",
                            "Show or hide the Coverage panel.",
                        ),
                    ] {
                        if ui
                            .add(super::selection_button(pane == value, label))
                            .on_hover_text(help)
                            .clicked()
                        {
                            pane = if pane == value {
                                CompactPane::Map
                            } else {
                                value
                            };
                        }
                    }
                });
            });
            let spare = ui.available_width() - MAP_MIN_WIDTH;
            match pane {
                CompactPane::Map => {}
                CompactPane::Network if spare >= NETWORK_MIN_WIDTH => {
                    egui::Panel::left("compact_network_pane")
                        .exact_size(spare.min(250.0))
                        .show(ui, |ui| self.show_network_navigator(ui));
                }
                CompactPane::Coverage if spare >= COVERAGE_MIN_WIDTH => {
                    egui::Panel::right("compact_coverage_pane")
                        .exact_size(spare.min(340.0))
                        .show(ui, |ui| self.show_coverage_pane(ui));
                }
                pane_to_show => {
                    let mut open = true;
                    let title = if pane_to_show == CompactPane::Network {
                        "Network"
                    } else {
                        "Coverage"
                    };
                    egui::Window::new(title)
                        .id(pane_id.with(title))
                        .open(&mut open)
                        .show(ui.ctx(), |ui| {
                            if pane_to_show == CompactPane::Network {
                                self.show_network_navigator(ui);
                            } else {
                                self.show_coverage_pane(ui);
                            }
                        });
                    if !open {
                        pane = CompactPane::Map;
                    }
                }
            }
            ui.data_mut(|data| data.insert_temp(pane_id, pane));
        }
        let drawer_is_pinned =
            pin_drawer_in_available_space(self.layers.layers_drawer_pinned, ui.available_width());
        if self.layers.show_layers_drawer && drawer_is_pinned {
            let drawer_width = (ui.available_width() - 300.0).min(400.0);
            egui::Panel::right("pinned_map_layers")
                .resizable(true)
                .default_size(drawer_width.min(310.0))
                .min_size(260.0)
                .max_size(drawer_width)
                .show(ui, |ui| {
                    let layers_level = self.surface_level(crate::app::UiSurface::LayersDrawer);
                    super::interface_level::with_level(layers_level, || {
                        self.show_layers_header(ui, true);
                        layers_scroll_area("pinned_layers_scroll").show(ui, |ui| {
                            ui.push_id("layers_content", |ui| {
                                self.show_map_layers(ui);
                            });
                        });
                    });
                });
        }
        let map_rect = ui.available_rect_before_wrap();
        map_tools_area(ui.is_enabled(), map_rect).show(ui.ctx(), |ui| {
            map_tools_frame(ui.style()).show(ui, |ui| {
                ui.horizontal(|ui| {
                    self.show_map_dimension_control(ui, false);
                    if ui.add(super::selection_button(self.layers.show_layers_drawer, "Layers")).on_hover_text("Open or close map Layers. Pin the drawer to reserve space beside the map.").clicked() {
                        self.layers.show_layers_drawer = !self.layers.show_layers_drawer; self.save_map_settings();
                    }
                    ui.menu_button("Fit", |ui| self.show_fit_view_items(ui))
                        .response.on_hover_text("Fit the map to sites, evaluation range, or the active overlay.");
                    if traffic && ui.add(super::selection_button(self.packet_delivery.traffic_focus, "Traffic focus"))
                        .on_hover_text("Hide ordinary links and labels except for endpoints, selected sites and the current radio event. Hover a site to see its name. Your map settings stay unchanged.")
                        .clicked() {
                        self.packet_delivery.traffic_focus = !self.packet_delivery.traffic_focus;
                    }
                    let guide_button = ui
                        .button("Guide")
                        .on_hover_text(
                            "Open the Main Viewport Companion Guide. It explains map navigation, node manipulation, and shortcuts.",
                        );
                    if guide_button.clicked() {
                        self.guides.map_guide.reopen(Some(guide_button.id));
                    }
                });
            });
        });
        if self.layers.show_layers_drawer && !drawer_is_pinned {
            let mut open = true;
            floating_layers_window(ui.ctx(), ui.is_enabled(), map_rect)
                .open(&mut open)
                .show(ui.ctx(), |ui| {
                    let layers_level = self.surface_level(crate::app::UiSurface::LayersDrawer);
                    super::interface_level::with_level(layers_level, || {
                        layers_scroll_area("floating_layers_scroll").show(ui, |ui| {
                            self.show_layers_header(ui, false);
                            if self.layers.layers_drawer_pinned {
                                ui.weak("Pinned when the window has enough map space.");
                            }
                            ui.push_id("layers_content", |ui| {
                                self.show_map_layers(ui);
                            });
                        });
                    });
                });
            if !open {
                self.layers.show_layers_drawer = false;
                self.save_map_settings();
            }
        }
        self.guides
            .map_guide
            .sync(true, self.guides.map_guide_auto_show);
        let guide = companion_guide::main_viewport_guide(
            self.surface_level(crate::app::UiSurface::MapViewport),
            self.surface_level(crate::app::UiSurface::LayersDrawer),
        );
        let guide_response = self.guides.map_guide.show(
            ui.ctx(),
            Some(map_rect),
            guide,
            &mut self.guides.map_guide_auto_show,
        );
        if guide_response.auto_show_changed {
            self.save_map_settings();
        }
        if let Some(route) = guide_response.documentation_route {
            crate::app::file_commands::spawn_open_documentation(route);
        }
    }

    fn show_coverage_pane(&mut self, ui: &mut egui::Ui) {
        egui::ScrollArea::vertical()
            .id_salt("coverage_scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| self.show_coverage_workbench(ui));
    }

    pub(crate) fn show_fit_view_items(&mut self, ui: &mut egui::Ui) {
        if ui
            .add_enabled(
                self.mesh.node_count() > 0,
                egui::Button::new("Fit to Active Nodes"),
            )
            .on_hover_text("Fit enabled, visible sites. If none are active, fit all network sites.")
            .on_disabled_hover_text("Add a site before fitting the map to the network.")
            .clicked()
        {
            self.fit_to_active_nodes();
            ui.close();
        }
        if ui.add_enabled(self.has_evaluation_range(), egui::Button::new("Fit to Evaluation Range"))
            .on_hover_text("Frame the evaluation radius of selected eligible sites and FCC stations. With no selection, frame all eligible sites.")
            .on_disabled_hover_text("Add a site, or select an FCC station in Advanced.").clicked() {
            self.fit_to_coverage_range();
            ui.close();
        }
        let blocker = self.fit_overlay_blocker();
        if ui
            .add_enabled(
                blocker.is_none(),
                egui::Button::new("Fit to Visible Coverage"),
            )
            .on_hover_text(
                "Frame the active RF coverage, Packet Delivery, or Height Impact overlay.",
            )
            .on_disabled_hover_text(blocker.unwrap_or_default())
            .clicked()
        {
            self.fit_to_visible_coverage(ui.ctx());
            ui.close();
        }
    }

    fn show_layers_header(&mut self, ui: &mut egui::Ui, show_title: bool) {
        ui.horizontal(|ui| {
            if show_title {
                ui.heading("Layers");
            }
            super::tool_guides::panel_button(ui, super::tool_guides::ToolGuide::Layers);
            let pin_label = if self.layers.layers_drawer_pinned {
                "Unpin"
            } else {
                "Pin"
            };
            if ui
                .button(pin_label)
                .on_hover_text(
                    "Pin reserves map space for Layers. Unpin returns Layers to a floating drawer.",
                )
                .clicked()
            {
                self.layers.layers_drawer_pinned = !self.layers.layers_drawer_pinned;
                self.save_map_settings();
            }
            if ui
                .button("Close")
                .on_hover_text("Close Layers; reopen it using Layers on the map.")
                .clicked()
            {
                self.layers.show_layers_drawer = false;
                self.save_map_settings();
            }
        });
        ui.separator();
    }
}

fn floating_layers_window(
    ctx: &egui::Context,
    enabled: bool,
    map_rect: egui::Rect,
) -> egui::Window<'static> {
    super::window_layout::fit_to_contents_in(
        egui::Window::new("Layers")
            .enabled(enabled)
            .id(egui::Id::new("floating_map_layers"))
            .default_width(310.0)
            .default_pos(egui::pos2(
                (map_rect.right() - 330.0).max(map_rect.left() + 10.0),
                map_rect.top() + 50.0,
            )),
        ctx,
        map_rect,
    )
}

fn map_tools_area(enabled: bool, map_rect: egui::Rect) -> egui::Area {
    // A separate background layer puts the controls above the map but below
    // windows, even when clicked. Keep it interactive so its buttons receive input.
    egui::Area::new(egui::Id::new("map_tools"))
        .enabled(enabled)
        .order(egui::Order::Background)
        .interactable(true)
        .fixed_pos(map_rect.left_top() + egui::vec2(12.0, 10.0))
}

fn map_tools_frame(style: &egui::Style) -> egui::Frame {
    egui::Frame::popup(style).shadow(egui::epaint::Shadow {
        offset: [0, 2],
        blur: 5,
        spread: 0,
        color: egui::Color32::from_black_alpha(64),
    })
}

fn layers_scroll_area(id: &'static str) -> egui::ScrollArea {
    egui::ScrollArea::vertical()
        .id_salt(id)
        .min_scrolled_height(0.0)
        .auto_shrink([false, true])
}

#[cfg(test)]
mod tests {
    use super::{
        floating_layers_window, layers_scroll_area, map_tools_area, pin_drawer_in_available_space,
    };
    use crate::app::test_frame::RunTestFrame;
    use eframe::egui;

    #[test]
    fn traffic_dock_keeps_the_map_visible_across_window_sizes() {
        let ctx = egui::Context::default();
        for (width, height, bottom) in
            [(749., 912., true), (1220., 920., false), (620., 480., true)]
        {
            let size = egui::vec2(width, height);
            for _ in 0..3 {
                let _ = ctx.run_test_frame(
                    egui::RawInput {
                        screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
                        ..Default::default()
                    },
                    |ui| {
                        let dock = super::traffic_dock(ui.available_size())
                            .show(ui, |ui| ui.label("Traffic Simulation"))
                            .response
                            .rect;
                        let map = ui.available_rect_before_wrap();
                        assert!(map.width() >= super::MAP_MIN_WIDTH && map.height() >= 150.);
                        if bottom {
                            assert!(dock.top() >= map.bottom() && dock.width() >= width - 2.);
                        } else {
                            assert!(dock.left() >= map.right() && dock.width() >= 330.);
                        }
                    },
                );
            }
        }
    }

    fn render_layers_height(
        ctx: &egui::Context,
        map_rect: egui::Rect,
        content_height: f32,
    ) -> (egui::Rect, egui::Vec2, egui::Rect) {
        let mut measured = None;
        // Let area sizing and scrollbar animations settle after each change.
        for _ in 0..8 {
            let _ = ctx.run_test_frame(
                egui::RawInput {
                    screen_rect: Some(map_rect),
                    ..Default::default()
                },
                |root_ui| {
                    let window = floating_layers_window(root_ui.ctx(), true, map_rect)
                        .show(root_ui.ctx(), |ui| {
                            layers_scroll_area("floating_layers_scroll").show(ui, |ui| {
                                ui.allocate_exact_size(
                                    egui::vec2(260.0, content_height),
                                    egui::Sense::hover(),
                                );
                            })
                        })
                        .expect("Layers window is open");
                    let scroll = window.inner.expect("Layers window is expanded");
                    measured = Some((window.response.rect, scroll.content_size, scroll.inner_rect));
                },
            );
        }
        measured.expect("Layers was rendered")
    }

    #[test]
    fn floating_layers_grows_and_shrinks_before_scrolling() {
        let ctx = egui::Context::default();
        let bounds = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(900.0, 700.0));
        let (small, small_content, small_view) = render_layers_height(&ctx, bounds, 120.0);
        // ScrollAreaOutput reports its height budget before auto-shrink. The
        // Window response below measures the actual compact frame after layout.
        assert!(small_content.y <= small_view.height() + 1.0);
        assert!(
            small.height() < 200.0,
            "short contents should produce a compact drawer: {small:?}"
        );

        let (expanded, content, view) = render_layers_height(&ctx, bounds, 580.0);
        assert!(expanded.height() > small.height() + 400.0);
        assert!((expanded.width() - small.width()).abs() < 1.0);
        assert!(
            content.y <= view.height() + 1.0,
            "contents that fit must not scroll: {view:?}, {content:?}"
        );

        let (overflow, content, view) = render_layers_height(&ctx, bounds, 1_200.0);
        assert!(
            content.y > view.height() + 100.0,
            "overflow should be scrollable"
        );
        assert!(
            overflow.top() >= bounds.top() - 1.0 && overflow.bottom() <= bounds.bottom() + 1.0,
            "drawer must stay within its available window: {overflow:?}"
        );

        let (collapsed, _, view) = render_layers_height(&ctx, bounds, 120.0);
        assert!(
            (collapsed.height() - small.height()).abs() < 1.0,
            "closing sections must shrink the drawer again"
        );
        assert!(view.height() >= 120.0);
    }

    #[test]
    fn floating_layers_reclaims_height_when_the_window_grows() {
        let ctx = egui::Context::default();
        let small_bounds = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(900.0, 350.0));
        let (small, content, view) = render_layers_height(&ctx, small_bounds, 580.0);
        assert!(content.y > view.height());
        assert!(small.bottom() <= small_bounds.bottom() + 1.0);
        let large_bounds = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(900.0, 800.0));
        let (_, content, view) = render_layers_height(&ctx, large_bounds, 580.0);
        assert!(
            content.y <= view.height() + 1.0,
            "growing the window must remove unnecessary scrolling: {view:?}, {content:?}"
        );
        let tiny_bounds = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(900.0, 100.0));
        let (tiny, content, view) = render_layers_height(&ctx, tiny_bounds, 580.0);
        assert!(content.y > view.height());
        assert!(
            tiny.top() >= tiny_bounds.top() - 1.0 && tiny.bottom() <= tiny_bounds.bottom() + 1.0
        );
    }

    #[test]
    fn floating_surfaces_inherit_disabled_document_state() {
        let ctx = egui::Context::default();
        let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(900.0, 700.0));
        for enabled in [false, true] {
            let mut window_enabled = None;
            let mut tools_enabled = None;
            // Area's first sizing pass disables its contents. Exercise settled
            // frames so that sizing does not hide the enable-state regression.
            for _ in 0..3 {
                let _ = ctx.run_test_frame(
                    egui::RawInput {
                        screen_rect: Some(rect),
                        ..Default::default()
                    },
                    |root_ui| {
                        floating_layers_window(root_ui.ctx(), enabled, rect).show(
                            root_ui.ctx(),
                            |ui| {
                                window_enabled = Some(ui.is_enabled());
                            },
                        );
                        map_tools_area(enabled, rect).show(root_ui.ctx(), |ui| {
                            tools_enabled = Some(ui.is_enabled());
                        });
                    },
                );
            }
            assert_eq!(
                window_enabled,
                Some(enabled),
                "Layers must follow the disabled document"
            );
            assert_eq!(
                tools_enabled,
                Some(enabled),
                "Map tools must follow the disabled document"
            );
        }
    }

    #[test]
    fn pinned_drawer_preserves_map_space_on_small_windows() {
        assert!(!pin_drawer_in_available_space(true, 500.0));
        assert!(pin_drawer_in_available_space(true, 800.0));
        assert!(!pin_drawer_in_available_space(false, 800.0));
    }

    struct ToolbarFrame {
        buttons: [egui::Rect; 3],
        clicked: [bool; 3],
        fit_open: bool,
        map_clicked: bool,
    }

    impl Default for ToolbarFrame {
        fn default() -> Self {
            Self {
                buttons: [egui::Rect::NOTHING; 3],
                clicked: [false; 3],
                fit_open: false,
                map_clicked: false,
            }
        }
    }

    fn toolbar_frame(ctx: &egui::Context, events: Vec<egui::Event>, dialog: bool) -> ToolbarFrame {
        let bounds = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(900.0, 700.0));
        let mut frame = ToolbarFrame::default();
        let _ = ctx.run_test_frame(
            egui::RawInput {
                screen_rect: Some(bounds),
                events,
                ..Default::default()
            },
            |root_ui| {
                // Some app dialogs render before the tools. They must still stay above them.
                if dialog {
                    egui::Window::new("Dialog covering map tools")
                        .id(egui::Id::new("Dialog covering map tools"))
                        .fixed_pos(egui::pos2(5.0, 5.0))
                        .title_bar(false)
                        .show(root_ui.ctx(), |ui| {
                            ui.allocate_space(egui::vec2(230.0, 70.0));
                        });
                }
                map_tools_area(true, bounds).show(root_ui.ctx(), |ui| {
                    super::map_tools_frame(ui.style()).show(ui, |ui| {
                        ui.horizontal(|ui| {
                            let layers = ui.selectable_label(false, "Layers");
                            let fit = ui.menu_button("Fit", |ui| ui.button("Fit to Active Nodes"));
                            let guide = ui.button("Guide");
                            frame.buttons = [layers.rect, fit.response.rect, guide.rect];
                            frame.clicked =
                                [layers.clicked(), fit.response.clicked(), guide.clicked()];
                            frame.fit_open = fit.inner.is_some();
                        });
                    });
                });
                // The real map is rendered after the toolbar and accepts clicks and drags.
                egui::CentralPanel::default().show(root_ui, |ui| {
                    frame.map_clicked = ui
                        .allocate_rect(ui.max_rect(), egui::Sense::click_and_drag())
                        .clicked();
                });
            },
        );
        frame
    }

    fn toolbar_pointer(pos: egui::Pos2, pressed: bool) -> Vec<egui::Event> {
        vec![
            egui::Event::PointerMoved(pos),
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            },
        ]
    }

    #[test]
    fn map_tool_buttons_receive_pointer_clicks_instead_of_the_map() {
        for (index, name) in ["Layers", "Fit", "Guide"].into_iter().enumerate() {
            let ctx = egui::Context::default();
            let mut measured = ToolbarFrame::default();
            for _ in 0..3 {
                measured = toolbar_frame(&ctx, vec![], false);
            }
            let pos = measured.buttons[index].center();
            let pressed = toolbar_frame(&ctx, toolbar_pointer(pos, true), false);
            let released = toolbar_frame(&ctx, toolbar_pointer(pos, false), false);
            if index == 1 {
                assert!(
                    pressed.fit_open || released.fit_open,
                    "Fit must open its menu"
                );
                assert!(
                    egui::Popup::is_any_open(&ctx),
                    "Fit menu must stay open after the click"
                );
            } else {
                assert!(
                    released.clicked[index],
                    "{name} must receive its pointer click"
                );
            }
            assert!(
                !released.map_clicked,
                "clicking {name} must not click the map beneath it"
            );
        }
    }

    #[test]
    fn dialogs_cover_map_tools_even_when_drawn_before_them() {
        let ctx = egui::Context::default();
        let mut measured = ToolbarFrame::default();
        for _ in 0..3 {
            measured = toolbar_frame(&ctx, vec![], true);
        }
        let pos = measured.buttons[0].center();
        assert_eq!(
            ctx.layer_id_at(pos).unwrap().id,
            egui::Id::new("Dialog covering map tools")
        );
        toolbar_frame(&ctx, toolbar_pointer(pos, true), true);
        let released = toolbar_frame(&ctx, toolbar_pointer(pos, false), true);
        assert!(!released.clicked.into_iter().any(|clicked| clicked));
        assert!(!released.map_clicked);
        assert_eq!(
            ctx.layer_id_at(pos).unwrap().id,
            egui::Id::new("Dialog covering map tools")
        );
    }
}
