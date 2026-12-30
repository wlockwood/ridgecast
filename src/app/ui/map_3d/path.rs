use std::sync::Arc;

use egui::{Color32, Pos2, Stroke, Vec2};

use crate::app::{RidgeCastApp, link_profile_jobs::HeightProposal, units::UnitSystem};
use crate::engine::terrain::{GeoPoint, profile_point};
use crate::link_profile::{ProfileGeometry, ProfileSample, ProfileSnapshot};
use crate::map::scene_3d::{
    camera::{SceneFrame, geo_to_world},
    network::StrokeGeometry,
    render::SceneMesh,
    rf::ProfilePath,
};

const PROFILE_RAY: Color32 = Color32::from_rgb(34, 204, 238);
const PROPOSED_RAY: Color32 = Color32::from_rgb(231, 119, 248);
const LIMIT_MARKER: Color32 = Color32::from_rgb(255, 194, 60);
const CHORD: Color32 = Color32::from_rgb(252, 244, 206);
const FRESNEL: Color32 = Color32::from_rgb(65, 232, 166);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Display {
    Off,
    Chord,
    #[default]
    Ray,
    Fresnel,
}

impl Display {
    fn label(self) -> &'static str {
        match self {
            Self::Off => "Path off",
            Self::Chord => "Chord",
            Self::Ray => "RF ray",
            Self::Fresnel => "Ray + F1",
        }
    }
    fn hint(self) -> &'static str {
        match self {
            Self::Off => {
                "Hide the inspected path and diamond. Ordinary network links remain visible."
            }
            Self::Chord => {
                "Draw a straight line between antennas in space. It has no refraction correction."
            }
            Self::Ray => {
                "Show the cyan ray used for clearance in the accepted Link Profile. It includes the effective Earth radius correction."
            }
            Self::Fresnel => {
                "Surround the ray with the full first Fresnel zone in green. The profile separately measures clearance at 60% of this radius."
            }
        }
    }
    pub(super) fn select(&mut self, ui: &mut egui::Ui, path: Option<&InspectedPath>) {
        let disabled =
            "Open a directed Link Profile and wait for its calculation to choose a 3D path.";
        ui.add_enabled_ui(path.is_some(), |ui| {
            egui::ComboBox::from_id_salt("profile_geometry_3d")
                .width(100.)
                .selected_text(self.label())
                .show_ui(ui, |ui| {
                    for mode in [Self::Off, Self::Chord, Self::Ray, Self::Fresnel] {
                        ui.selectable_value(self, mode, mode.label())
                            .on_hover_text(mode.hint());
                    }
                })
                .response
                .on_hover_text(self.hint())
                .on_disabled_hover_text(disabled);
        })
        .response
        .on_disabled_hover_text(disabled);
        if *self != Self::Off
            && let Some(path) = path
        {
            let warning = ui.visuals().warn_fg_color;
            if path.prior_result {
                ui.colored_label(warning, "Prior profile").on_hover_text(
                    "These elevations belong to the last accepted profile. Wait for the current inputs to finish.",
                );
            }
            let evaluation = &path.snapshot.evaluation;
            if evaluation.fallback_samples > 0 {
                let hint = format!(
                    "{} path samples used a substitute elevation. Verify terrain before relying on clearance.\n{}",
                    evaluation.fallback_samples, evaluation.terrain_source_summary
                );
                ui.colored_label(warning, "Fallback").on_hover_text(hint);
            }
        }
    }
}

#[derive(Default)]
pub(super) struct PathMeshCache(Option<CachedPathMesh>);

struct CachedPathMesh {
    display: Display,
    frame: SceneFrame,
    snapshot: Arc<ProfileSnapshot>,
    proposal: Option<Arc<HeightProposal>>,
    mesh: Option<Arc<SceneMesh>>,
}

