//! Reusable, nonmodal help associated with an owner's opening lifetime.

use crate::app::InterfaceLevel;
use egui::{Id, Rect, Vec2};

/// One numbered step in a guide; `title` is the heading and `detail` the explanation.
pub(crate) struct CompanionGuideStep {
    pub title: &'static str,
    pub detail: &'static str,
}

/// The static content of one guide. `documentation_route` is a bundled docs page path (e.g.
/// `docs/how-to/...`) that the caller opens on request.
pub(crate) struct CompanionGuideSpec {
    pub title: &'static str,
    pub purpose: &'static str,
    pub steps: &'static [CompanionGuideStep],
    pub caveats: &'static [&'static str],
    pub documentation_label: &'static str,
    pub documentation_route: &'static str,
    pub auto_show_label: &'static str,
}

#[derive(Default)]
pub(crate) struct CompanionGuideResponse {
    /// The auto-show checkbox was toggled this frame; the caller should persist the preference.
    pub auto_show_changed: bool,
    /// The caller opens this bundled route through its background I/O path.
    pub documentation_route: Option<&'static str>,
}

pub(crate) const SITE_FINDER_GUIDE: CompanionGuideSpec = CompanionGuideSpec {
    title: "Site Finder Guide",
    purpose: "Compare hypothetical transmitter positions against a reference receiver, then validate your shortlist with the radios you will install.",
    steps: &[
        CompanionGuideStep {
            title: "Choose the candidate area",
            detail: "Frame the places where you could install a transmitter. Exclude fully water tiles skips only tiles affirmatively classified as entirely water; shoreline, mixed and unknown tiles remain eligible. A candidate can serve receivers outside this area within the evaluation range.",
        },
        CompanionGuideStep {
            title: "Set tile size and scoring objective",
            detail: "Type the Scan tile radius or drag Preview scan tile size to see the hex footprint. Smaller tiles add candidates and take longer to scan. Choose Geographic coverage, Population, or Target points. For Target points, add the locations or nodes you need to reach, then choose a scoring method and any minimum fade margin.",
        },
        CompanionGuideStep {
            title: "Check the comparison baseline",
            detail: "Each location tests a hypothetical radio against the selected reference radio. Check the frequency and equipment before scanning. Evaluation range is shared with Coverage. Enter Water coverage value as a percentage, with 100% giving served deep water the same credit as served land.",
        },
        CompanionGuideStep {
            title: "Choose full quality or fast",
            detail: "Full quality (CPU) evaluates every candidate with your selected propagation model, including full ITM, and is always used for Target points scans (which evaluate direct paths to each target). Fast (CPU + GPUs) shares an approximation across CPU workers and available GPUs for radial scans; it can rank sites differently and can run on CPU alone. Hover a disabled Fast button to see which setting requires Full quality. Refinement retains the saved mode. Fast has no calibrated mixed-device estimate yet; benchmark results do not validate RF predictions.",
        },
        CompanionGuideStep {
            title: "Adjust diversity live",
            detail: "Jealousy strength and neighborhood radius adjust the ranking of retained results without rerunning propagation. Nearby candidates can lose adjusted score as stronger alternatives compete. Neighborhood distance follows the retained scan's tile size; other input changes apply to the next scan.",
        },
        CompanionGuideStep {
            title: "Inspect and validate your shortlist",
            detail: "Inspect each candidate's score explanation and the retained scan's frozen radio, terrain and scoring assumptions. Check coverage and links with your actual installation settings, inspect the terrain and confirm site access before adding a network node.",
        },
    ],
    caveats: &[
        "Radial scores sum weighted receive-grade contributions. A population score is not a total number of people, and a ground score is not a percentage of the full area covered.",
        "In Target points mode, network radios use their own settings. Map points and markers use the Reference target radio profile. Downlink sends from the candidate. Uplink sends from the target. Two-way uses the weaker path to each target. Candidates missing path data for any target or failing the optional minimum fade margin are omitted.",
        "Compare scores only with compatible objectives, targets, radios, range, sampling, grade thresholds, models and data inputs. Retained results keep their scan assumptions when you edit next-scan controls.",
    ],
    documentation_label: "Find and validate candidate sites",
    documentation_route: "docs/how-to/find-and-validate-a-site.md",
    auto_show_label: "Show guide when Site Finder opens",
};

const fn viewport_steps(advanced_map: bool, advanced_layers: bool) -> [CompanionGuideStep; 10] {
    [
        CompanionGuideStep {
            title: "Pan and zoom the map",
            detail: "Drag empty map space to pan or scroll to zoom toward the pointer. Click the map or Tab to focus it for arrow-key panning and plus or minus zoom. Enter opens actions at the map center. Use the Fit menu to frame sites, their evaluation ranges, or the active coverage overlay.",
        },
        CompanionGuideStep {
            title: "Inspect terrain and coverage in 3D",
            detail: "Choose 3D on the map toolbar. Shift-drag to rotate and tilt, click the compass to face north, or choose Look down. Right-click a node for the same menu as in 2D. Opposite link directions run side by side. Click either line for its result. Open Link Profile to see the limiting obstruction and preview proposed heights. Hatched ground marks missing elevations. Load Terrain checks for downloads, and LiDAR / DSM shows cached surface heights at close range.",
        },
        CompanionGuideStep {
            title: "Make subtle terrain easier to see",
            detail: "In the 3D navigator, open Relief below Tilt and try 2× to make shallow ridges and valleys easier to see. Choose 1× True scale to restore the original proportions. Measurements and RF results use real heights at every setting.",
        },
        CompanionGuideStep {
            title: "Select and multi-select nodes",
            detail: if advanced_map {
                "Hold Control and click a node or visible amateur marker to toggle selection. Control+A selects all non-hidden nodes. Control+Shift+A selects non-hidden nodes in view. Click empty map space to clear the selection."
            } else {
                "Hold Control and click a node to toggle selection. Control+A selects all non-hidden nodes. Control+Shift+A selects non-hidden nodes in view. Click empty map space to clear the selection."
            },
        },
        CompanionGuideStep {
            title: "Lasso-select with freeform drag",
            detail: "Hold Control and drag the primary mouse button across the map to draw a freehand lasso. Release to select eligible items inside the shape. Hold Control+Shift while dragging to add to the current selection.",
        },
        CompanionGuideStep {
            title: "Move nodes with Shift-drag",
            detail: "Hold Shift and drag a node to a new location. Coverage can preview the new position while you drag, with CPU fallback. Release the mouse button to commit the move and request updated links and coverage. In an online network, RidgeCast saves the new location to the working file and syncs it when connected. Use Control+Z to undo.",
        },
        CompanionGuideStep {
            title: "Inspect links and path profiles",
            detail: "Click a link to inspect its properties. Control-click to select two radio nodes; a dashed provisional path appears when there is no established link between them. Right-click any link (or provisional path) and choose Show Link Profile to open an interactive 2D terrain elevation cross-section with Fresnel zones and clearance.",
        },
        CompanionGuideStep {
            title: "Measure paths with the Multi-Point Ruler",
            detail: "Choose Start Ruler Here from the map context menu. Click empty space or use Add Ruler Point Here to extend the route. Click a ruler section to insert a point. Drag a point to move it or click it to delete it. Each section shows its distance. The second point opens the terrain profile, where gaps indicate unavailable terrain samples.",
        },
        CompanionGuideStep {
            title: "Right-click context menus",
            detail: if advanced_map {
                "Right-click to add a node or marker, copy coordinates, open a link profile, or inspect ground and any available surface details. Right-click a node or marker to convert it. Right-click a Site Finder candidate for scan and review actions."
            } else {
                "Right-click to add a node or marker, copy coordinates, open a link profile, or inspect ground elevation. Right-click a node or marker to convert it. Select one site and use Edit selected… in Network to open Site Parameters."
            },
        },
        CompanionGuideStep {
            title: "Configure layers and appearances",
            detail: if advanced_layers {
                "Open Layers for basemaps, coverage appearance, terrain shading and contours, land cover, vector layers, and Data preparation. Signal thresholds are in Settings → Fade Margin Settings."
            } else {
                "Open Layers to choose a basemap, show the terrain overlay, or change coverage patterns and opacity. Signal thresholds are in Settings → Fade Margin Settings."
            },
        },
    ]
}

