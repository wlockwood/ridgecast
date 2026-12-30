//! On-demand companion guides for workspace panels and substantial tools.

use std::collections::{BTreeMap, HashMap};

use super::companion_guide::{CompanionGuide, CompanionGuideSpec, CompanionGuideStep};
use crate::app::InterfaceLevel;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum ToolGuide {
    Network,
    Coverage,
    Layers,
    Analysis,
    Reports,
    PacketDelivery,
    TrafficSimulation,
    WaevComparison,
    RepeaterChain,
    HeightStudy,
    Performance,
    TileManager,
    Terrain,
    LandCover,
    LocalData,
    Amateur,
    NodeSources,
    OfflineArea,
    Readiness,
    Downloads,
    CoverageExport,
    GisExport,
    Systems,
    Preferences,
    FadeMargin,
    LinkViewSettings,
    Noise,
    BulkAdd,
    Ruler,
}

#[derive(Clone)]
struct Registration {
    kind: ToolGuide,
    spec: &'static CompanionGuideSpec,
    window_id: Option<egui::Id>,
    rect: egui::Rect,
    opener: Option<egui::Id>,
    toggle_on_click: bool,
}

fn registration_id() -> egui::Id {
    egui::Id::new("tool-guide-owners-this-frame")
}

pub(crate) fn begin_frame(ctx: &egui::Context) {
    ctx.data_mut(|data| {
        data.get_temp_mut_or_default::<Vec<Registration>>(registration_id())
            .clear();
    });
}

/// Register the visible owner even when the button is not clicked. Rendering after all owners
/// lets closing a tool dismiss its guide without coupling help to each tool's job state.
pub(crate) fn button(ui: &mut egui::Ui, kind: ToolGuide) {
    button_with_anchor(ui, kind, Some(ui.layer_id().id), false);
}

/// Panels share the full-window background layer; anchor to their own bounds instead.
pub(crate) fn panel_button(ui: &mut egui::Ui, kind: ToolGuide) {
    button_with_anchor(ui, kind, None, false);
}

/// Toggle help beside a persistent panel without changing its auto-show preference.
pub(crate) fn panel_toggle_button(ui: &mut egui::Ui, kind: ToolGuide) {
    button_with_anchor(ui, kind, None, true);
}

fn button_with_anchor(
    ui: &mut egui::Ui,
    kind: ToolGuide,
    window_id: Option<egui::Id>,
    toggle_on_click: bool,
) {
    let spec = kind.spec(super::interface_level::current());
    let response = ui.button("Guide").on_hover_text(format!(
        "{} {} for the workflow, important limits, and full documentation.",
        if toggle_on_click {
            "Show or hide"
        } else {
            "Open"
        },
        spec.title
    ));
    let registration = Registration {
        kind,
        spec,
        window_id,
        rect: ui.max_rect().intersect(ui.clip_rect()),
        opener: response.clicked().then_some(response.id),
        toggle_on_click,
    };
    ui.ctx().data_mut(|data| {
        data.get_temp_mut_or_default::<Vec<Registration>>(registration_id())
            .push(registration);
    });
}

#[derive(Default)]
pub(crate) struct ToolGuides {
    guides: HashMap<ToolGuide, CompanionGuide>,
}

impl ToolGuides {
    pub(crate) fn show(
        &mut self,
        ctx: &egui::Context,
        preferences: &mut BTreeMap<String, bool>,
    ) -> bool {
        let registrations = ctx.data_mut(|data| {
            std::mem::take(data.get_temp_mut_or_default::<Vec<Registration>>(registration_id()))
        });
        self.sync(&registrations, preferences);
        let mut changed = false;
        for owner in registrations {
            let spec = owner.spec;
            let mut auto_show = preferences.get(spec.title).copied().unwrap_or(false);
            let parent = owner
                .window_id
                .and_then(|id| ctx.memory(|memory| memory.area_rect(id)))
                .unwrap_or(owner.rect);
            let response = self
                .guides
                .get_mut(&owner.kind)
                .map(|guide| guide.show(ctx, Some(parent), spec, &mut auto_show));
            if let Some(response) = response {
                if response.auto_show_changed {
                    preferences.insert(spec.title.to_owned(), auto_show);
                    changed = true;
                }
                if let Some(route) = response.documentation_route {
                    crate::app::file_commands::spawn_open_documentation(route);
                }
            }
        }
        changed
    }

    fn sync(&mut self, owners: &[Registration], preferences: &BTreeMap<String, bool>) {
        for (kind, guide) in &mut self.guides {
            if !owners.iter().any(|owner| owner.kind == *kind) {
                guide.sync(false, false);
            }
        }
        for owner in owners {
            let spec = owner.spec;
            let guide = self
                .guides
                .entry(owner.kind)
                .or_insert_with(|| CompanionGuide::new("tool", spec.title));
            guide.sync(true, preferences.get(spec.title).copied().unwrap_or(false));
            if let Some(opener) = owner.opener {
                if owner.toggle_on_click {
                    guide.toggle(Some(opener));
                } else {
                    guide.reopen(Some(opener));
                }
            }
        }
    }
}

macro_rules! guide {
    ($title:literal, $purpose:literal, $route:literal, [$(($heading:literal, $detail:literal)),+ $(,)?], [$($caveat:literal),* $(,)?]) => {
        &CompanionGuideSpec {
            title: $title,
            purpose: $purpose,
            steps: &[$(CompanionGuideStep { title: $heading, detail: $detail }),+],
            caveats: &[$($caveat),*],
            documentation_label: "Open full documentation",
            documentation_route: $route,
            auto_show_label: "Show guide when this tool opens",
        }
    };
}