impl PathMeshCache {
    #[cfg(test)]
    pub(super) fn fresnel_ready(&self) -> bool {
        self.0
            .as_ref()
            .is_some_and(|c| c.display == Display::Fresnel && c.mesh.is_some())
    }
    pub(super) fn mesh(
        &mut self,
        frame: &SceneFrame,
        path: Option<&InspectedPath>,
    ) -> Option<Arc<SceneMesh>> {
        let Some(path) = path else {
            self.0 = None;
            return None;
        };
        if let Some(cached) = &self.0
            && cached.display == path.display
            && cached.frame == *frame
            && Arc::ptr_eq(&cached.snapshot, &path.snapshot)
            && match (&cached.proposal, &path.proposal) {
                (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                (None, None) => true,
                _ => false,
            }
        {
            return cached.mesh.clone();
        }
        let mesh = path.mesh(frame).map(Arc::new);
        self.0 = Some(CachedPathMesh {
            display: path.display,
            frame: frame.clone(),
            snapshot: Arc::clone(&path.snapshot),
            proposal: path.proposal.clone(),
            mesh: mesh.clone(),
        });
        mesh
    }
}

pub(super) struct InspectedPath {
    display: Display,
    snapshot: Arc<ProfileSnapshot>,
    proposal: Option<Arc<HeightProposal>>,
    selected: Option<usize>,
    units: UnitSystem,
    prior_result: bool,
}

impl InspectedPath {
    pub(super) fn from_app(app: &RidgeCastApp) -> Option<Self> {
        let (source, target, _) = app.link_inspection.evaluate_link.as_ref()?;
        let snapshot = app.profile.snapshot.as_ref()?;
        let accepted = app.profile.accepted_token.as_ref()?;
        if (snapshot.input.source.id, snapshot.input.target.id) != (*source, *target)
            || accepted.identity.document_epoch != app.network_document.epoch
        {
            return None;
        }
        let prior_result = accepted.generation != app.profile.generation
            || accepted.identity.authored_revision != app.network_document.revision
            || app.profile.identity.as_ref() != Some(&accepted.identity);
        let proposal = app.profile.height_proposal.as_ref().filter(|proposal| {
            app.profile.ui.preview
                && !prior_result
                && Arc::ptr_eq(snapshot, &proposal.request.snapshot)
        });
        Some(Self {
            display: app.map_3d.profile_display,
            snapshot: Arc::clone(snapshot),
            proposal: proposal.cloned(),
            selected: app.profile.ui.selected_sample,
            units: app.unit_system,
            prior_result,
        })
    }

    fn sample(&self) -> Option<&ProfileSample> {
        let geometry = &self.snapshot.geometry;
        self.selected
            .and_then(|index| geometry.samples.get(index))
            .or_else(|| {
                geometry
                    .limiting_gap_index
                    .and_then(|index| geometry.samples.get(index))
            })
    }

    fn point(&self, sample: &ProfileSample) -> GeoPoint {
        let a = &self.snapshot.input.source;
        let b = &self.snapshot.input.target;
        let fraction =
            (sample.distance_from_a_m / self.snapshot.evaluation.distance_m).clamp(0.0, 1.0);
        let (lat, lon) = profile_point((a.lat, a.lon), (b.lat, b.lon), fraction);
        GeoPoint { lat, lon }
    }

    pub(super) fn focus_point(&self) -> Option<GeoPoint> {
        self.sample().map(|sample| self.point(sample))
    }

    fn profile_path(&self, geometry: &ProfileGeometry) -> ProfilePath {
        ProfilePath {
            sites: geometry.endpoints.each_ref().map(|end| GeoPoint {
                lat: end.node.lat,
                lon: end.node.lon,
            }),
            antennas_m: geometry.endpoints.each_ref().map(|end| end.antenna_m),
            distance_m: self.snapshot.evaluation.distance_m,
            frequency_mhz: self.snapshot.evaluation.freq_mhz,
        }
    }

    fn mesh(&self, frame: &SceneFrame) -> Option<SceneMesh> {
        let mut strokes = StrokeGeometry::new(frame);
        let accepted = self.profile_path(&self.snapshot.geometry);
        match self.display {
            Display::Off => return None,
            Display::Chord => strokes.add(frame, accepted.chord(), Stroke::new(2., CHORD), None),
            Display::Ray | Display::Fresnel => {
                let sections = accepted.sections()?;
                // Four boundary rails and seven octagonal rings keep the envelope
                // legible without hiding terrain behind a translucent solid.
                if self.display == Display::Fresnel {
                    let line = Stroke::new(1., FRESNEL);
                    for pair in sections.windows(2) {
                        for turn in [0, 2, 4, 6] {
                            strokes.add(frame, [pair[0].rim(turn), pair[1].rim(turn)], line, None);
                        }
                    }
                    for section in sections.iter().skip(4).step_by(4).take(7) {
                        for turn in 0..8 {
                            strokes.add(
                                frame,
                                [section.rim(turn), section.rim((turn + 1) % 8)],
                                line,
                                None,
                            );
                        }
                    }
                }
                for pair in sections.windows(2) {
                    strokes.add(
                        frame,
                        [pair[0].center, pair[1].center],
                        Stroke::new(2.5, PROFILE_RAY),
                        None,
                    );
                }
                if let Some(proposal) = &self.proposal
                    && let Some(trial) = self.profile_path(&proposal.geometry).sections()
                {
                    for pair in trial.windows(2) {
                        strokes.add(
                            frame,
                            [pair[0].center, pair[1].center],
                            Stroke::new(2.5, PROPOSED_RAY),
                            None,
                        );
                    }
                }
            }
        }
        strokes.finish().0
    }

    fn marker(&self, frame: &SceneFrame) -> Option<(Pos2, &ProfileSample)> {
        if !matches!(self.display, Display::Ray | Display::Fresnel) {
            return None;
        }
        let sample = self.sample()?;
        let center = frame.project(geo_to_world(self.point(sample), sample.surface_m))?;
        Some((center, sample))
    }