const MAIN_VIEWPORT_GUIDE: CompanionGuideSpec = CompanionGuideSpec {
    title: "Main Viewport Guide",
    purpose: "Navigate terrain, select and move sites, inspect links and coverage, and measure paths.",
    steps: &viewport_steps(true, true),
    caveats: &[
        "Shift-dragging nodes and map selection interactions are suspended while Tile Manager Mode is active, giving pointer priority to tile boundaries.",
        "Node edits are undoable with Control+Z and redoable with Control+Y (or Control+Shift+Z). After changing sites, check that link and selected-site coverage calculations have finished.",
        "On macOS, use Command for keyboard shortcuts and Control for selection gestures.",
    ],
    documentation_label: "Navigate and edit in the main viewport",
    documentation_route: "docs/how-to/navigate-and-edit-on-the-map.md",
    auto_show_label: "Show guide when the map opens",
};

pub(crate) fn main_viewport_guide(
    viewport: InterfaceLevel,
    layers: InterfaceLevel,
) -> &'static CompanionGuideSpec {
    const BASIC: CompanionGuideSpec = CompanionGuideSpec {
        steps: &viewport_steps(false, false),
        ..MAIN_VIEWPORT_GUIDE
    };
    const ADVANCED_MAP: CompanionGuideSpec = CompanionGuideSpec {
        steps: &viewport_steps(true, false),
        ..MAIN_VIEWPORT_GUIDE
    };
    const ADVANCED_LAYERS: CompanionGuideSpec = CompanionGuideSpec {
        steps: &viewport_steps(false, true),
        ..MAIN_VIEWPORT_GUIDE
    };
    match (viewport.is_advanced(), layers.is_advanced()) {
        (false, false) => &BASIC,
        (true, false) => &ADVANCED_MAP,
        (false, true) => &ADVANCED_LAYERS,
        (true, true) => &MAIN_VIEWPORT_GUIDE,
    }
}

pub(crate) const NODE_EDITOR_GUIDE: CompanionGuideSpec = CompanionGuideSpec {
    title: "Node Editor Guide",
    purpose: "Configure site equipment, antenna height and patterns, coverage range, and network roles for individual sites or across bulk selections.",
    steps: &[
        CompanionGuideStep {
            title: "Assign name, shortname, and role",
            detail: "Provide a descriptive site name and optional custom shortname for map labels and compact diagrams. Choose Repeater for a relay or User for a client; Users link to Repeaters, not directly to other Users. Non-RF Marker nodes support customizable icons (pin, tower, vehicle, house, flag, star) without participating in propagation calculations.",
        },
        CompanionGuideStep {
            title: "Inherit systems or apply site overrides",
            detail: "Radio & Antenna shows the values the node uses. Check Override to set a value for this node. Clear it to follow the System Profile, or the network setting for frequency. Experimental mode adds Simulation frequency, for a radio's own home channel, and Repeater directory, for coordination and export details.",
        },
        CompanionGuideStep {
            title: "Set coordinates and clipboard exchange",
            detail: "Click latitude or longitude to type decimal degrees. Use Copy to share the coordinates, or Paste to enter decimal degrees or degrees, minutes and seconds.",
        },
        CompanionGuideStep {
            title: "Configure antenna height, datum, and tilt",
            detail: "Enable the height override and type the antenna height in your display units. Choose above ground level (AGL) or above the modeled surface as the height reference. Antenna Tilt models electrical or mechanical tilt.",
        },
        CompanionGuideStep {
            title: "Directional patterns and target aiming",
            detail: "Override antenna directivity to switch between omnidirectional and directional radiation patterns. Enter an azimuth bearing manually (0–359°) or select an Aim Target node to automatically compute and track the precise line-of-sight compass bearing across the network.",
        },
        CompanionGuideStep {
            title: "Network health, hubs, and risk groups",
            detail: "Check Backbone Hub to designate central nodes for connectivity reachability analysis and routing trees. Enter comma-separated Risk Groups for shared failure domains (such as common power grids or towers); shared-risk independent-route analysis uses these labels.",
        },
        CompanionGuideStep {
            title: "Organize with Node Groups",
            detail: "Assign sites to one or more Node Groups. Use the checkboxes or + Add Group for one site. In Bulk Node Editor, tick Apply for Node Groups and choose how to update the selected sites.",
        },
        CompanionGuideStep {
            title: "Coverage limits and concentric range circles",
            detail: "Under Coverage calculation, check Override beside Calculate out to to set the distance (100 m to 500 km). Clear it to follow the network. Under Map display, Range Circles add distance guides independently of coverage calculations.",
        },
        CompanionGuideStep {
            title: "Batch configure with bulk editing",
            detail: "Select multiple nodes and choose Edit selected… in Network to open the Bulk Node Editor. Tick Apply beside each field to change and choose Apply to N nodes.",
        },
    ],
    caveats: &[
        "RF property edits request background link and selected-site coverage calculations. Check their completion and any missing-data warnings before interpreting the results.",
        "Single-node edits apply as you make them and close as one undo step. Bulk changes apply when you choose Apply to N nodes.",
        "Use File → Save for a local project. In an online network, choose Finish Edit or close the editor to save your changes to its working file. Your edits uploaded confirms they reached the host. Use File → Refresh Shared Network to fetch other people's edits. View links allow inspection and local calculations. Edit links can change sites and assign existing profiles and groups.",
    ],
    documentation_label: "Configure network nodes",
    documentation_route: "docs/how-to/configure-network-nodes.md",
    auto_show_label: "Show guide when the node editor opens",
};