impl ToolGuide {
    fn spec(self, level: InterfaceLevel) -> &'static CompanionGuideSpec {
        match self {
            Self::Network => guide!(
                "Network Guide",
                "Select sites and inspect the links that matter to your network.",
                "docs/reference/controls-and-shortcuts.md",
                [
                    (
                        "Select and locate sites",
                        "Click a row to select a site; Control-click toggles additional sites. Double-click a row to center the map. Sorting changes the list order, not the network."
                    ),
                    (
                        "Edit one site or a group",
                        "Use Edit selected… for a single site or the bulk editor. Right-click a row for site actions. Enabled, visible radio sites are eligible for calculations; markers are annotations."
                    ),
                    (
                        "Work with a shared network",
                        "A view link lets you inspect sites and run calculations on this computer. An edit link lets you change sites. RidgeCast saves completed edits to the online working file and syncs them when connected. The administrator and publisher can also change shared frequency, systems, and groups."
                    ),
                    (
                        "Read Viable Links",
                        "Incoming and outgoing links are directional and must meet Visible Link Threshold. Open a link's profile to check both directions and path clearance."
                    )
                ],
                [
                    "A displayed link is a model prediction; validate important paths with actual equipment and field measurements.",
                    "The working file keeps your workspace and lets you reopen online networks offline. File → Export Local Copy… makes a separate editable project without credentials."
                ]
            ),
            Self::LinkViewSettings => guide!(
                "Link View Settings Guide",
                "Choose what link colors mean, then narrow the displayed results for the planning question you want to answer.",
                "docs/reference/link-view-settings.md",
                [
                    (
                        "Choose a view",
                        "Expand a section and press Use this view. Using this view marks the active choice. Fade Margin shows signal headroom, Distance shows path length, Fortuity favors long paths with headroom, and Connectivity Potential compares network connections on both sides. Hidden removes calculated map links."
                    ),
                    (
                        "Separate color scales from filters",
                        "Per-view filters hide calculated results; they do not change radio calculations. Distance, Fortuity and Connectivity Potential offer relative colors; Fade Margin uses its numeric endpoints. Relative colors stretch from the lowest to the highest displayed value, including offscreen links. A high color can therefore mean best in this group even when every link has little headroom. Fixed scales keep the same numeric meaning across groups."
                    ),
                    (
                        "Set Fortuity assumptions",
                        "Defaults show paths from 1 to 500 miles with at least 0 dB fade margin. The global Visible Link Threshold can raise that minimum; find it in Settings → Fade Margin Settings. Divide distance by Full distance credit and margin by Full fade-margin credit, clamp each to 0–1, then multiply. Defaults of 500 miles and 30 dB give 250 miles / 15 dB a score of 0.25. A zero-margin link scores zero; it is visible only when the global threshold also allows it."
                    ),
                    (
                        "Read recursive connectivity",
                        "Connectivity Potential uses two-way links passing the global margin minimum. Changing that minimum rebuilds the graph; per-view filters do not. It has hop retention and a minimum-score filter, without distance or per-view margin controls. Remove the tested connection; breadth-first search from each end. Assign each other connection to the nearer end, splitting equal-distance ties. Count each logical connection once. Default 0.50 retention gives connections directly touching each endpoint credit 1, then 0.5, 0.25 per extra hop. Each side starts at 1; score = 2 × A × B / (A + B), where A and B are the side totals."
                    ),
                    (
                        "Compare examples and reset",
                        "Fortuity samples just meet one filter at a time; Connectivity Potential samples show an isolated pair scoring 1 and two joined 100-link stars scoring 100, with 99 separate leaves per hub and no other connections. The line lengths are illustrative. Reset this mode restores only that section. View settings last for this application session; the guide's auto-show preference is saved independently."
                    )
                ],
                [
                    "Connectivity Potential ranks network opportunity. It does not include construction cost or newly served population; alternate links may already provide the same connection.",
                    "Display filters cannot recover links discarded during calculation. To retain weaker paths, lower Marginal (dB) in Settings → Fade Margin Settings, run Analysis → Recalculate → All Links, then lower the global and per-view display minima as needed. Marginal also affects coverage grading. Full formulas and limits are in the documentation."
                ]
            ),
            Self::Coverage if level.is_basic() => guide!(
                "Coverage Guide",
                "See where your sites can communicate with a radio on the map.",
                "docs/how-to/generate-and-export-coverage.md",
                [
                    (
                        "Select sites",
                        "Select enabled, visible radio sites in Network or on the map. RidgeCast updates coverage when the selection or coverage settings change."
                    ),
                    (
                        "Choose the direction",
                        "TX sends from the site to the test radio at each map cell. RX sends from the test radio to the site. Two-way requires both directions through the same site. Expand the Default or Custom test radio summary to check its settings."
                    ),
                    (
                        "Compare selected sites",
                        "Select two or more eligible sites to show Multi-site coverage. Color the map by strongest signal, which site serves each area best, or how many sites can serve it."
                    ),
                    (
                        "Choose the map detail and radius",
                        "Set Default evaluation radius around a site, then use Hex radius to choose a whole-number cell size within the displayed limits. Smaller cells show finer detail and take longer to calculate."
                    )
                ],
                [
                    "Check Results for progress and data gaps. Once RF coverage is ready, open Coverage map key to read the colors, evaluation rings, and link arrows."
                ]
            ),
            Self::Coverage => guide!(
                "Coverage Guide",
                "Ask where your selected sites can communicate with a hypothetical test radio.",
                "docs/how-to/generate-and-export-coverage.md",
                [
                    (
                        "Select sites and check the test radio",
                        "Select enabled, visible radio sites, or amateur-license locations. Edit test radio describes the hypothetical radio at each map cell, not another fixed network site."
                    ),
                    (
                        "Choose the direction",
                        "TX means site to test radio; RX means test radio to site. Two-way requires both directions from the same serving site, using the weaker directional margin."
                    ),
                    (
                        "Compare site coverage",
                        "Select two or more eligible sites to show Multi-site coverage. With one network radio selected and no amateur locations, enable Unique contribution of one site to see coverage only that radio provides."
                    ),
                    (
                        "Bound and run the calculation",
                        "Set the evaluation radius and use Hex radius to choose a whole-number cell size within the displayed limits. Check site overrides and the workload estimate. Calculation options sets the algorithm and the Radial Sweep angular step."
                    )
                ],
                [
                    "The range circle is the evaluation boundary, not a promise of reception. Missing data and model assumptions limit predictions; finer sampling is not field validation."
                ]
            ),
            Self::Layers if level.is_basic() => guide!(
                "Layers Guide",
                "Choose what you see on the map.",
                "docs/reference/map-views.md",
                [
                    (
                        "Choose a map background",
                        "Pick a Base Map for roads, topography, or aerial imagery. Use Terrain overlay to show elevation."
                    ),
                    (
                        "Make coverage easier to read",
                        "Use Patterns to distinguish coverage bands by their symbols. Adjust Opacity to see more of the background map. These controls change the appearance of coverage."
                    ),
                    (
                        "Keep map space available",
                        "Pin reserves space beside the map. Unpin floats the drawer, and Close hides it until you press Layers again."
                    )
                ],
                []
            ),
            Self::Layers => guide!(
                "Layers Guide",
                "Control map appearance and reach data-preparation tools.",
                "docs/reference/map-views.md",
                [
                    (
                        "Choose what to see",
                        "Choose a basemap and expand the relevant coverage, terrain, surface, land-cover, amateur or vector-overlay controls. Opacity and blending affect drawing, not the underlying RF calculation."
                    ),
                    (
                        "Separate data from display",
                        "Hiding a terrain or land-cover overlay does not disable its calculation inputs. Use Data preparation to open terrain settings, offline preparation and cache tools."
                    ),
                    (
                        "Keep map space available",
                        "Pin reserves space beside the map. Unpin floats the drawer; on narrow windows a pinned drawer floats temporarily. Close hides it until you press Layers again."
                    )
                ],
                [
                    "Map-provider tiles, elevation data, measured surfaces and categorical land cover are different datasets. Elevation sources can include trees or buildings."
                ]
            ),
            Self::Analysis => guide!(
                "Network Analysis Guide",
                "Explore connectivity, routing, failures and service using a captured network snapshot.",
                "docs/how-to/analyze-network-resilience.md",
                [
                    (
                        "Prepare the network",
                        "Calculate links and mark Backbone Hubs where appropriate. Select one node for a node-specific question or two for route questions, then choose an Analysis command."
                    ),
                    (
                        "Review assumptions before running",
                        "Check link policy, direction, route objective and authored inputs under Assumptions. PHY rates, success probabilities, channel labels and facility inventories are assumptions, not measured traffic."
                    ),
                    (
                        "Read freshness and warnings",
                        "Results retain their snapshot and assumptions. If the network changes, rerun before relying on them. Exported reports retain results beyond the currently displayed page."
                    )
                ],
                [
                    "Topology resilience, modeled population service and estimated throughput describe different things. None establishes field reliability or measured capacity."
                ]
            ),
            Self::Reports => guide!(
                "Reports Guide",
                "Compare the radios in a completed Coverage calculation.",
                "docs/how-to/create-coverage-reports.md",
                [
                    (
                        "Calculate coverage",
                        "Select the radios to compare and wait for Coverage to finish. For multiple radios, choose Two-way, or use Best serving site or Coverage redundancy with TX or RX. To evaluate every active site, first use Settings → Recalculate All Links & Coverage in Basic or Analysis → Recalculate → Coverage for All Active Radio Nodes in Advanced."
                    ),
                    (
                        "Rank the nodes",
                        "Generate report, then choose People covered or Area covered. The report ranks the radios evaluated in the completed run."
                    ),
                    (
                        "Customize and save",
                        "Open Customize headings to edit the report title and column names. Save HTML to open, share, or print the report in a browser."
                    ),
                ],
                [
                    "Each node gets full credit for shared cells. Partial population estimates use only available WorldPop samples. Generate again when more data loads."
                ]
            ),
            Self::PacketDelivery => guide!(
                "Packet Delivery Guide",
                "Estimate one-way end-to-end packet reception probability from any map origin across the network, to a point, or across a drawn circle.",
                "docs/how-to/analyze-packet-delivery.md",
                [
                    (
                        "Prepare links and roles first",
                        "Run Recalculate Links first so repeaters carry directed relay edges in Stage 2. Only enabled Repeater nodes forward packets onward; User nodes can originate or receive, never relay."
                    ),
                    (
                        "Pick an origin, target receiver, and scope",
                        "Choose a Map Point or Existing Node as Packet Origin. A map target uses the Coverage Test Radio or custom receiver settings. A single existing target uses that node's own radio. Press Esc while drawing a target circle to keep the previous circle."
                    ),
                    (
                        "Set the map cell size",
                        "Under Grid & Link Reliability Settings, choose a preset or type the requested cell radius. If a target circle needs larger cells, RidgeCast shows the size it will use."
                    ),
                    (
                        "Read overlays and circle averages",
                        "All three scopes count shared relay links once. Map and circle results combine final hops over exact or simulated relay outcomes. The circle mean includes unreached cells at 0%. A * marks simulated relay chances. Summary identifies sampled point and map results."
                    ),
                    (
                        "Study timed messages separately",
                        "In Experimental mode, choose Traffic Simulation to model timed messages, interference and replies across the radios in your open network."
                    )
                ],
                [
                    "Packet Delivery is strictly one-way (Origin -> Target) using its own settings under Grid & Link Reliability Settings.",
                    "The probability analysis excludes collisions, ACKs, duty limits and retries. Traffic Simulation, available in Experimental mode, estimates terrain paths and uses experimental receiver and forwarding models."
                ]
            ),
            Self::TrafficSimulation => guide!(
                "Traffic Simulation Guide",
                "Try traffic on the radios in your open network and watch a message move across the map.",
                "docs/how-to/analyze-packet-delivery.md",
                [
                    (
                        "Choose two radios",
                        "In Setup, choose From (A) and To (B) by name, or use Map beside either field. Press Esc to cancel picking. Try Burst of 3 to send three messages from A to B."
                    ),
                    (
                        "Choose how to run the study",
                        "Choose the firmware your radios use. Watch live shows one run on the map. Run trials checks delivery and collisions across the displayed number of seeds. Enable sender start jitter in Advanced timing and limits to vary when senders start."
                    ),
                    (
                        "Follow a collision from Results to the map",
                        "After Run trials, choose a receiver with collisions and pick Inspect collisions on a seed. The map shows the wanted signal in blue and the interferer in orange. Back to trials restores your selection. While watching live, click a recent event to hold it on the map."
                    ),
                    (
                        "Compare a network change",
                        "Choose Compare a change to keep a baseline. Change a relay under Radio assumptions and keep the message endpoints and timing. Run comparison to see the paired collision rates and which receivers changed most."
                    )
                ],
                [
                    "If paths lack terrain data, open Layers → Data preparation → Prepare Offline Area, cover the study area, then rerun. The Layers Drawer must be in Advanced mode."
                ]
            ),
            Self::WaevComparison => guide!(
                "Waev Comparison (experimental) Guide",
                "Compare observations from a Waev export with the current RidgeCast link calculation. This experimental feature is still being refined; review its results and proposed settings before changing your network.",
                "docs/how-to/compare-waev-observations.md",
                [
                    (
                        "Load a Waev export",
                        "Use Load Waev JSON… and choose a Waev RF dataset. Orange dots show its stations on the map; Fit Waev stations brings them into view. Select a station under Nodes and choose Show selected on map to find one. Review the prototype label, dates, and Dataset caveats."
                    ),
                    (
                        "Review or add stations",
                        "Choose Compare before adding stations. Bulk addition skips existing matches and holds stations within 100 m of an available node for review. Add an individual station if you know it is a separate radio. Review the repeater and radio defaults. Undo removes the added nodes as one edit."
                    ),
                    (
                        "Check station matches",
                        "Compare matches unique Waev IDs or public keys first. Under Nodes, review Close pairs and choose Accept close pairs to use them for this session. Each must be the other's nearest clear choice within 5 m by default. Undo last batch restores prior assignments. For competing radios, open Needs review and use Assign on a suggestion or under All enabled network nodes."
                    ),
                    (
                        "Compare links in the measured direction",
                        "Run Recalculate → All Links, then choose Compare again to see modeled signal and noise. Compare Waev RSSI with RidgeCast received signal level from sender to receiver. Equipment, modulation, bandwidth and radio settings can affect RSSI. Reported SNR and modeled margin use different noise references."
                    ),
                    (
                        "Compare receiver noise",
                        "Waev observer noise summarizes heartbeat measurements. The delta is observed minus modeled. The effective floor is the value RidgeCast used for the receiver. The export gives no receiver noise bandwidth for the measurement."
                    ),
                    (
                        "Read the comparison summaries",
                        "Links and Noise start with Only comparable enabled. Clear it on either tab to see every observation. Matched sample counts rows with both values. Median delta shows the middle signed difference. Mean absolute delta shows the average size of the difference. The summaries describe matched observations, drawn from received packets and observers that reported noise."
                    ),
                    (
                        "Set the solver ranges",
                        "Roofs and towers tests mounts up to 150 ft and refines nearby heights in 0.5 m steps. Use Custom range for your own height limits. Provisional roofs fix the height at eligible sites with sparse readings. Power and gain prefers 22–30 dBm and 5–8 dBi. Allow exceptions lets the solver consider lower settings and existing values. Fitted gain cannot be negative. Keep known settings fixed."
                    ),
                    (
                        "Run and interpret the search",
                        "After matching both ends, choose Solve network settings. Expand Excluded measured links to see why a direction was left out. Choose Prepare measured paths to download missing data. Validate on withheld paths reports prediction error and shows how consistently different groups of measured links support a proposed height."
                    ),
                    (
                        "Review and apply proposed settings",
                        "Check the height range, reference and peer count. A wide range means several heights give similar errors. Outgoing readings alone cannot separate power and gain. Choose sites under Node overrides. Pinning saves even matching inherited values. Fixed radio settings and receive-only TX power stay untouched. Apply as node overrides recalculates links. Edit → Undo reverses the edits together. Recalculate coverage separately."
                    )
                ],
                [
                    "Use the comparisons to investigate signal and noise independently. An RSSI difference alone cannot identify what caused it."
                ]
            ),
            Self::RepeaterChain => guide!(
                "Repeater Chain Guide",
                "Propose intermediate radio sites between two selected network nodes.",
                "docs/how-to/plan-a-repeater-chain.md",
                [
                    (
                        "Prepare endpoints and land cover",
                        "Select exactly two enabled radio nodes and load land cover for candidate placements. Missing or unknown candidate land cover is unavailable, not proof that a radio hop failed."
                    ),
                    (
                        "Constrain the search",
                        "Set Maximum hop, Minimum fade margin and allowed classes. Use supplied candidate sites for a bounded inventory instead of the generated corridor; exclusion polygons rule out intermediate placements."
                    ),
                    (
                        "Review before applying",
                        "Search and inspect the preview, coordinates and weaker directional margin for each hop. Apply repeater nodes adds the proposal as one undoable change; inspect the recalculated links afterward."
                    )
                ],
                [
                    "The search is bounded and cannot prove no other route exists. Allowed land cover does not establish ownership, access, power or construction feasibility."
                ]
            ),
            Self::HeightStudy => guide!(
                "Height Impact Guide",
                "Compare one transmitter's modeled coverage at different mounting heights.",
                "docs/how-to/generate-and-export-coverage.md",
                [
                    (
                        "Choose the transmitter",
                        "Select one eligible radio site and open Transmitter Height Impact. Heights are measured above that site's configured Ground or Surface reference."
                    ),
                    (
                        "Set the comparison",
                        "Type Lower height and Higher height in your display units. Animated GIF and Web page also use Height step. This study uses TX coverage to the current Test Node, with an optional two-way view in the web page."
                    ),
                    (
                        "Add trackers and links",
                        "Check Covered population or Link count to chart them beside covered area and include them in a saved GIF or web page. Show links draws this transmitter's links. Check Covered area in GIF mode to stamp it on frames."
                    ),
                    (
                        "Inspect gains and losses",
                        "Green cells gain coverage and red cells lose coverage at the higher height. Existing map coverage is preserved. GIF and web page output use the current map viewport. A web page is one file with a view for each height and one for the changes, outbound and optionally two-way; it can name the other radios."
                    )
                ],
                [
                    "Higher antennas do not guarantee uniformly better modeled coverage. This study does not automatically install a proposed mast height."
                ]
            ),
            Self::Performance => guide!(
                "Performance Guide",
                "Measure this computer to improve calculation and LiDAR preparation estimates.",
                "docs/how-to/benchmark-this-computer.md",
                [
                    (
                        "Finish competing calculations",
                        "Wait for network links, Coverage and Site Finder to finish. Use the progress shortcuts to inspect work that prevents starting a benchmark."
                    ),
                    (
                        "Run the benchmark",
                        "Press Start benchmark and allow about a minute. RidgeCast measures Coverage, Site Finder and LiDAR preparation using local test data. Supported GPU measurements run automatically when available."
                    ),
                    (
                        "Read the measured times",
                        "Lower times mean faster work on the test data. Successful measurements are saved for compatible hardware, build and workloads. Closing this window leaves the test running. Cancel benchmark keeps the previous calibration."
                    )
                ],
                [
                    "Synthetic measurements estimate computation time, not RF accuracy. Normal full Coverage uses CPU; single-device Site Finder rates do not qualify Fast's mixed CPU/GPU workload."
                ]
            ),
            Self::TileManager => guide!(
                "Tile Manager Guide",
                "Inspect and prune cached geospatial tiles on the map.",
                "docs/how-to/work-offline-and-manage-caches.md",
                [
                    (
                        "Show the relevant source",
                        "Source footprints overlap. Hide unrelated layers before selecting tiles so you know which dataset a boundary represents."
                    ),
                    (
                        "Select and inspect",
                        "Use map clicks or the tile lasso to select footprints, then inspect the selected tiles and cache sizes. Ordinary node selection and dragging are suspended in this mode."
                    ),
                    (
                        "Delete deliberately and exit",
                        "Review the deletion confirmation before removing cached files. Close Tile Manager or exit its mode to restore normal map interaction."
                    )
                ],
                [
                    "Deleting downloaded cache data can require downloading it again; it can make an offline area incomplete."
                ]
            ),
            Self::Terrain => guide!(
                "Terrain and Geodata Guide",
                "Choose terrain, surface and propagation inputs independently of map appearance.",
                "docs/reference/propagation-settings.md",
                [
                    (
                        "Check terrain sources",
                        "Check which terrain datasets are enabled and their resolution. Source availability affects the elevations used by calculations. Propagation-model choices live in Application Preferences; review the model's limitations there."
                    ),
                    (
                        "Prepare the data",
                        "Choose the LiDAR scopes for measured surfaces. Pick a cell size or type a custom one, then check the estimated storage. For modeled obstruction heights, enable GEDTM30 and GLO-30, then turn on Modeled clutter fallback."
                    ),
                    (
                        "Recalculate after input changes",
                        "Review the resulting link and coverage calculations. An overlay's visibility does not determine whether its source contributes to RF modeling."
                    )
                ],
                [
                    "The modeled fallback estimates obstruction heights from two roughly 30 m grids. For class-based signal loss, also turn on Enable Land Cover in Propagation in Land Cover Settings."
                ]
            ),
            Self::LandCover => guide!(
                "Land Cover Guide",
                "Control how categorical land cover contributes clutter assumptions to radio paths.",
                "docs/concepts/clutter-and-lidar.md",
                [
                    (
                        "Check the source and categories",
                        "Land-cover classes group areas by type, such as forest or crops. Valid US NLCD takes priority, then registered crops and automatic fallback sources. Prepare data for the area before interpreting unknown pixels."
                    ),
                    (
                        "Review clutter assumptions",
                        "Use ESA WorldCover to see the source classes and their mapped height and density settings. Both views edit shared categories. Use All modeling categories to see the rest of the list."
                    ),
                    (
                        "Validate sensitive paths",
                        "Compare important paths with measured surfaces where available and check installation conditions. Registered categorical crops supplement valid NLCD categories rather than replacing them."
                    )
                ],
                [
                    "Categorical clutter is an approximation. Unknown classes do not establish clear ground, and class colors do not indicate measurement confidence."
                ]
            ),
            Self::LocalData => guide!(
                "Local Sources Guide",
                "Register bounded local elevation surveys and categorical land-cover crops.",
                "docs/how-to/register-local-raster-sources.md",
                [
                    (
                        "Choose the right source kind",
                        "A DEM supplies elevations for the terrain profile; choose a bare-earth source when that is needed. A matched DSM/DTM pair supplies measured obstruction heights. WorldCover and CLCplus crops supply categorical classes, not elevation."
                    ),
                    (
                        "Check the file requirements",
                        "Use north-up WGS84 PixelIsArea GeoTIFFs within the displayed size limits. Elevations must be metres. Check vertical datum and provenance; paired DSM/DTM files must align."
                    ),
                    (
                        "Register and inspect",
                        "RidgeCast validates and retains a content copy. Enable the source, check its extent and assumptions, then recalculate affected paths. Project bundles can share registered content within bundle limits."
                    )
                ],
                [
                    "NoData remains unknown. RGB images are not categorical inputs. Reproject CLCplus to WGS84 externally with nearest-neighbor sampling to preserve category codes."
                ]
            ),
            Self::Amateur => guide!(
                "Amateur Licenses Guide",
                "Explore FCC license locations as hypothetical planning candidates.",
                "docs/how-to/use-fcc-amateur-data.md",
                [
                    (
                        "Load and filter the overlay",
                        "Enable the overlay and check catalog freshness. Zoom in and select Find hams in current view, or enable automatic geocoding. Locations are cached locally as the visible map and its surroundings resolve."
                    ),
                    (
                        "Handle shared locations",
                        "A marker can contain several licenses. Inspect its list and select the intended license or location before calculating links or coverage."
                    ),
                    (
                        "Check the hypothetical radio",
                        "Review the amateur radio profile and direction before calculations. Results use assumed equipment at the geocoded position, not a surveyed installation."
                    )
                ],
                [
                    "FCC mailing addresses are not verified transmitter sites. Neither a license nor predicted coverage establishes equipment, availability or consent to contact."
                ]
            ),
            Self::NodeSources => guide!(
                "Node Sources Guide",
                "Import node lists from configured sources and review the resulting network changes.",
                "docs/reference/import-formats.md",
                [
                    (
                        "Configure a trusted source",
                        "Review the source address and import options before fetching. Imported locations and radio settings are authored inputs, not independently verified measurements."
                    ),
                    (
                        "Fetch and inspect the outcome",
                        "Watch import progress and read warnings or conflicts. Check coordinates, roles and profile assignments in the resulting nodes."
                    ),
                    (
                        "Validate the network",
                        "Calculate links and coverage using your terrain and intended equipment. Save the network after reviewing the imported changes."
                    )
                ],
                [
                    "Do not publish private source URLs or imported personal information in shared maps and screenshots."
                ]
            ),
            Self::OfflineArea => guide!(
                "Offline Area Guide",
                "Prepare a bounded area for work without provider access.",
                "docs/how-to/work-offline-and-manage-caches.md",
                [
                    (
                        "Choose geographic bounds",
                        "Use Visible Map copies the current extent into editable west, east, south and north coordinates. This tool checks terrain and land-cover files for those bounds. Large areas can require substantial downloads and storage."
                    ),
                    (
                        "Check availability first",
                        "Check Availability counts missing terrain and land-cover files without downloading. Split the area if counts are capped. File presence alone does not validate sampled data or NoData coverage."
                    ),
                    (
                        "Sample four layers",
                        "Check two diagonal paths from disk for terrain, land cover, LiDAR and population. Country boxes can overlap. An unavailable sample leaves population unknown. Cancel sampling stops only this check."
                    ),
                    (
                        "Prepare and recheck",
                        "Use Download Missing Tiles while online, monitor Downloads, and check again after completion. Use Offline task readiness to validate the data samples needed by a particular calculation."
                    )
                ],
                [
                    "A downloaded basemap does not supply terrain or land cover. Data availability does not establish RF accuracy or calculation-cache reuse."
                ]
            ),
            Self::Readiness => guide!(
                "Offline Readiness Guide",
                "Check whether local data can support a specific bounded planning task.",
                "docs/how-to/work-offline-and-manage-caches.md",
                [
                    (
                        "Choose the actual task",
                        "Set the task and bounds or selected sites before checking. The report covers that bounded request, not every possible calculation."
                    ),
                    (
                        "Read missing requirements",
                        "Check task from disk looks for usable local data without contacting providers. Read any missing-data notes. For links and coverage, the Modeled clutter fallback row checks paired ground and surface inputs when the estimate is enabled."
                    ),
                    (
                        "Prepare then check again",
                        "Preparation downloads missing requirements and rechecks the cache. Water exclusion checks detail tiles across the search footprint. Select basemap zooms to check exact cached tiles. Topographic can prepare requests of up to 16 tiles."
                    )
                ],
                [
                    "Readiness describes data availability. It does not prove model validity, field performance or that a prior calculation will be reused."
                ]
            ),
            Self::Downloads => guide!(
                "Downloads Guide",
                "Monitor provider work and understand what is ready for offline use.",
                "docs/how-to/work-offline-and-manage-caches.md",
                [
                    (
                        "Read status and source",
                        "Inspect active and failed work by dataset. Expand Source results for this session's successful transfers, missing data, errors and retry waits by endpoint."
                    ),
                    (
                        "Inspect failures",
                        "Read the reported error before retrying from the original tool. At a location with missing data, right-click the map and choose Details at Point → Troubleshoot data to inspect the cache."
                    ),
                    (
                        "Confirm readiness",
                        "After downloads finish, rerun the area's availability check or the relevant calculation. A completed transfer alone does not establish that every required sample exists."
                    )
                ],
                [
                    "Work offline prevents new data requests and uses the data already cached. Prepare the data your next task needs while online."
                ]
            ),
            Self::CoverageExport => guide!(
                "Coverage Image Export Guide",
                "Create a shareable image of a coverage result.",
                "docs/how-to/generate-and-export-coverage.md",
                [
                    (
                        "Choose the image area",
                        "Fit Coverage crops the image around the calculated coverage, including offscreen cells. Choose Current Map to frame the export by panning and zooming."
                    ),
                    (
                        "Set presentation and resolution",
                        "Review resolution, legend and label options. Higher resolution increases memory and rendering cost; inspect the estimate and any data warnings."
                    ),
                    (
                        "Export and review",
                        "Export to a file or copy to the clipboard, wait for completion, then inspect the image and its attribution. Cancel export stops the active job."
                    )
                ],
                [
                    "An image is a presentation of the model. Use Export GIS Data when you need georeferenced data for analysis."
                ]
            ),
            Self::GisExport => guide!(
                "GIS Export Guide",
                "Export planning data for another GIS application.",
                "docs/how-to/import-overlays-and-export-gis.md",
                [
                    (
                        "Choose data and format",
                        "Select the offered network or coverage dataset and output format. Calculate coverage first if exporting a coverage result."
                    ),
                    (
                        "Check scope and fields",
                        "Review bounds, resolution and the meaning of exported values. Network geometry, modeled margins and rendered image colors serve different purposes."
                    ),
                    (
                        "Validate in the receiving GIS",
                        "Export, then check geographic alignment, units, NoData handling and attribution in your GIS before combining the data with other layers."
                    )
                ],
                [
                    "Exporting does not improve prediction accuracy. Keep source provenance and model assumptions with shared results."
                ]
            ),
            Self::Systems => guide!(
                "Radio Systems Guide",
                "Maintain reusable equipment profiles inherited by network sites.",
                "docs/reference/nodes-and-systems.md",
                [
                    (
                        "Choose or create a profile",
                        "Expand a profile to inspect its power, receiver and antenna settings. Add New System creates another editable profile; starter profiles are editable too."
                    ),
                    (
                        "Understand inheritance",
                        "Editing a profile changes sites that inherit its values. A site's individual Override settings take priority; inspect the Node Editor if one site behaves differently."
                    ),
                    (
                        "Check receiver and height assumptions",
                        "In Advanced, review receive sensitivity and system losses as well as power and gain. Receiver bandwidth and noise figure also affect noise calculations; inspect the resolved values in Link Profile → Inputs in Advanced. Ground measures height above the selected terrain elevation; Surface measures above the modeled roof or canopy."
                    )
                ],
                [
                    "Set the shared frequency under Settings → Network Frequency. Enter it in MHz, for example 910.525. The dialog shows the range of the selected propagation model."
                ]
            ),
            Self::Preferences => guide!(
                "Preferences Guide",
                "Adjust application behavior and presentation for your workflow.",
                "docs/reference/controls-and-shortcuts.md",
                [
                    (
                        "Find the relevant group",
                        "Review the preference groups and control tooltips. Display choices and application behavior are separate from a site's equipment overrides."
                    ),
                    (
                        "Check units and labels",
                        "Use the displayed units when entering values. Shortname choices affect compact labels; retain descriptive site names for identifying installations."
                    ),
                    (
                        "Watch save feedback",
                        "Settings are saved in the background. If a save fails, read Settings were not saved and use its recovery actions before assuming the choice will survive a restart."
                    )
                ],
                []
            ),
            Self::FadeMargin => guide!(
                "Fade Margin Guide",
                "Choose which links are visible and how modeled coverage margins appear.",
                "docs/reference/coverage-modes.md",
                [
                    (
                        "Set the visible-link cutoff",
                        "Drag Visible Link Threshold to see which links meet the cutoff. The same cutoff applies to Viable Links."
                    ),
                    (
                        "Set coverage color bands",
                        "Type the Good, Fair, and Marginal cutoffs in dB. The color scale shows each grade's span. Equal cutoffs collapse a band. Smooth coverage colors blends between the grade colors."
                    ),
                    (
                        "Check serving-site eligibility",
                        "Best Unit Threshold is the minimum margin for a site to compete in Best serving site mode. It is separate from the visible-link cutoff."
                    )
                ],
                [
                    "More modeled margin means more headroom, not a guarantee of service. Changing display thresholds does not change transmitter power."
                ]
            ),
            Self::Noise => guide!(
                "Ambient Noise Guide",
                "Review the receiver noise assumptions used to interpret link and coverage margins.",
                "docs/concepts/link-budget-and-noise.md",
                [
                    (
                        "Choose the noise model",
                        "Review the network ambient-noise settings and any site-specific receiver choices. The effective receiver reference depends on radio bandwidth and receiver characteristics as well as external noise."
                    ),
                    (
                        "Use measurements with context",
                        "Where using measured floors, match frequency, bandwidth and location to the receiver conditions. A measurement from another setup is not automatically comparable."
                    ),
                    (
                        "Inspect both directions",
                        "Each receiver can have a different effective noise floor. After changing assumptions, inspect the directional budget in Link Profile and recalculate coverage as needed."
                    )
                ],
                [
                    "Received power, signal-to-noise margin and receiver sensitivity are different quantities. A synthetic environmental estimate is not a local spectrum measurement."
                ]
            ),
            Self::BulkAdd => guide!(
                "Bulk Add Guide",
                "Turn pasted coordinates or structured text into reviewed network sites.",
                "docs/reference/import-formats.md",
                [
                    (
                        "Choose how to import",
                        "Choose Table Columns for pasted spreadsheets or delimited tables, Tag Pattern for $tag templates, or Regex for regular expressions with named (?<lat>...) or positional capture groups. Large pastes switch to a read-only preview while still parsing every line."
                    ),
                    (
                        "Review the preview",
                        "Paste data, wait for parsing and inspect matched names, coordinates, settings, and attributes inside the collapsible Preview section. Check any skipped-row reasons and coordinate order before adding the nodes."
                    ),
                    (
                        "Refresh an inventory",
                        "Map Inventory source and External ID in Table Columns. Review changes by exact key. Use Legacy node ID once to link an unbound site. Leave a name or attribute blank to keep it, or enter [clear] to remove it. Missing sites stay in your project."
                    ),
                    (
                        "Add and inspect sites",
                        "Create nodes only after reviewing the preview. Newly added sites are selected and framed on the map; check equipment and roles before calculating links."
                    )
                ],
                [
                    "Parsing validates syntax and coordinate ranges, not the existence or suitability of a radio installation."
                ]
            ),
            Self::Ruler => guide!(
                "Ruler Profile Guide",
                "Inspect ground elevation along a measured multi-point route.",
                "docs/how-to/navigate-and-edit-on-the-map.md",
                [
                    (
                        "Build the route on the map",
                        "Right-click empty space and choose Start Ruler Here. Click empty space to extend the ruler or click a ruler section to insert a point. Drag an anchor to move it or click it to delete it."
                    ),
                    (
                        "Inspect the terrain",
                        "Each ruler section shows its distance on the map. With at least two points, Show Ruler Profile opens the route's terrain cross-section. Read distances and elevations in your configured display units."
                    ),
                    (
                        "Reset when finished",
                        "Clear Ruler removes the points and closes the profile. Use Link Profile instead when comparing radios, Fresnel clearance or directional link budgets."
                    )
                ],
                [
                    "The ruler measures a route and its terrain; it does not calculate a multi-hop radio network."
                ]
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::test_frame::RunTestFrame;

    fn owner(kind: ToolGuide, clicked: bool) -> Registration {
        Registration {
            kind,
            spec: kind.spec(InterfaceLevel::Advanced),
            window_id: None,
            rect: egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(400., 500.)),
            opener: clicked.then_some(egui::Id::new("opener")),
            toggle_on_click: false,
        }
    }

    #[test]
    fn tools_are_opt_in_and_close_with_their_own_owner() {
        let mut guides = ToolGuides::default();
        let preferences = BTreeMap::new();
        guides.sync(&[owner(ToolGuide::Coverage, false)], &preferences);
        assert!(!guides.guides[&ToolGuide::Coverage].is_open());
        guides.sync(
            &[
                owner(ToolGuide::Coverage, true),
                owner(ToolGuide::Layers, true),
            ],
            &preferences,
        );
        assert!(guides.guides[&ToolGuide::Coverage].is_open());
        assert!(guides.guides[&ToolGuide::Layers].is_open());
        guides.sync(&[owner(ToolGuide::Layers, false)], &preferences);
        assert!(!guides.guides[&ToolGuide::Coverage].is_open());
        assert!(guides.guides[&ToolGuide::Layers].is_open());
        guides.sync(&[owner(ToolGuide::Coverage, false)], &preferences);
        assert!(!guides.guides[&ToolGuide::Coverage].is_open());
    }

    #[test]
    fn waev_guide_uses_the_companion_lifecycle_and_solver_documentation() {
        let mut guides = ToolGuides::default();
        let preferences = BTreeMap::new();
        let spec = ToolGuide::WaevComparison.spec(InterfaceLevel::Advanced);
        assert_eq!(
            spec.documentation_route,
            "docs/how-to/compare-waev-observations.md"
        );
        assert!(
            spec.steps
                .iter()
                .any(|step| step.detail.contains("Solve network settings"))
        );
        guides.sync(&[owner(ToolGuide::WaevComparison, true)], &preferences);
        assert!(guides.guides[&ToolGuide::WaevComparison].is_open());
        guides.sync(&[], &preferences);
        assert!(!guides.guides[&ToolGuide::WaevComparison].is_open());
    }

    #[test]
    fn coverage_guide_toggle_survives_idle_frames_with_auto_show_enabled() {
        let mut guides = ToolGuides::default();
        let preferences = BTreeMap::from([("Coverage Guide".to_owned(), true)]);
        let mut clicked = owner(ToolGuide::Coverage, true);
        clicked.toggle_on_click = true;
        guides.sync(&[owner(ToolGuide::Coverage, false)], &preferences);
        assert!(guides.guides[&ToolGuide::Coverage].is_open());
        guides.sync(std::slice::from_ref(&clicked), &preferences);
        assert!(!guides.guides[&ToolGuide::Coverage].is_open());
        guides.sync(&[owner(ToolGuide::Coverage, false)], &preferences);
        assert!(!guides.guides[&ToolGuide::Coverage].is_open());
        guides.sync(&[clicked], &preferences);
        assert!(guides.guides[&ToolGuide::Coverage].is_open());
        assert_eq!(preferences.get("Coverage Guide"), Some(&true));
    }

    #[test]
    fn auto_show_preferences_are_independent_and_survive_serialization() {
        let preferences = BTreeMap::from([("Link View Settings Guide".to_owned(), true)]);
        let preferences =
            serde_json::from_str(&serde_json::to_string(&preferences).unwrap()).unwrap();
        let mut guides = ToolGuides::default();
        guides.sync(
            &[
                owner(ToolGuide::LinkViewSettings, false),
                owner(ToolGuide::Coverage, false),
            ],
            &preferences,
        );
        assert!(guides.guides[&ToolGuide::LinkViewSettings].is_open());
        assert!(!guides.guides[&ToolGuide::Coverage].is_open());
        guides.sync(&[], &preferences);
        assert!(!guides.guides[&ToolGuide::LinkViewSettings].is_open());
        guides.sync(&[owner(ToolGuide::LinkViewSettings, false)], &preferences);
        assert!(guides.guides[&ToolGuide::LinkViewSettings].is_open());
    }

    #[test]
    fn rendered_owner_registration_is_consumed_and_does_not_survive_an_aborted_frame() {
        let ctx = egui::Context::default();
        let mut guides = ToolGuides::default();
        let mut preferences = BTreeMap::from([("Radio Systems Guide".to_owned(), true)]);
        let frame = |guides: &mut ToolGuides,
                     preferences: &mut BTreeMap<String, bool>,
                     owner_visible: bool,
                     render_guides: bool| {
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(1000., 700.),
                    )),
                    ..Default::default()
                },
                |ui| {
                    begin_frame(ui.ctx());
                    if owner_visible {
                        egui::Window::new("Systems test owner").show(ui.ctx(), |ui| {
                            button(ui, ToolGuide::Systems);
                        });
                    }
                    if render_guides {
                        assert!(!guides.show(ui.ctx(), preferences));
                    }
                },
            );
            output.textures_delta.clear();
        };
        frame(&mut guides, &mut preferences, true, true);
        assert!(guides.guides[&ToolGuide::Systems].is_open());
        assert!(ctx.data(|data| {
            data.get_temp::<Vec<Registration>>(registration_id())
                .unwrap()
                .is_empty()
        }));
        // A shutdown/modal path can stop drawing after the owner's button but before help.
        frame(&mut guides, &mut preferences, true, false);
        frame(&mut guides, &mut preferences, false, true);
        assert!(!guides.guides[&ToolGuide::Systems].is_open());
    }

    #[test]
    fn panel_help_uses_the_panel_bounds_instead_of_the_background_layer() {
        let ctx = egui::Context::default();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1440., 900.));
        let mut guides = ToolGuides::default();
        let mut preferences = BTreeMap::from([("Coverage Guide".to_owned(), true)]);
        let mut owner = egui::Rect::NOTHING;
        for _ in 0..8 {
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ui| {
                    begin_frame(ui.ctx());
                    // Desktop panels share their layer with the full-window background.
                    egui::Panel::right("test-coverage-panel")
                        .default_size(340.)
                        .show(ui, |ui| {
                            owner = ui.max_rect().intersect(ui.clip_rect());
                            panel_button(ui, ToolGuide::Coverage);
                        });
                    guides.show(ui.ctx(), &mut preferences);
                },
            );
            output.textures_delta.clear();
        }
        let id = egui::Id::new(("companion_guide", "tool", "Coverage Guide"));
        let help = ctx.memory(|memory| memory.area_rect(id)).unwrap();
        assert!(screen.contains_rect(help), "{help:?}");
        assert!(
            !help.intersects(owner),
            "{help:?} must sit beside {owner:?}"
        );
        assert!(
            help.height() >= 400.,
            "{help:?} must have room for workflow help"
        );
    }

    #[test]
    fn open_coverage_guide_tracks_its_owner_level() {
        let ctx = egui::Context::default();
        let mut guides = ToolGuides::default();
        let mut preferences = BTreeMap::from([("Coverage Guide".to_owned(), true)]);
        let mut render = |level| {
            let mut labels = Vec::new();
            for _ in 0..4 {
                let output = ctx.run_test_frame(
                    egui::RawInput {
                        screen_rect: Some(egui::Rect::from_min_size(
                            egui::Pos2::ZERO,
                            egui::vec2(1440., 900.),
                        )),
                        ..Default::default()
                    },
                    |ui| {
                        begin_frame(ui.ctx());
                        egui::Panel::right("coverage-guide-owner").show(ui, |ui| {
                            crate::app::ui::interface_level::with_level(level, || {
                                panel_toggle_button(ui, ToolGuide::Coverage);
                            });
                        });
                        guides.show(ui.ctx(), &mut preferences);
                    },
                );
                labels = output
                    .shapes
                    .into_iter()
                    .filter_map(|clipped| match clipped.shape {
                        egui::Shape::Text(text) => Some(text.galley.text().to_owned()),
                        _ => None,
                    })
                    .collect();
            }
            labels
        };

        for level in [
            InterfaceLevel::Advanced,
            InterfaceLevel::Basic,
            InterfaceLevel::Advanced,
        ] {
            let labels = render(level);
            assert!(labels.iter().any(|text| text == "Coverage Guide"));
            assert!(
                labels
                    .iter()
                    .any(|text| text.contains("Multi-site coverage"))
            );
            for advanced_control in [
                "Edit test radio",
                "Unique contribution of one site",
                "Calculation options",
            ] {
                assert_eq!(
                    labels.iter().any(|text| text.contains(advanced_control)),
                    level.is_advanced(),
                    "{level:?} guide reference to {advanced_control}"
                );
            }
        }
    }
}