    pub(super) fn marker_contains(&self, frame: &SceneFrame, pointer: Pos2) -> bool {
        self.marker(frame)
            .is_some_and(|(center, _)| pointer.distance(center) < 12.0)
    }

    pub(super) fn paint_marker(&self, ui: &egui::Ui, frame: &SceneFrame, pointer: Option<Pos2>) {
        let Some((center, sample)) = self.marker(frame) else {
            return;
        };
        let limiting = self.snapshot.geometry.limiting_gap_index == Some(sample.index);
        let title = if limiting {
            "Limiting obstruction"
        } else {
            "Selected path sample"
        };
        let painter = ui.painter().with_clip_rect(frame.rect);
        let label = if self.prior_result {
            format!("{title} · prior profile")
        } else {
            title.into()
        };
        let outline = Stroke::new(1.5, Color32::BLACK);
        let corners = [
            Vec2::new(0.0, -7.0),
            Vec2::new(7.0, 0.0),
            Vec2::new(0.0, 7.0),
            Vec2::new(-7.0, 0.0),
        ];
        painter.add(egui::Shape::convex_polygon(
            corners.map(|offset| center + offset).to_vec(),
            LIMIT_MARKER,
            outline,
        ));
        let galley =
            painter.layout_no_wrap(label, egui::FontId::proportional(12.0), Color32::WHITE);
        let mut rect = egui::Rect::from_min_size(center + Vec2::new(10.0, -8.0), galley.size());
        if rect.right() > frame.rect.right() - 6.0 {
            rect = rect.translate(Vec2::new(-20.0 - rect.width(), 0.0));
        }
        painter.rect_filled(rect.expand(3.0), 3.0, Color32::from_black_alpha(205));
        painter.galley(rect.min, galley, Color32::WHITE);
        if let Some(pointer) = pointer.filter(|pointer| pointer.distance(center) < 12.0) {
            egui::Tooltip::always_open(
                ui.ctx().clone(),
                ui.layer_id(),
                ui.id().with("3d_path_sample"),
                pointer,
            )
            .show(|ui| {
                ui.strong(title);
                ui.label(format!(
                    "{} from transmitter",
                    self.units.distance(sample.distance_from_a_m)
                ));
                ui.label(format!(
                    "Surface elevation {}",
                    self.units.height(sample.surface_m)
                ));
                ui.label(format!(
                    "Direct ray clearance {}",
                    self.units.height(sample.los_gap_m)
                ));
                if let Some(gap) = sample.fresnel60_gap_m {
                    ui.label(format!("60% Fresnel clearance {}", self.units.height(gap)));
                }
                ui.label(&self.snapshot.evaluation.terrain_source_summary);
                ui.colored_label(PROFILE_RAY, "Profile ray");
                if self.display == Display::Fresnel {
                    ui.colored_label(FRESNEL, "First Fresnel zone · full radius");
                }
                if self.proposal.is_some() {
                    ui.colored_label(PROPOSED_RAY, "Proposed height preview");
                }
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::map::scene_3d::camera::{SceneCamera, ViewAnchor, world_to_geo};
    #[test]
    fn overlay_uses_the_accepted_profile_and_invalidates_cache_by_display_mode() {
        let (_scratch, snapshot) = crate::app::ui::link_profile::tests::fixture();
        assert!(snapshot.evaluation.fallback_samples > 0);
        let mut path = InspectedPath {
            snapshot,
            proposal: None,
            units: UnitSystem::Metric,
            selected: None,
            prior_result: false,
            display: Display::Ray,
        };
        let accepted = path.profile_path(&path.snapshot.geometry);
        let sections = accepted.sections().unwrap();
        let midpoint = &sections[sections.len() / 2];
        let (center, _) = world_to_geo(midpoint.center);
        let camera = SceneCamera::new(ViewAnchor { center, zoom: 11. });
        let frame = camera
            .frame(
                egui::Rect::from_min_size(Pos2::ZERO, Vec2::new(800., 600.)),
                1.,
                [800, 600],
                0,
            )
            .unwrap();
        let mut cache = PathMeshCache::default();
        let ray = cache.mesh(&frame, Some(&path)).unwrap();
        assert!(Arc::ptr_eq(&ray, &cache.mesh(&frame, Some(&path)).unwrap()));
        path.display = Display::Fresnel;
        let cold =
            crate::performance::planning_probe("fresnel", 100, || path.mesh(&frame).unwrap());
        let envelope = cache.mesh(&frame, Some(&path)).unwrap();
        assert_eq!(cold.indices, envelope.indices);
        assert!(envelope.indices.len() > ray.indices.len());
        path.display = Display::Chord;
        let chord = cache.mesh(&frame, Some(&path)).unwrap();
        assert!(chord.indices.len() < ray.indices.len());
        assert!(path.marker(&frame).is_none());
        path.display = Display::Off;
        assert!(cache.mesh(&frame, Some(&path)).is_none());
        assert!(cache.mesh(&frame, None).is_none());
        assert!(cache.0.is_none());
    }
}