const fn bulk_editor_steps(advanced: bool) -> [CompanionGuideStep; 3] {
    [
        CompanionGuideStep {
            title: "Choose which fields to change",
            detail: "Tick Apply beside the rows you want to change, such as Node Role, System Profile, or Node Groups. Other rows keep their current values.",
        },
        CompanionGuideStep {
            title: "Set the radio values",
            detail: if advanced {
                "Use Override for site-specific values or clear Override to use the system profile. Advanced also offers RX Sensitivity, Height Measured From, antenna pattern and tilt, Coverage Range, and Range Circles."
            } else {
                "Type TX Power, Antenna Gain, or Antenna Height with Override enabled, or clear Override to use the system profile. Changing just the height keeps its ground or surface reference."
            },
        },
        CompanionGuideStep {
            title: "Apply the edit",
            detail: "Choose Apply to N nodes. The changes form one undo step. Use File → Save for a local project. For an online network, finish or close the editor to save to the working file; check Your edits uploaded for host confirmation.",
        },
    ]
}

pub(crate) fn node_editor_guide(level: InterfaceLevel, bulk: bool) -> &'static CompanionGuideSpec {
    const BASIC: CompanionGuideSpec = CompanionGuideSpec {
        purpose: "Set up sites, choose a system profile, and edit radio equipment.",
        steps: &[
            CompanionGuideStep {
                title: "Name the site and choose its role",
                detail: "Use Site Parameters for one site. Give it a name. Choose Repeater for a relay or User for a client; Users link to Repeaters, not directly to other Users. Markers annotate the map without participating in RF calculations.",
            },
            CompanionGuideStep {
                title: "Choose a system profile",
                detail: "Radio & Antenna shows the transmit power, antenna gain, and height in use. Check Override to customize a value. Clear it to follow the system profile. Measured from shows where the height starts.",
            },
            CompanionGuideStep {
                title: "Check the coverage distance",
                detail: "Under Coverage calculation, check Override to set how far to calculate around this node. Open Advanced in Application Preferences for more radio, analysis, and map options.",
            },
            CompanionGuideStep {
                title: "Set coordinates and groups",
                detail: "In Site Parameters, edit latitude and longitude or use Copy and Paste to exchange coordinates. Use Node Groups to organize sites.",
            },
            CompanionGuideStep {
                title: "Edit several sites",
                detail: "Select multiple sites and use Edit selected… in Network. Tick Apply beside each field to change, then choose Apply to N nodes.",
            },
        ],
        ..NODE_EDITOR_GUIDE
    };
    const BASIC_BULK: CompanionGuideSpec = CompanionGuideSpec {
        purpose: "Change selected properties across several sites.",
        steps: &bulk_editor_steps(false),
        ..NODE_EDITOR_GUIDE
    };
    const ADVANCED_BULK: CompanionGuideSpec = CompanionGuideSpec {
        steps: &bulk_editor_steps(true),
        ..BASIC_BULK
    };
    match (level.is_advanced(), bulk) {
        (false, false) => &BASIC,
        (true, false) => &NODE_EDITOR_GUIDE,
        (false, true) => &BASIC_BULK,
        (true, true) => &ADVANCED_BULK,
    }
}

/// Per-opening state of a nonmodal help window. Dismissal lasts until the owner closes and
/// reopens; it is not the saved auto-show preference.
#[derive(Debug)]
pub(crate) struct CompanionGuide {
    window_id: Id,
    owner_open: bool,
    visible: bool,
    just_opened: bool,
    /// Widget that had focus (or launched the guide) when it opened; focus returns there on dismissal.
    opener: Option<Id>,
    /// The guide was the last layer the pointer pressed on; gates Escape handling.
    active: bool,
    focus_in_guide_last_frame: bool,
    /// The guide follows its parent until the user moves it; each opening
    /// reattaches it.
    attached: bool,
    last_attached_rect: Option<Rect>,
}

impl CompanionGuide {
    pub(crate) fn new(owner_id: &'static str, guide_id: &'static str) -> Self {
        Self {
            window_id: Id::new(("companion_guide", owner_id, guide_id)),
            owner_open: false,
            visible: false,
            just_opened: false,
            opener: None,
            active: false,
            focus_in_guide_last_frame: false,
            attached: false,
            last_attached_rect: None,
        }
    }

    /// Call every frame, including frames on which the owner is closed.
    ///
    /// A closed owner dismisses the guide; a fresh opening shows it only if `auto_show`.
    pub(crate) fn sync(&mut self, owner_open: bool, auto_show: bool) {
        if !owner_open {
            self.dismiss();
            self.opener = None;
        } else if !self.owner_open {
            self.visible = auto_show;
            self.just_opened = auto_show;
            self.opener = None;
        }
        self.owner_open = owner_open;
    }

    /// Reopen from the owner's Guide button, remembering its focus destination.
    pub(crate) fn reopen(&mut self, opener: Option<Id>) {
        if self.owner_open {
            self.visible = true;
            self.just_opened = true;
            self.opener = opener;
            self.active = false;
            self.focus_in_guide_last_frame = false;
        }
    }

    /// Toggle from a persistent panel's Guide button without changing auto-show.
    pub(crate) fn toggle(&mut self, opener: Option<Id>) {
        if self.is_open() {
            self.dismiss();
        } else {
            self.reopen(opener);
        }
    }

    /// True while the guide is visible; never true once its owner has closed.
    pub(crate) fn is_open(&self) -> bool {
        self.owner_open && self.visible
    }

