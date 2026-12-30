//! Link Profile presentation over immutable worker results.
pub(crate) mod annotations;
#[cfg(test)]
mod capture;
pub(crate) mod guide;
pub(crate) mod heights;
pub(crate) mod inputs;
mod interference;
pub(crate) mod legend;
pub(crate) mod plot;
#[cfg(test)]
pub(crate) mod tests;
pub(crate) mod weather;
mod window;
use super::companion_guide::CompanionGuide;
use egui::Color32;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ProfileLayer {
    Terrain,
    Surface,
    Los,
    Fresnel100,
    Fresnel60,
    Beams,
    SeaLevel,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ProfileMark {
    Terrain,
    Los,
    Fresnel100,
    Fresnel60,
    BeamA,
    BeamB,
    SeaLevel,
    EndpointA,
    EndpointB,
    Proposal,
    SelectedPoint,
    LimitingObstruction,
}
pub(crate) struct ProfileLayers {
    pub terrain: bool,
    pub surface: bool,
    pub los: bool,
    pub fresnel100: bool,
    pub fresnel60: bool,
    pub beams: bool,
    pub sea_level: bool,
}
impl Default for ProfileLayers {
    fn default() -> Self {
        Self {
            terrain: true,
            surface: true,
            los: true,
            fresnel100: false,
            fresnel60: true,
            beams: false,
            sea_level: false,
        }
    }
}
impl ProfileLayers {
    pub fn get(&self, layer: ProfileLayer) -> bool {
        match layer {
            ProfileLayer::Terrain => self.terrain,
            ProfileLayer::Surface => self.surface,
            ProfileLayer::Los => self.los,
            ProfileLayer::Fresnel100 => self.fresnel100,
            ProfileLayer::Fresnel60 => self.fresnel60,
            ProfileLayer::Beams => self.beams,
            ProfileLayer::SeaLevel => self.sea_level,
        }
    }
    pub fn set(&mut self, layer: ProfileLayer, enabled: bool) {
        *match layer {
            ProfileLayer::Terrain => &mut self.terrain,
            ProfileLayer::Surface => &mut self.surface,
            ProfileLayer::Los => &mut self.los,
            ProfileLayer::Fresnel100 => &mut self.fresnel100,
            ProfileLayer::Fresnel60 => &mut self.fresnel60,
            ProfileLayer::Beams => &mut self.beams,
            ProfileLayer::SeaLevel => &mut self.sea_level,
        } = enabled;
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ProfileSymbol {
    None,
    Circle,
    Diamond,
    Triangle,
}
pub(crate) struct ProfileStyle {
    pub color: Color32,
    pub width: f32,
    pub dashed: bool,
    pub symbol: ProfileSymbol,
}
pub(crate) const fn mark_style(mark: ProfileMark) -> ProfileStyle {
    let color = match mark {
        ProfileMark::Terrain => Color32::from_rgb(166, 124, 82),
        ProfileMark::Los => Color32::from_rgb(225, 229, 235),
        ProfileMark::Fresnel100 => Color32::from_rgb(225, 199, 90),
        ProfileMark::Fresnel60 => Color32::from_rgb(244, 153, 66),
        ProfileMark::BeamA | ProfileMark::EndpointA => Color32::from_rgb(80, 200, 255),
        ProfileMark::BeamB | ProfileMark::EndpointB => Color32::from_rgb(230, 120, 255),
        ProfileMark::SeaLevel => Color32::from_rgb(120, 155, 190),
        ProfileMark::Proposal => Color32::from_rgb(130, 183, 255),
        ProfileMark::SelectedPoint => Color32::WHITE,
        ProfileMark::LimitingObstruction => Color32::from_rgb(244, 153, 66),
    };
    ProfileStyle {
        color,
        width: if matches!(mark, ProfileMark::SeaLevel) {
            1.0
        } else {
            1.5
        },
        dashed: matches!(mark, ProfileMark::Fresnel60 | ProfileMark::Proposal),
        symbol: match mark {
            ProfileMark::EndpointA | ProfileMark::EndpointB => ProfileSymbol::Triangle,
            ProfileMark::SelectedPoint => ProfileSymbol::Circle,
            ProfileMark::LimitingObstruction => ProfileSymbol::Diamond,
            _ => ProfileSymbol::None,
        },
    }
}
pub(crate) struct SurfaceLegendEntry {
    pub class: u8,
    pub label: String,
    pub color: Color32,
}
pub(crate) struct ProfileLegendInput<'a> {
    pub endpoint_names: [&'a str; 2],
    pub surface_classes: &'a [SurfaceLegendEntry],
    pub beams_available: [bool; 2],
    pub has_proposal: bool,
    pub has_selected_point: bool,
    pub has_limiting_obstruction: bool,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum InspectorTab {
    Path,
    Heights,
    Inputs,
}
pub(crate) struct ProfileUiState {
    pub layers: ProfileLayers,
    pub legend_open: bool,
    pub landcover_colors: bool,
    pub tab: InspectorTab,
    pub inspector_open: bool,
    pub inspector_width: f32,
    pub selected_sample: Option<usize>,
    pub budget_direction: usize,
    pub weather: weather::Study,
    interference: interference::Study,
    pub guide: CompanionGuide,
    pub flatten: bool,
    pub true_scale: bool,
    pub fit_requested: bool,
    pub focus_sample: bool,
    pub preview: bool,
}
impl Default for ProfileUiState {
    fn default() -> Self {
        Self {
            layers: Default::default(),
            legend_open: false,
            landcover_colors: false,
            tab: InspectorTab::Path,
            inspector_open: true,
            inspector_width: 320.,
            selected_sample: None,
            budget_direction: 0,
            weather: Default::default(),
            interference: Default::default(),
            guide: CompanionGuide::new("link-profile-workbench", "link-profile-guide"),
            flatten: false,
            true_scale: false,
            fit_requested: false,
            focus_sample: false,
            preview: true,
        }
    }
}
