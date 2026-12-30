use crate::app::ui::companion_guide::{CompanionGuideSpec, CompanionGuideStep};
pub(crate) const LINK_PROFILE_GUIDE: CompanionGuideSpec = CompanionGuideSpec {
    title: "Link Profile Guide",
    purpose: "Inspect the path between two sites, understand what limits it, and compare antenna heights before changing your network.",
    steps: &[
        CompanionGuideStep {
            title: "Check the endpoints and radios.",
            detail: "Cyan A and magenta B cards identify the sites and show each mounting-height reference. Distance and frequency appear above them. Hover a card for mounting height, ground elevation, and antenna elevation in both units. Advanced also shows surface elevation and lists the retained radios under Inputs.",
        },
        CompanionGuideStep {
            title: "Read path clearance and the plot key.",
            detail: "Line of sight joins the antennas. The 60% Fresnel boundary marks the clearance target; surface above it misses the target. The key below the chart names the visible marks. Open Legend & layers for the layer checkboxes. The surface is neutral by default; Land-cover colors adds a class key. Colors identify classes, not measurement confidence.",
        },
        CompanionGuideStep {
            title: "Check the data used.",
            detail: "The selected elevation data and obstacle surfaces can come from different sources; some elevation sources include trees or buildings. Missing LiDAR surface observations use land-cover clutter estimates. In Advanced, open Inputs to inspect retained sources and sample availability. Use Refresh profile to include newly available data.",
        },
        CompanionGuideStep {
            title: "Compare both directions.",
            detail: "The summary cards show predicted margin for A → B and B → A; hover a card for received level and receiver reference, or use the A → B and B → A buttons in Path → Radio budget (and Budget breakdown) to inspect the full link budget. Radios, alignment and receiver noise can make one direction weaker. Unknown means a required input is unavailable. Margin and path clearance answer different questions; check both.",
        },
        CompanionGuideStep {
            title: "Compare antenna heights.",
            detail: "Open Heights, choose which sites may change, select a clearance or forward-margin goal, and set the maximum mounting height. Review the proposed heights, their references, search step and preview before choosing Apply heights to network. This changes the nodes and can be undone.",
        },
        CompanionGuideStep {
            title: "Inspect details and validate.",
            detail: "In Path, Go to minimum ratio can select a different location from the limiting-obstruction diamond. Expand Select exact sample for a numeric sample control. Locate Sample in 3D centers that point on the map. Confirm important paths with installation details and field measurements.",
        },
    ],
    caveats: &[
        "A positive modeled margin or clear Fresnel zone does not guarantee a working field link.",
        "Estimated clutter and incomplete surface data can miss local obstacles. The geometry uses RidgeCast's effective-Earth assumption, rather than every possible atmospheric condition.",
    ],
    documentation_label: "Evaluate a radio link",
    documentation_route: "docs/how-to/evaluate-a-radio-link.md",
    auto_show_label: "Show guide when Link Profile opens",
};