    /// The caller owns the saved per-guide preference, defaulting it to true.
    /// Synchronize the owner before drawing; no focus is requested on opening.
    ///
    /// `parent_rect` is the owner window's screen rect, used to place the guide beside it without
    /// covering it. Dismissal (Close, Dismiss, the window X, or Escape while focus is in the
    /// guide) returns focus to the opener if it still exists.
    pub(crate) fn show(
        &mut self,
        ctx: &egui::Context,
        parent_rect: Option<Rect>,
        spec: &CompanionGuideSpec,
        auto_show: &mut bool,
    ) -> CompanionGuideResponse {
        let mut result = CompanionGuideResponse::default();
        if !self.is_open() {
            return result;
        }
        if self.just_opened {
            self.opener = self
                .opener
                .or_else(|| ctx.memory(|memory| memory.focused()));
            self.just_opened = false;
            // Every opening starts beside the parent, wherever the guide was left.
            self.attached = true;
            self.last_attached_rect = None;
        }

        let screen = ctx.content_rect();
        let placement = placement(screen, parent_rect, egui::vec2(400.0, 540.0));
        let mut maximum_size = screen.size();
        if self.attached {
            // Growing past the free space beside the parent would cover it.
            maximum_size = maximum_size.min(placement.max_size);
        }
        let mut dismissed = false;
        let mut is_open = true;
        let mut window = egui::Window::new(spec.title)
            .id(self.window_id)
            .open(&mut is_open)
            .drag_area(egui::containers::WindowDrag::Anywhere)
            .collapsible(false)
            .movable(true)
            .resizable(true)
            .default_pos(placement.rect.min)
            .default_size(placement.rect.size())
            .min_size(MIN_GUIDE_SIZE.min(maximum_size))
            .max_size(maximum_size)
            .constrain_to(screen);
        if self.attached {
            // The actual window size is clamped during layout. Constraining its position
            // before that step would shift a guide with a remembered larger size over its owner.
            window = window.current_pos(placement.rect.min).constrain(false);
        }
        let window = window.show(ctx, |ui| {
                // The footer is drawn after the scroll area so it stays pinned; its height is
                // measured and cached a frame late, with 76.0 as the first-frame guess.
                ui.horizontal(|ui| {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        dismissed |= ui
                            .button("Close")
                            .on_hover_text("Dismiss this guide for the current opening. The parent tool stays open. Use its Guide button to reopen help.")
                            .clicked();
                        ui.add(egui::Label::new(egui::RichText::new(spec.title).heading()).truncate());
                    });
                })
                .response
                .on_hover_text("Drag the guide by its heading or background to move it. Drag its edges to resize it.");
                ui.separator();

                let footer_id = self.window_id.with("footer_height");
                let footer_height: f32 = ui.data(|data| data.get_temp(footer_id)).unwrap_or(76.0);
                let footer_in_scroll = ui.available_height() < footer_height + 48.0;
                let body_height = if footer_in_scroll {
                    ui.available_height()
                } else {
                    (ui.available_height() - footer_height).max(0.0)
                };
                egui::ScrollArea::vertical()
                    .id_salt(self.window_id.with("body"))
                    .auto_shrink([false, true])
                    .min_scrolled_height(0.0)
                    .max_height(body_height)
                    .show(ui, |ui| {
                        ui.label(spec.purpose);
                        for (index, step) in spec.steps.iter().enumerate() {
                            ui.add_space(6.0);
                            ui.label(egui::RichText::new(format!("{}. {}", index + 1, step.title)).strong());
                            ui.label(step.detail);
                        }
                        for caveat in spec.caveats {
                            ui.add_space(6.0);
                            ui.small(*caveat);
                        }
                        ui.add_space(8.0);
                        if ui
                            .link(spec.documentation_label)
                            .on_hover_text("Open the bundled user documentation for this tool in your default viewer.")
                            .clicked()
                        {
                            result.documentation_route = Some(spec.documentation_route);
                        }
                        if footer_in_scroll {
                            guide_footer(ui, spec, auto_show, &mut dismissed, &mut result);
                        }
                    });
                if !footer_in_scroll {
                    let before = ui.min_rect().bottom();
                    guide_footer(ui, spec, auto_show, &mut dismissed, &mut result);
                    let measured = ui.min_rect().bottom() - before;
                    ui.data_mut(|data| data.insert_temp(footer_id, measured));
                }
            });

        if !is_open {
            dismissed = true;
        }

        if let Some(window) = window {
            if window.response.dragged() {
                self.attached = false;
            }
            if self.attached {
                let actual = window.response.rect;
                let layout_changed = self.last_attached_rect.replace(actual) != Some(actual);
                if layout_changed
                    && parent_rect.is_some_and(|parent| {
                        !placement.rect.intersects(parent) && actual.intersects(parent)
                    })
                {
                    ctx.request_repaint();
                }
            }
            let layer = window.response.layer_id;
            if let Some(pointer) = ctx.input(|input| {
                input
                    .pointer
                    .any_pressed()
                    .then(|| input.pointer.interact_pos())
                    .flatten()
            }) {
                self.active = ctx.layer_id_at(pointer) == Some(layer);
            }
            let focused = ctx.memory(|memory| memory.focused());
            let focus_in_guide = focused
                .and_then(|id| ctx.read_response(id))
                .is_some_and(|response| response.layer_id == layer);
            if focused.is_some() && !focus_in_guide {
                self.active = false;
            }
            // egui clears ordinary widget focus at the beginning of an Escape
            // frame, so remember whether keyboard focus was in this guide.
            let escape_applies = focus_in_guide
                || (focused.is_none() && (self.active || self.focus_in_guide_last_frame));
            if escape_applies
                && ctx.memory(|memory| memory.allows_interaction(layer))
                && ctx
                    .input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
            {
                dismissed = true;
            }
            self.focus_in_guide_last_frame = focus_in_guide;
        }
        if dismissed {
            self.dismiss();
            if let Some(opener) = self.opener.filter(|id| ctx.read_response(*id).is_some()) {
                ctx.memory_mut(|memory| memory.request_focus(opener));
            }
        }
        result
    }

    /// Hides the guide for this owner opening. Keeps `opener` so `show` can still restore focus.
    pub(super) fn dismiss(&mut self) {
        self.visible = false;
        self.just_opened = false;
        self.active = false;
        self.focus_in_guide_last_frame = false;
    }
}

/// The auto-show checkbox and Dismiss button, reporting through `result` and `dismissed`.
fn guide_footer(
    ui: &mut egui::Ui,
    spec: &CompanionGuideSpec,
    auto_show: &mut bool,
    dismissed: &mut bool,
    result: &mut CompanionGuideResponse,
) {
    ui.separator();
    result.auto_show_changed |= ui
        .checkbox(auto_show, spec.auto_show_label)
        .on_hover_text("Remember whether this guide appears when its tool opens. Turning this off does not dismiss the current guide; the Guide button remains available.")
        .changed();
    *dismissed |= ui
        .button("Dismiss guide")
        .on_hover_text("Close help for this opening and return focus to its opener when available. This leaves the tool open and keeps your auto-show preference.")
        .clicked();
}

const GUIDE_GAP: f32 = 12.0;
const MIN_GUIDE_SIZE: Vec2 = Vec2::new(260.0, 180.0);

/// Where a guide sits, and how far it may grow without covering its parent.
#[derive(Clone, Copy, Debug, PartialEq)]
struct GuidePlacement {
    rect: Rect,
    max_size: Vec2,
}

/// Which side of the parent a candidate placement sits on, in order of preference.
#[derive(Clone, Copy)]
enum Side {
    Right,
    Left,
    Below,
    Above,
}

/// Prefers the full-size guide beside the parent, then the largest space that
/// leaves the parent uncovered, then whichever side covers the least of it.
fn placement(screen: Rect, parent: Option<Rect>, size: Vec2) -> GuidePlacement {
    let margin = egui::vec2(
        8.0_f32.min(screen.width() * 0.25),
        8.0_f32.min(screen.height() * 0.25),
    );
    let bounds = screen.shrink2(margin);
    let min = MIN_GUIDE_SIZE.min(bounds.size());
    let size = size.max(min).min(bounds.size());
    let Some(parent) = parent.filter(|rect| rect.is_finite() && rect.is_positive()) else {
        return GuidePlacement {
            rect: Rect::from_min_size(bounds.right_top() - egui::vec2(size.x, 0.0), size),
            max_size: bounds.size(),
        };
    };
    let candidates = [Side::Right, Side::Left, Side::Below, Side::Above]
        .map(|side| beside(bounds, parent, size, min, side));
    let covered = |candidate: &GuidePlacement, rect: Rect| {
        let overlap = candidate.rect.intersect(rect);
        if overlap.is_positive() {
            overlap.area()
        } else {
            0.0
        }
    };
    let clear = || {
        candidates
            .iter()
            .filter(|candidate| covered(candidate, parent) == 0.0)
    };
    // `min_by` keeps the earliest side on ties.
    clear()
        .find(|candidate| candidate.rect.size() == size)
        .or_else(|| clear().min_by(|a, b| b.rect.area().total_cmp(&a.rect.area())))
        .or_else(|| {
            // Keep the owner's title bar and first toolbar row reachable in cramped layouts.
            let toolbar = Rect::from_min_max(
                parent.min,
                egui::pos2(parent.right(), (parent.top() + 56.0).min(parent.bottom())),
            );
            candidates.iter().min_by(|a, b| {
                covered(a, toolbar)
                    .total_cmp(&covered(b, toolbar))
                    .then_with(|| covered(a, parent).total_cmp(&covered(b, parent)))
            })
        })
        .copied()
        .unwrap_or(candidates[0])
}

/// Fits the guide into the free space on one side of the parent, shrinking it
/// no smaller than `min`; with less room it sits against the screen edge.
fn beside(bounds: Rect, parent: Rect, size: Vec2, min: Vec2, side: Side) -> GuidePlacement {
    let beside_top = parent.top().clamp(bounds.top(), bounds.bottom() - size.y);
    let stacked_left = parent.left().clamp(bounds.left(), bounds.right() - size.x);
    match side {
        Side::Right => {
            let width = (bounds.right() - parent.right() - GUIDE_GAP).clamp(min.x, size.x);
            let left = (parent.right() + GUIDE_GAP).clamp(bounds.left(), bounds.right() - width);
            let rect = Rect::from_min_size(egui::pos2(left, beside_top), egui::vec2(width, size.y));
            GuidePlacement {
                rect,
                max_size: bounds.max - rect.min,
            }
        }
        Side::Left => {
            let width = (parent.left() - GUIDE_GAP - bounds.left()).clamp(min.x, size.x);
            let right = (parent.left() - GUIDE_GAP).clamp(bounds.left() + width, bounds.right());
            let rect = Rect::from_min_size(
                egui::pos2(right - width, beside_top),
                egui::vec2(width, size.y),
            );
            GuidePlacement {
                rect,
                max_size: egui::vec2(width, bounds.bottom() - rect.top()),
            }
        }
        Side::Below => {
            let height = (bounds.bottom() - parent.bottom() - GUIDE_GAP).clamp(min.y, size.y);
            let top = (parent.bottom() + GUIDE_GAP).clamp(bounds.top(), bounds.bottom() - height);
            let rect =
                Rect::from_min_size(egui::pos2(stacked_left, top), egui::vec2(size.x, height));
            GuidePlacement {
                rect,
                max_size: bounds.max - rect.min,
            }
        }
        Side::Above => {
            let height = (parent.top() - GUIDE_GAP - bounds.top()).clamp(min.y, size.y);
            let bottom = (parent.top() - GUIDE_GAP).clamp(bounds.top() + height, bounds.bottom());
            let rect = Rect::from_min_size(
                egui::pos2(stacked_left, bottom - height),
                egui::vec2(size.x, height),
            );
            GuidePlacement {
                rect,
                max_size: egui::vec2(bounds.right() - rect.left(), height),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::Pos2;

    #[test]
    fn link_profile_guide_dismissal_survives_pair_switch() {
        let mut guide = CompanionGuide::new("link-profile-workbench", "link-profile-guide");
        guide.sync(true, true);
        guide.dismiss();
        // Pair switching and Refresh keep the same owner opening.
        guide.sync(true, true);
        assert!(!guide.is_open());
        guide.reopen(None);
        assert!(guide.is_open());
    }
    #[test]
    fn link_profile_guide_closes_during_preparation_close() {
        let mut guide = CompanionGuide::new("link-profile-workbench", "link-profile-guide");
        guide.sync(true, true);
        assert!(guide.is_open());
        guide.sync(false, true);
        assert!(!guide.is_open());
        guide.sync(true, true);
        assert!(guide.is_open());
    }
    #[test]
    fn dismissal_lasts_for_one_owner_opening() {
        let mut guide = CompanionGuide::new("site_finder", "guide");
        guide.sync(false, true);
        assert!(!guide.is_open());
        guide.sync(true, true);
        assert!(guide.is_open());
        guide.dismiss();
        guide.sync(true, true);
        assert!(!guide.is_open(), "rendering must not undo dismissal");
        guide.sync(false, true);
        guide.sync(true, true);
        assert!(guide.is_open(), "a new opening restores enabled help");
        guide.sync(false, true);
        assert!(!guide.is_open(), "the guide cannot outlive its owner");
    }

    #[test]
    fn opt_out_still_allows_manual_help_without_changing_the_preference() {
        let mut guide = CompanionGuide::new("site_finder", "guide");
        guide.sync(true, false);
        assert!(!guide.is_open());
        guide.reopen(Some(Id::new("guide_button")));
        assert!(guide.is_open());
        guide.sync(true, false);
        assert!(guide.is_open(), "opt-out applies to the next opening");
        guide.sync(false, false);
        guide.sync(true, false);
        assert!(!guide.is_open());
        guide.sync(true, true);
        assert!(
            !guide.is_open(),
            "checking auto-show is not an opening edge"
        );
        guide.sync(false, true);
        guide.sync(true, true);
        assert!(guide.is_open());
    }

    #[test]
    fn second_owner_has_an_independent_lifetime_and_stable_window_id() {
        let mut sites = CompanionGuide::new("site_finder", "intro");
        let mut coverage = CompanionGuide::new("coverage", "intro");
        assert_ne!(sites.window_id, coverage.window_id);
        assert_eq!(
            sites.window_id,
            CompanionGuide::new("site_finder", "intro").window_id
        );
        sites.sync(true, true);
        coverage.sync(true, true);
        sites.dismiss();
        assert!(!sites.is_open());
        assert!(coverage.is_open());
        coverage.sync(false, true);
        assert!(!coverage.is_open());
        sites.sync(true, true);
        assert!(
            !sites.is_open(),
            "closing another owner does not reopen this guide"
        );
    }

    #[test]
    fn placement_uses_free_space_beside_the_parent() {
        let screen = Rect::from_min_size(Pos2::ZERO, egui::vec2(1200.0, 800.0));
        let size = egui::vec2(380.0, 500.0);
        let left_parent = Rect::from_min_size(egui::pos2(20.0, 30.0), egui::vec2(600.0, 600.0));
        let right = placement(screen, Some(left_parent), size).rect;
        assert!(right.left() >= left_parent.right() + 12.0);
        assert_eq!(right.top(), 30.0);
        let right_parent = Rect::from_min_size(egui::pos2(650.0, 40.0), egui::vec2(500.0, 600.0));
        let left = placement(screen, Some(right_parent), size).rect;
        assert!(left.right() <= right_parent.left() - 12.0);
        assert_eq!(left.top(), 40.0);
    }

    #[test]
    fn placement_adapts_to_available_space_beside_centered_parent() {
        let screen = Rect::from_min_size(Pos2::ZERO, egui::vec2(1920.0, 1080.0));
        let size = egui::vec2(400.0, 540.0);
        // Centered 1100px window on 1920px screen leaves 390px free space on each side (< 400px, but >= 260px min width).
        let centered_parent =
            Rect::from_min_size(egui::pos2(410.0, 40.0), egui::vec2(1100.0, 760.0));
        let guide = placement(screen, Some(centered_parent), size).rect;
        assert!(guide.left() >= centered_parent.right() + 12.0);
        assert!(guide.right() <= screen.right() - 8.0);
        assert_eq!(guide.top(), 40.0);
        assert!(guide.width() >= 260.0);
    }

    #[test]
    fn small_screen_fallback_keeps_the_entire_initial_window_reachable() {
        let screen = Rect::from_min_size(egui::pos2(100.0, 50.0), egui::vec2(340.0, 260.0));
        let parent = Rect::from_min_size(egui::pos2(108.0, 58.0), egui::vec2(324.0, 240.0));
        let guide = placement(screen, Some(parent), egui::vec2(380.0, 500.0)).rect;
        assert!(screen.contains_rect(guide));
        assert!(guide.width() <= 324.0);
        assert!(guide.height() <= 244.0);
    }

    #[test]
    fn wide_parent_puts_the_guide_below_instead_of_over_it() {
        let screen = Rect::from_min_size(Pos2::ZERO, egui::vec2(1280.0, 1000.0));
        let parent = Rect::from_min_size(egui::pos2(100.0, 0.0), egui::vec2(1106.0, 766.0));
        let guide = placement(screen, Some(parent), egui::vec2(400.0, 540.0));
        assert!(!guide.rect.intersects(parent), "{guide:?}");
        assert!(guide.rect.top() >= parent.bottom() + GUIDE_GAP);
        assert!(guide.rect.height() >= MIN_GUIDE_SIZE.y);
        assert!(guide.max_size.y <= screen.bottom() - guide.rect.top());
    }

    #[test]
    fn full_screen_parent_is_covered_as_little_as_possible() {
        let screen = Rect::from_min_size(Pos2::ZERO, egui::vec2(1110.0, 770.0));
        let parent = Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(1106.0, 766.0));
        let guide = placement(screen, Some(parent), egui::vec2(400.0, 540.0)).rect;
        assert!(screen.contains_rect(guide));
        // A minimum-height strip along the bottom covers less than a
        // minimum-width column on either side.
        assert_eq!(guide.height(), MIN_GUIDE_SIZE.y);
        assert_eq!(guide.bottom(), screen.bottom() - 8.0);
    }

    fn run_parent_frame(
        ctx: &egui::Context,
        guide: &mut CompanionGuide,
        parent: Rect,
        events: Vec<egui::Event>,
    ) -> Rect {
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(1600.0, 900.0))),
                events,
                ..Default::default()
            },
            |_| {
                guide.show(ctx, Some(parent), &SITE_FINDER_GUIDE, &mut true);
            },
        );
        output.textures_delta.clear();
        ctx.memory(|memory| memory.area_rect(guide.window_id))
            .expect("guide was rendered")
    }

    #[test]
    fn guide_follows_its_parent_until_moved_and_reattaches_on_reopen() {
        let ctx = egui::Context::default();
        let mut guide = CompanionGuide::new("site_finder", "guide");
        guide.sync(true, true);
        let parent = Rect::from_min_size(egui::pos2(20.0, 30.0), egui::vec2(700.0, 600.0));
        let mut window = Rect::NOTHING;
        for _ in 0..3 {
            window = run_parent_frame(&ctx, &mut guide, parent, vec![]);
        }
        assert!(!window.intersects(parent), "{window:?}");
        let moved = parent.translate(egui::vec2(400.0, 0.0));
        for _ in 0..2 {
            window = run_parent_frame(&ctx, &mut guide, moved, vec![]);
        }
        assert!(!window.intersects(moved), "the guide follows its parent");

        // Grab the empty start of the heading row; the body scrolls on drag.
        let grab = window.min + egui::vec2(40.0, 14.0);
        let dropped = grab + egui::vec2(-200.0, 0.0);
        let press = |pos, pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        run_parent_frame(
            &ctx,
            &mut guide,
            moved,
            vec![egui::Event::PointerMoved(grab), press(grab, true)],
        );
        run_parent_frame(
            &ctx,
            &mut guide,
            moved,
            vec![egui::Event::PointerMoved(dropped)],
        );
        run_parent_frame(&ctx, &mut guide, moved, vec![press(dropped, false)]);
        window = run_parent_frame(&ctx, &mut guide, moved, vec![]);
        assert!(!guide.attached, "dragging detaches the guide");
        assert!(
            window.intersects(moved),
            "the user may place it over the parent"
        );

        guide.reopen(None);
        window = run_parent_frame(&ctx, &mut guide, moved, vec![]);
        assert!(guide.attached);
        assert!(
            !window.intersects(moved),
            "reopening places it beside the parent"
        );
    }

    #[test]
    fn wider_profile_keeps_the_guide_attached_when_it_must_shrink() {
        let ctx = egui::Context::default();
        let mut guide = CompanionGuide::new("link_profile", "guide");
        guide.sync(true, true);
        let mut parent = Rect::from_min_size(egui::pos2(16.0, 24.0), egui::vec2(1040.0, 680.0));
        for _ in 0..3 {
            run_parent_frame(&ctx, &mut guide, parent, vec![]);
        }
        // The full guide no longer fits, but the right-hand space is still wider than its minimum.
        parent.max.x = 1290.0;
        let rendered = run_parent_frame(&ctx, &mut guide, parent, vec![]);
        assert!(
            guide.attached,
            "constraint correction detached a guide without a drag: {rendered:?}"
        );
        assert!(
            rendered.left() >= parent.right(),
            "owner {parent:?} overlapped by {rendered:?}"
        );
        parent.max.x = 1220.0;
        let rendered = run_parent_frame(&ctx, &mut guide, parent, vec![]);
        assert!(
            rendered.left() >= parent.right() + GUIDE_GAP - 1.0,
            "{rendered:?}"
        );
    }

    fn run_frame(
        ctx: &egui::Context,
        guide: &mut CompanionGuide,
        screen: Vec2,
        events: Vec<egui::Event>,
        focus_parent: bool,
    ) {
        let mut text = String::from("parent setting");
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, screen)),
                events,
                ..Default::default()
            },
            |ui| {
                let edit = ui.add(egui::TextEdit::singleline(&mut text).id(Id::new("parent_edit")));
                if focus_parent {
                    edit.request_focus();
                }
                guide.show(ctx, None, &SITE_FINDER_GUIDE, &mut true);
            },
        );
        output.textures_delta.clear();
    }

    fn key_event(key: egui::Key) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }
    }

    #[test]
    fn auto_open_draws_a_nonmodal_window_without_stealing_parent_focus() {
        let ctx = egui::Context::default();
        let mut guide = CompanionGuide::new("site_finder", "guide");
        guide.sync(true, true);
        run_frame(&ctx, &mut guide, egui::vec2(1200.0, 800.0), vec![], true);
        assert!(
            ctx.memory(|memory| memory.area_rect(guide.window_id))
                .is_some()
        );
        assert_eq!(
            ctx.memory(|memory| memory.focused()),
            Some(Id::new("parent_edit"))
        );
        assert!(ctx.memory(|memory| memory.top_modal_layer()).is_none());
    }

    #[test]
    fn escape_in_parent_edit_does_not_dismiss_the_guide() {
        let ctx = egui::Context::default();
        let mut guide = CompanionGuide::new("site_finder", "guide");
        guide.sync(true, true);
        run_frame(&ctx, &mut guide, egui::vec2(1200.0, 800.0), vec![], true);
        run_frame(
            &ctx,
            &mut guide,
            egui::vec2(1200.0, 800.0),
            vec![key_event(egui::Key::Escape)],
            false,
        );
        assert!(guide.is_open());
    }

    #[test]
    fn keyboard_entry_then_escape_dismisses_and_restores_parent_focus() {
        let ctx = egui::Context::default();
        let mut guide = CompanionGuide::new("site_finder", "guide");
        guide.sync(true, true);
        run_frame(&ctx, &mut guide, egui::vec2(1200.0, 800.0), vec![], true);
        for _ in 0..6 {
            run_frame(
                &ctx,
                &mut guide,
                egui::vec2(1200.0, 800.0),
                vec![key_event(egui::Key::Tab)],
                false,
            );
            if guide.focus_in_guide_last_frame {
                break;
            }
        }
        assert!(guide.focus_in_guide_last_frame, "Tab can enter the guide");
        run_frame(
            &ctx,
            &mut guide,
            egui::vec2(1200.0, 800.0),
            vec![key_event(egui::Key::Escape)],
            false,
        );
        assert!(!guide.is_open());
        assert_eq!(
            ctx.memory(|memory| memory.focused()),
            Some(Id::new("parent_edit"))
        );
    }

    fn activate_guide_by_pointer(ctx: &egui::Context, guide: &mut CompanionGuide) {
        for _ in 0..3 {
            run_frame(ctx, guide, egui::vec2(1200.0, 800.0), vec![], false);
        }
        let window = ctx
            .memory(|memory| memory.area_rect(guide.window_id))
            .unwrap();
        let pos = window.min + egui::vec2(40.0, 90.0);
        run_frame(
            ctx,
            guide,
            egui::vec2(1200.0, 800.0),
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            false,
        );
        assert!(guide.active, "clicking the guide activates it");
    }

    #[test]
    fn escape_after_pointer_entry_dismisses_and_restores_opener_focus() {
        let ctx = egui::Context::default();
        let mut guide = CompanionGuide::new("site_finder", "guide");
        guide.sync(true, true);
        run_frame(&ctx, &mut guide, egui::vec2(1200.0, 800.0), vec![], true);
        activate_guide_by_pointer(&ctx, &mut guide);
        run_frame(
            &ctx,
            &mut guide,
            egui::vec2(1200.0, 800.0),
            vec![key_event(egui::Key::Escape)],
            false,
        );
        assert!(!guide.is_open());
        assert_eq!(
            ctx.memory(|memory| memory.focused()),
            Some(Id::new("parent_edit"))
        );
    }

    #[test]
    fn returning_focus_to_parent_edit_deactivates_guide_escape() {
        let ctx = egui::Context::default();
        let mut guide = CompanionGuide::new("site_finder", "guide");
        guide.sync(true, true);
        run_frame(&ctx, &mut guide, egui::vec2(1200.0, 800.0), vec![], true);
        activate_guide_by_pointer(&ctx, &mut guide);
        run_frame(&ctx, &mut guide, egui::vec2(1200.0, 800.0), vec![], true);
        run_frame(
            &ctx,
            &mut guide,
            egui::vec2(1200.0, 800.0),
            vec![key_event(egui::Key::Escape)],
            false,
        );
        assert!(
            guide.is_open(),
            "Escape belongs to the parent after focus returns there"
        );
    }

    #[test]
    fn rendered_guide_fits_a_small_viewport() {
        let ctx = egui::Context::default();
        let mut guide = CompanionGuide::new("site_finder", "guide");
        guide.sync(true, true);
        for screen in [
            egui::vec2(340.0, 240.0),
            egui::vec2(320.0, 180.0),
            egui::vec2(260.0, 120.0),
        ] {
            for _ in 0..4 {
                run_frame(&ctx, &mut guide, screen, vec![], false);
            }
            let window = ctx
                .memory(|memory| memory.area_rect(guide.window_id))
                .expect("guide was rendered");
            assert!(
                Rect::from_min_size(Pos2::ZERO, screen).contains_rect(window),
                "{window:?}"
            );
        }
    }

    #[test]
    fn map_and_node_guides_follow_their_surface_levels() {
        let details = |guide: &CompanionGuideSpec| {
            guide
                .steps
                .iter()
                .map(|step| step.detail)
                .collect::<Vec<_>>()
                .join(" ")
        };
        for viewport in InterfaceLevel::ALL {
            for layers in InterfaceLevel::ALL {
                let guide = details(main_viewport_guide(viewport, layers));
                assert_eq!(guide.contains("Site Finder"), viewport.is_advanced());
                assert_eq!(guide.contains("Data preparation"), layers.is_advanced());
                assert!(guide.contains("Start Ruler Here"));
            }
        }
        let basic = details(node_editor_guide(InterfaceLevel::Basic, false));
        let advanced = details(node_editor_guide(InterfaceLevel::Advanced, false));
        assert!(basic.contains("Radio & Antenna"));
        assert!(basic.contains("Measured from"));
        assert!(basic.contains("Coverage calculation"));
        assert!(!basic.contains("Backbone Hub"));
        assert!(advanced.contains("Backbone Hub"));
        for level in InterfaceLevel::ALL {
            let bulk = details(node_editor_guide(level, true));
            assert!(bulk.contains("Apply to N nodes"));
            assert_eq!(bulk.contains("Height Measured From"), level.is_advanced());
            assert!(!bulk.contains("Copy and Paste"));
            assert!(!bulk.contains("Aim Target"));
        }
    }

    #[test]
    fn main_viewport_guide_spec_covers_key_interactions_and_hotkeys() {
        assert_eq!(MAIN_VIEWPORT_GUIDE.title, "Main Viewport Guide");
        assert_eq!(
            MAIN_VIEWPORT_GUIDE.documentation_route,
            "docs/how-to/navigate-and-edit-on-the-map.md"
        );
        let titles: Vec<_> = MAIN_VIEWPORT_GUIDE.steps.iter().map(|s| s.title).collect();
        assert!(titles.iter().any(|t| t.contains("Pan and zoom")));
        assert!(titles.iter().any(|t| t.contains("Select and multi-select")));
        assert!(titles.iter().any(|t| t.contains("Lasso-select")));
        assert!(
            titles
                .iter()
                .any(|t| t.contains("Move nodes with Shift-drag"))
        );
        assert!(titles.iter().any(|t| t.contains("Inspect links")));
        assert!(titles.iter().any(|t| t.contains("Multi-Point Ruler")));
        assert!(titles.iter().any(|t| t.contains("context menus")));
        assert!(titles.iter().any(|t| t.contains("layers and appearances")));

        let details: String = MAIN_VIEWPORT_GUIDE
            .steps
            .iter()
            .map(|s| s.detail)
            .collect::<Vec<_>>()
            .join(" ");
        assert!(details.contains("Shift"));
        assert!(details.contains("Control"));
        assert!(details.contains("Control+Shift"));
        assert!(details.contains("Control+A"));
        assert!(details.contains("Control+Shift+A"));
        assert!(details.contains("Control+Z"));
        assert!(details.contains("Fit menu"));
        assert!(details.contains("arrow-key panning"));
        assert!(details.contains("Enter opens actions at the map center"));
        assert!(details.contains("Ruler"));
    }

    #[test]
    fn node_editor_guide_spec_covers_key_features_and_overrides() {
        assert_eq!(NODE_EDITOR_GUIDE.title, "Node Editor Guide");
        assert_eq!(
            NODE_EDITOR_GUIDE.documentation_route,
            "docs/how-to/configure-network-nodes.md"
        );
        let titles: Vec<_> = NODE_EDITOR_GUIDE.steps.iter().map(|s| s.title).collect();
        assert!(
            titles
                .iter()
                .any(|t| t.contains("name, shortname, and role"))
        );
        assert!(
            titles
                .iter()
                .any(|t| t.contains("Inherit systems or apply site overrides"))
        );
        assert!(
            titles
                .iter()
                .any(|t| t.contains("Set coordinates and clipboard exchange"))
        );
        assert!(
            titles
                .iter()
                .any(|t| t.contains("antenna height, datum, and tilt"))
        );
        assert!(
            titles
                .iter()
                .any(|t| t.contains("Directional patterns and target aiming"))
        );
        assert!(
            titles
                .iter()
                .any(|t| t.contains("Network health, hubs, and risk groups"))
        );
        assert!(
            titles
                .iter()
                .any(|t| t.contains("Coverage limits and concentric range circles"))
        );
        assert!(
            titles
                .iter()
                .any(|t| t.contains("Batch configure with bulk editing"))
        );

        let details: String = NODE_EDITOR_GUIDE
            .steps
            .iter()
            .map(|s| s.detail)
            .collect::<Vec<_>>()
            .join(" ");
        assert!(details.contains("System Profile"));
        assert!(details.contains("Override"));
        assert!(details.contains("Aim Target"));
        assert!(details.contains("Range Circles"));
        assert!(details.contains("Bulk Node Editor"));
        assert!(details.contains("Backbone Hub"));
        assert!(details.contains("Risk Groups"));
        assert!(details.contains("AGL"));
    }
}
