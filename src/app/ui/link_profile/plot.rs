//! Bounded plot drawing and the existing physical beam projection.
use super::{ProfileMark, ProfileUiState, mark_style};
use crate::app::units::UnitSystem;
use crate::engine::parallel::LinkEvaluation;
use crate::graph::models::{ResolvedNodeProfile, bearing_deg};
pub(crate) use crate::link_profile::ProfileFrame;
use crate::link_profile::{EFFECTIVE_EARTH_RADIUS_M, ProfileSnapshot};
use eframe::egui;

pub(crate) fn surface_style(class: u8) -> egui::Color32 {
    if class == 0 {
        egui::Color32::from_rgba_unmultiplied(150, 145, 140, 150)
    } else {
        let c = crate::engine::landcover::LandCoverConfig::effective_class(class).color();
        egui::Color32::from_rgba_unmultiplied(c[0], c[1], c[2], c[3].max(120))
    }
}
pub(crate) fn show_plot(
    ui: &mut egui::Ui,
    snapshot: &ProfileSnapshot,
    state: &mut ProfileUiState,
    proposal: Option<&crate::app::link_profile_jobs::HeightProposal>,
    units: UnitSystem,
    height: f32,
) -> Option<usize> {
    use egui_plot::{Line, Plot, PlotPoints};
    let geometry = &snapshot.geometry;
    let distance = snapshot.evaluation.distance_m;
    let frame = ProfileFrame {
        path_length_m: distance,
        flatten: state.flatten,
    };
    let mut plot = Plot::new("link_profile_plot")
        .height(height.max(80.))
        .allow_zoom(true)
        .allow_drag(true)
        .grid_color(ui.visuals().text_color().gamma_multiply(0.35))
        .x_axis_label("Distance from A")
        .y_axis_label(if state.flatten {
            "Terrain elevation"
        } else {
            "Drawn elevation"
        })
        .x_axis_formatter(move |mark, _| units.distance(mark.value))
        .y_axis_formatter(move |mark, _| units.stacked_elevation(mark.value));
    // Painter overlays do not contribute item bounds. Include their physical
    // endpoints when fitting, regardless of which ray layers are visible.
    plot = plot.include_x(0.).include_x(distance);
    for geometry in
        std::iter::once(geometry).chain(proposal.filter(|_| state.preview).map(|p| &p.geometry))
    {
        for (i, end) in geometry.endpoints.iter().enumerate() {
            let x = if i == 0 { 0. } else { distance };
            plot = plot
                .include_y(frame.terrain_y(x, end.ground_m))
                .include_y(frame.ray_y(x, end.antenna_m));
        }
    }
    if state.true_scale {
        plot = plot.data_aspect(1.);
    }
    if state.fit_requested {
        plot = plot.reset();
        state.fit_requested = false;
    }
    let faded = proposal.is_some() && state.preview;
    let response = plot.show(ui, |plot_ui| {
        if state.focus_sample
            && let Some(sample) = state
                .selected_sample
                .and_then(|index| geometry.samples.get(index))
        {
            let half = (distance * 0.08).max(30.);
            plot_ui.set_plot_bounds_x(
                (sample.distance_from_a_m - half)..=(sample.distance_from_a_m + half),
            );
            state.focus_sample = false;
        }
        if state.layers.surface {
            for samples in geometry.samples.windows(2) {
                let left = &samples[0];
                let right = &samples[1];
                for (part, band) in clutter_plot_bands(
                    ClutterPlotSample {
                        x: left.distance_from_a_m,
                        base: frame.terrain_y(left.distance_from_a_m, left.ground_m),
                        clutter: left.surface_m - left.ground_m,
                        class_value: left.class,
                    },
                    ClutterPlotSample {
                        x: right.distance_from_a_m,
                        base: frame.terrain_y(right.distance_from_a_m, right.ground_m),
                        clutter: right.surface_m - right.ground_m,
                        class_value: right.class,
                    },
                )
                .into_iter()
                .enumerate()
                {
                    plot_ui.polygon(
                        egui_plot::Polygon::new(
                            format!("surface_{}_{}", left.index, part),
                            PlotPoints::from(band.points.to_vec()),
                        )
                        .fill_color(if state.landcover_colors {
                            surface_style(band.class_value)
                        } else {
                            egui::Color32::from_rgba_unmultiplied(150, 155, 160, 110)
                        })
                        .stroke(egui::Stroke::NONE),
                    );
                }
            }
            plot_ui.line(
                Line::new(
                    "Obstacle surface",
                    PlotPoints::new(
                        geometry
                            .samples
                            .iter()
                            .map(|sample| {
                                [
                                    sample.distance_from_a_m,
                                    frame.terrain_y(sample.distance_from_a_m, sample.surface_m),
                                ]
                            })
                            .collect(),
                    ),
                )
                .color(egui::Color32::from_rgb(150, 155, 160))
                .width(1.),
            );
        }
        let mut line = |mark: ProfileMark, name: &str, points: Vec<[f64; 2]>, dim: bool| {
            let style = mark_style(mark);
            let mut item = Line::new(name, PlotPoints::new(points))
                .color(if dim {
                    style.color.gamma_multiply(0.35)
                } else {
                    style.color
                })
                .width(style.width);
            if style.dashed {
                item = item.style(egui_plot::LineStyle::dashed_loose());
            }
            plot_ui.line(item);
        };
        if state.layers.terrain {
            line(
                ProfileMark::Terrain,
                "Ground terrain",
                geometry
                    .samples
                    .iter()
                    .map(|sample| {
                        [
                            sample.distance_from_a_m,
                            frame.terrain_y(sample.distance_from_a_m, sample.ground_m),
                        ]
                    })
                    .collect(),
                false,
            );
        }
        let ray_points =
            |geometry: &crate::link_profile::ProfileGeometry, factor: f64| -> Vec<[f64; 2]> {
                geometry
                    .samples
                    .iter()
                    .map(|sample| {
                        let x = sample.distance_from_a_m;
                        [x, frame.ray_sample(sample, &geometry.endpoints, factor)]
                    })
                    .collect()
            };
        if state.layers.los {
            line(
                ProfileMark::Los,
                "Line of sight",
                ray_points(geometry, 0.),
                faded,
            );
        }
        if state.layers.fresnel100 {
            line(
                ProfileMark::Fresnel100,
                "First Fresnel lower",
                ray_points(geometry, -1.),
                faded,
            );
            line(
                ProfileMark::Fresnel100,
                "First Fresnel upper",
                ray_points(geometry, 1.),
                faded,
            );
        }
        if state.layers.fresnel60 {
            line(
                ProfileMark::Fresnel60,
                "60% Fresnel boundary",
                ray_points(geometry, -0.6),
                faded,
            );
        }
        if let Some(proposal) = proposal.filter(|_| state.preview) {
            line(
                ProfileMark::Proposal,
                "Proposed line of sight",
                ray_points(&proposal.geometry, 0.),
                false,
            );
            line(
                ProfileMark::Proposal,
                "Proposed 60% boundary",
                ray_points(&proposal.geometry, -0.6),
                false,
            );
        }
        plot_ui.pointer_coordinate()
    });
    super::annotations::paint_endpoint_markers(ui, &response.transform, frame, &geometry.endpoints);
    super::annotations::paint_sample_markers(
        ui,
        &response.transform,
        frame,
        geometry,
        state.selected_sample,
    );
    if state.layers.sea_level {
        paint_sea_level(ui, &response.transform, frame);
    }
    let mut beam_hint = None;
    if state.layers.beams {
        let ends = link_end_beams(
            &snapshot.input.source,
            &snapshot.input.target,
            &snapshot.evaluation,
        );
        paint_beam_overlay(ui, &response.transform, &ends, frame);
        let scale = PixelScale {
            x: response.transform.dpos_dvalue_x().abs(),
            y: response.transform.dpos_dvalue_y().abs(),
        };
        if let Some(point) = response.inner
            && let Some(hover) = beam_hover_at(
                &ends,
                [point.x, point.y],
                frame,
                visible_path_x_range(&response.transform, frame),
                scale,
            )
        {
            let (title, detail) = hover.describe(scale.y / scale.x);
            let end = match hover {
                BeamHover::Fan(end) | BeamHover::Part(end, _) => end,
            };
            beam_hint = Some((
                title,
                format!("{}\n{}\n{}", detail, end.caption(), BEAM_KEY_TOOLTIP),
            ));
        }
    }
    let selected = response
        .inner
        .and_then(|point| super::annotations::sample_at_distance(geometry, point.x));
    if let Some(index) = selected {
        response.response.clone().on_hover_ui_at_pointer(|ui| {
            if let Some((title, detail)) = &beam_hint {
                ui.strong(title);
                ui.label(detail);
                ui.separator();
            }
            if state.layers.sea_level
                && let Some(point) = response.inner
            {
                let scale = PixelScale {
                    x: response.transform.dpos_dvalue_x().abs(),
                    y: response.transform.dpos_dvalue_y().abs(),
                };
                if scale
                    .distance_to_polyline_px(
                        [point.x, point.y],
                        &sea_level_run(frame, visible_path_x_range(&response.transform, frame)),
                    )
                    .is_some_and(|distance| distance <= BEAM_HIT_RADIUS_PX)
                {
                    let (title, detail) = sea_level_tooltip(frame, point.x, units);
                    ui.strong(title);
                    ui.label(detail);
                }
            }
            sample_details(ui, snapshot, index, units);
        });
    }
    let clicked = response.response.clicked();
    response.response.on_hover_text("Click to pin a sample. Drag to pan, scroll to zoom, double-click to fit the path. Numeric heights retain physical elevations across projections.");
    if clicked { selected } else { None }
}

pub(crate) fn sample_details(
    ui: &mut egui::Ui,
    snapshot: &ProfileSnapshot,
    index: usize,
    units: UnitSystem,
) {
    let Some(sample) = snapshot.geometry.samples.get(index) else {
        return;
    };
    let advanced = crate::app::ui::interface_level::shows(crate::app::InterfaceLevel::Advanced);
    ui.label(format!(
        "Sample {} · from A {} · from B {}",
        index,
        units.distance(sample.distance_from_a_m),
        units.distance(snapshot.evaluation.distance_m - sample.distance_from_a_m)
    ));
    if advanced {
        ui.label(format!(
            "Ground: {} · Surface: {}",
            units.height(sample.ground_m),
            units.height(sample.surface_m)
        ));
    } else {
        ui.label(format!("Ground: {}", units.height(sample.ground_m)));
    }
    ui.label(format!(
        "Land cover: {}",
        if sample.class == 0 {
            "Unknown class"
        } else {
            crate::engine::landcover::LandCoverConfig::effective_class(sample.class).label()
        }
    ));
    ui.label(format!("LOS gap: {}", units.height(sample.los_gap_m)));
    ui.label(format!(
        "60% boundary gap: {}",
        sample
            .fresnel60_gap_m
            .map(|gap| units.height(gap))
            .unwrap_or_else(|| "Unknown at zero-radius endpoint".into())
    ));
    ui.label(format!(
        "First Fresnel clearance: {}",
        sample
            .clearance_ratio
            .map(|ratio| format!("{:.1}%", ratio * 100.))
            .unwrap_or_else(|| "Unknown at endpoint".into())
    ));
    if advanced {
        ui.small(
            "Point-level measurement provenance was not retained. Class color identifies land cover.",
        );
    }
}
/// Elevation angle from one end of a path to the other, in degrees above the
/// near end's local horizon.
///
/// `rise_m` is how much higher the far antenna sits than the near one, both
/// measured from the same datum. Two points on a curved Earth also sit below
/// each other's local horizontal by half the angle they subtend at its center,
/// which is the second term; under standard refraction that is about a third of
/// a degree over 100 km, so it matters to a tilted antenna and to nothing else.
pub(crate) fn path_elevation_angle_deg(rise_m: f64, distance_m: f64) -> f64 {
    if distance_m <= 0.0 {
        return 0.0;
    }
    (rise_m / distance_m).atan().to_degrees()
        - (distance_m / (2.0 * EFFECTIVE_EARTH_RADIUS_M)).to_degrees()
}

/// Widest elevation beam worth drawing on a profile, in degrees.
///
/// Past this the wedge covers most of the plot and stops telling the eye
/// anything.
pub(crate) const WIDEST_DRAWN_BEAM_DEG: f64 = 120.0;

/// How many segments each beam edge is drawn with. Flattening the Earth turns
/// the edges into parabolas, and this is fine enough that they read as curves.
pub(crate) const BEAM_EDGE_SEGMENTS: usize = 64;

/// Colors for the transmit and receive beam wedges. Both stay clear of the
/// terrain brown, the green line of sight, and the yellow Fresnel envelope.
pub(crate) const TX_BEAM_COLOR: egui::Color32 = super::mark_style(ProfileMark::BeamA).color;
pub(crate) const RX_BEAM_COLOR: egui::Color32 = super::mark_style(ProfileMark::BeamB).color;

/// One end of a link, placed in the coordinates the profile plot draws in.
pub(crate) struct EndBeam {
    /// Node name, used for the plot item key and the caption.
    pub(crate) name: String,
    /// Which end of the link this is, for the caption.
    pub(crate) role: &'static str,
    pub(crate) beam: crate::graph::models::AntennaBeam,
    /// Where the antenna sits on the plot: distance along the path, and height.
    /// Both frames agree here, because the bulge is zero at either end.
    pub(crate) apex: [f64; 2],
    /// Bearing from this end to the far end, in degrees true.
    pub(crate) path_bearing_deg: f64,
    /// Elevation angle from this end to the far end, degrees above the horizon.
    pub(crate) path_elevation_deg: f64,
    pub(crate) color: egui::Color32,
}

impl EndBeam {
    pub(crate) fn available(&self) -> bool {
        self.beam
            .elevation_beamwidth_deg
            .is_some_and(|width| width.is_finite() && width > 0. && width <= WIDEST_DRAWN_BEAM_DEG)
    }

    /// Plot slope of a ray leaving this antenna at `elevation_deg` above the
    /// local horizon, per meter travelled, in the chord frame.
    ///
    /// The chord frame takes the curvature out of the ground, so it has to go
    /// back into the ray: a level ray climbs away from the chord as it goes.
    pub(crate) fn plot_slope(&self, elevation_deg: f64, path_length_m: f64) -> f64 {
        elevation_deg.to_radians().tan() + path_length_m / (2.0 * EFFECTIVE_EARTH_RADIUS_M)
    }

    /// A point on a ray of the given chord-frame slope, `x` meters along the
    /// path, drawn in whichever frame the plot is using.
    pub(crate) fn edge_point(&self, slope: f64, x: f64, frame: ProfileFrame) -> [f64; 2] {
        let travel = (x - self.apex[0]).abs();
        [x, frame.ray_y(x, self.apex[1] + slope * travel)]
    }

    /// How far the path misses this antenna's boresight, and whether it lands
    /// inside the half-power beam in both planes.
    pub(crate) fn aim(&self) -> (f64, f64, bool) {
        (
            self.beam.azimuth_off_axis_deg(self.path_bearing_deg),
            self.beam.elevation_off_axis_deg(self.path_elevation_deg),
            self.beam.covers_azimuth(self.path_bearing_deg)
                && self.beam.covers_elevation(self.path_elevation_deg),
        )
    }

    /// One line naming what is drawn for this end and how well it is aimed.
    pub(crate) fn caption(&self) -> String {
        let elevation = match self.beam.elevation_beamwidth_deg {
            Some(width) => format!("{width:.0}° el"),
            None => String::from("unbounded el"),
        };
        let azimuth = if self.beam.has_azimuth_beam() {
            format!("{:.0}° az", self.beam.azimuth_beamwidth_deg)
        } else {
            String::from("omni az")
        };
        let (azimuth_off, elevation_off, _) = self.aim();
        let aim = if self.beam.directional {
            format!(
                "aimed {:03.0}°/{:+.0}°, path {:+.1}° el and {:+.0}° az off boresight",
                self.beam.azimuth_deg, self.beam.tilt_deg, elevation_off, azimuth_off
            )
        } else {
            format!(
                "tilted {:+.0}°, path {elevation_off:+.1}° el off boresight",
                self.beam.tilt_deg
            )
        };
        format!(
            "{} — {}: {} × {}, {}",
            self.role, self.name, azimuth, elevation, aim
        )
    }
}

/// Radius of the true-angle fan in points, and how many segments its arc uses.
pub(crate) const FAN_RADIUS: f32 = 42.0;
pub(crate) const FAN_ARC_SEGMENTS: usize = 16;

/// How near the pointer has to be, in points, to name a part of the beam.
#[allow(dead_code)]
pub(crate) const BEAM_HIT_RADIUS_PX: f64 = 6.0;

/// The parts of an antenna's beam the profile draws along the path.
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BeamPart {
    UpperEdge,
    LowerEdge,
    Boresight,
}

#[allow(dead_code)]
impl BeamPart {
    const ALL: [Self; 3] = [Self::UpperEdge, Self::LowerEdge, Self::Boresight];

    /// Elevation angle this part leaves the antenna at, given the beam's
    /// half-width.
    pub(crate) fn elevation_deg(self, tilt_deg: f64, half_width_deg: f64) -> f64 {
        match self {
            Self::UpperEdge => tilt_deg + half_width_deg,
            Self::LowerEdge => tilt_deg - half_width_deg,
            Self::Boresight => tilt_deg,
        }
    }

    pub(crate) fn key(self) -> &'static str {
        match self {
            Self::UpperEdge => "upper edge",
            Self::LowerEdge => "lower edge",
            Self::Boresight => "boresight",
        }
    }

    pub(crate) fn title(self) -> &'static str {
        match self {
            Self::UpperEdge => "Upper −3 dB edge",
            Self::LowerEdge => "Lower −3 dB edge",
            Self::Boresight => "Boresight",
        }
    }

    pub(crate) fn description(self) -> &'static str {
        match self {
            Self::UpperEdge => {
                "The top of the half-power beam. Anything above this line gets less than half \
                 the power the antenna puts on its boresight."
            }
            Self::LowerEdge => {
                "The bottom of the half-power beam. Anything below this line gets less than \
                 half the power the antenna puts on its boresight — including terrain, so \
                 where this edge meets the ground is roughly where the beam stops \
                 illuminating it."
            }
            Self::Boresight => {
                "The direction of peak gain: the one heading and tilt at which the antenna \
                 delivers its full rated gain."
            }
        }
    }
}

/// Pixels per plot unit on each axis.
///
/// Beam parts are hit-tested in what the eye actually sees rather than in data
/// units, because the two axes are not drawn at the same scale unless the user
/// asks them to be.
#[allow(dead_code)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct PixelScale {
    pub(crate) x: f64,
    pub(crate) y: f64,
}

#[allow(dead_code)]
impl PixelScale {
    /// Distance between two plot points as drawn, in points.
    pub(crate) fn distance_px(&self, from: [f64; 2], to: [f64; 2]) -> f64 {
        (((to[0] - from[0]) * self.x).powi(2) + ((to[1] - from[1]) * self.y).powi(2)).sqrt()
    }

    /// Shortest drawn distance from `point` to the segment `from`-`to`.
    pub(crate) fn distance_to_segment_px(
        &self,
        point: [f64; 2],
        from: [f64; 2],
        to: [f64; 2],
    ) -> f64 {
        let (dx, dy) = ((to[0] - from[0]) * self.x, (to[1] - from[1]) * self.y);
        let length_sq = dx * dx + dy * dy;
        if length_sq <= f64::EPSILON {
            return self.distance_px(point, from);
        }
        let (px, py) = ((point[0] - from[0]) * self.x, (point[1] - from[1]) * self.y);
        let t = ((px * dx + py * dy) / length_sq).clamp(0.0, 1.0);
        ((px - dx * t).powi(2) + (py - dy * t).powi(2)).sqrt()
    }

    /// Shortest drawn distance from `point` to a polyline, if it has a segment.
    pub(crate) fn distance_to_polyline_px(&self, point: [f64; 2], run: &[[f64; 2]]) -> Option<f64> {
        run.windows(2)
            .map(|pair| self.distance_to_segment_px(point, pair[0], pair[1]))
            .min_by(|a, b| a.total_cmp(b))
    }
}

/// The stretch of the path currently on screen.
///
/// Beams are sampled across this rather than across the whole path so their
/// screen coordinates stay near the plot however far it is zoomed in. The far
/// end of a steep edge would otherwise land millions of points away, which is
/// a lot of geometry to hand a tessellator that will only throw it away.
pub(crate) fn visible_path_x_range(
    transform: &egui_plot::PlotTransform,
    frame: ProfileFrame,
) -> (f64, f64) {
    let bounds = transform.bounds();
    let lo = bounds.min()[0].max(0.0);
    let hi = bounds.max()[0].min(frame.path_length_m);
    (lo, hi.max(lo))
}

/// The drawn line of each part of one antenna's beam across `x_range`.
///
/// Painting and hit testing both come through here, so what the pointer can name
/// is exactly what is on the chart.
pub(crate) fn beam_part_runs(
    end: &EndBeam,
    frame: ProfileFrame,
    x_range: (f64, f64),
) -> Vec<(BeamPart, Vec<[f64; 2]>)> {
    let Some(elevation_width) = end.beam.elevation_beamwidth_deg.filter(|_| end.available()) else {
        return Vec::new();
    };
    let (x_lo, x_hi) = x_range;
    if x_hi <= x_lo {
        return Vec::new();
    }
    let half = elevation_width / 2.0;
    BeamPart::ALL
        .into_iter()
        .map(|part| {
            let slope = end.plot_slope(
                part.elevation_deg(end.beam.tilt_deg, half),
                frame.path_length_m,
            );
            let run = (0..=BEAM_EDGE_SEGMENTS)
                .map(|segment| {
                    let x = x_lo + (x_hi - x_lo) * segment as f64 / BEAM_EDGE_SEGMENTS as f64;
                    end.edge_point(slope, x, frame)
                })
                .collect();
            (part, run)
        })
        .collect()
}

/// Color of the sea-level baseline: a muted reference blue that reads as an
/// annotation rather than as measured ground.
pub(crate) const SEA_LEVEL_COLOR: egui::Color32 = super::mark_style(ProfileMark::SeaLevel).color;

/// The sea-level baseline across `x_range`, in plot coordinates.
///
/// Zero elevation drawn through the same view as the ground, which is what
/// makes it worth drawing at all. The profile bows the ground up onto the chord
/// between the antennas, so sea level bows with it and the arch is the Earth's
/// curvature made visible — the thing that is otherwise hidden inside the shape
/// of the terrain. Flattened, it is the straight line it looks like on a map.
pub(crate) fn sea_level_run(frame: ProfileFrame, x_range: (f64, f64)) -> Vec<[f64; 2]> {
    let (x_lo, x_hi) = x_range;
    if x_hi <= x_lo {
        return Vec::new();
    }
    (0..=BEAM_EDGE_SEGMENTS)
        .map(|segment| {
            let x = x_lo + (x_hi - x_lo) * segment as f64 / BEAM_EDGE_SEGMENTS as f64;
            [x, frame.terrain_y(x, 0.0)]
        })
        .collect()
}

/// Paints the sea-level baseline and labels it.
pub(crate) fn paint_sea_level(
    ui: &egui::Ui,
    transform: &egui_plot::PlotTransform,
    frame: ProfileFrame,
) {
    let run = sea_level_run(frame, visible_path_x_range(transform, frame));
    if run.len() < 2 {
        return;
    }
    let painter = ui.painter().with_clip_rect(*transform.frame());
    let points: Vec<egui::Pos2> = run
        .iter()
        .map(|point| transform.position_from_point(&egui_plot::PlotPoint::new(point[0], point[1])))
        .collect();
    painter.add(egui::Shape::line(
        points.clone(),
        egui::Stroke::new(1.0, SEA_LEVEL_COLOR),
    ));
    if let Some(anchor) = points.first() {
        painter.text(
            *anchor + egui::vec2(4.0, -3.0),
            egui::Align2::LEFT_BOTTOM,
            "sea level",
            egui::FontId::proportional(10.0),
            SEA_LEVEL_COLOR,
        );
    }
}

/// Paints both antennas' beams over the profile.
///
/// Each beam is its two −3 dB edges opening from the antenna along the path,
/// with a dashed boresight between them, plus a small true-angle fan at the
/// antenna itself. An antenna whose azimuth points away from the path has its
/// edges drawn faintly: the elevation cut is still true, but it is a cut through
/// a direction the antenna is not covering.
///
/// This is painted rather than added as plot items, for two reasons. A beam of
/// any useful width reaches kilometers off the chart, so as plot items the edges
/// would drag the plot's automatic bounds out there with them. Clipping them to
/// a fixed band instead — which is what this used to do — bought a sensible
/// starting view at the price of edges that stopped in mid-air the moment the
/// user zoomed past the band. Painted, they are clipped to the plot's own
/// rectangle, so they always run to the edge of whatever is on screen and never
/// touch the bounds.
///
/// The edges are not filled. Unless the plot is drawn to scale the height axis
/// is stretched against distance, so a beam of any useful width covers most of
/// the chart, and shading it floods the plot without saying anything.
pub(crate) fn paint_beam_overlay(
    ui: &egui::Ui,
    transform: &egui_plot::PlotTransform,
    ends: &[EndBeam; 2],
    frame: ProfileFrame,
) {
    let painter = ui.painter().with_clip_rect(*transform.frame());
    let x_range = visible_path_x_range(transform, frame);
    for end in ends {
        let on_axis = end.beam.covers_azimuth(end.path_bearing_deg);
        let [r, g, b, _] = end.color.to_array();
        let edge_color =
            egui::Color32::from_rgba_unmultiplied(r, g, b, if on_axis { 190 } else { 90 });

        for (part, run) in beam_part_runs(end, frame, x_range) {
            let points: Vec<egui::Pos2> = run
                .iter()
                .map(|point| {
                    transform.position_from_point(&egui_plot::PlotPoint::new(point[0], point[1]))
                })
                .collect();
            if points.len() < 2 {
                continue;
            }
            if part == BeamPart::Boresight {
                painter.extend(egui::Shape::dashed_line(
                    &points,
                    egui::Stroke::new(1.5, end.color),
                    5.0,
                    4.0,
                ));
            } else {
                painter.add(egui::Shape::line(
                    points,
                    egui::Stroke::new(1.5, edge_color),
                ));
            }
        }

        paint_beam_angle_fan(&painter, transform, end, frame.path_length_m);
    }
}

/// What the pointer is over in the beam overlay.
#[allow(dead_code)]
pub(crate) enum BeamHover<'a> {
    /// The true-angle fan at one antenna.
    Fan(&'a EndBeam),
    /// One of the parts drawn along the path.
    Part(&'a EndBeam, BeamPart),
}

#[allow(dead_code)]
impl BeamHover<'_> {
    /// Title and body for the tooltip naming this part.
    pub(crate) fn describe(&self, height_exaggeration: f64) -> (String, String) {
        match self {
            Self::Fan(end) => {
                let width = end.beam.elevation_beamwidth_deg.unwrap_or_default();
                let mut body = format!(
                    "{}'s half-power beam is {width:.0}° tall, and this fan is drawn at that \
                     angle. It keeps a fixed size on screen so it stays true however the plot \
                     is zoomed.",
                    end.name
                );
                if height_exaggeration > 1.5 {
                    body.push_str(&format!(
                        "\n\nThe beam's two edges out across the chart are the same {width:.0}°, \
                         but height is stretched {height_exaggeration:.0}× against distance \
                         there, so they look far wider than this."
                    ));
                }
                (format!("{} — half-power beam", end.role), body)
            }
            Self::Part(end, part) => {
                let half = end.beam.elevation_beamwidth_deg.unwrap_or_default() / 2.0;
                let elevation = part.elevation_deg(end.beam.tilt_deg, half);
                let mut body = format!(
                    "{}\n\nIt leaves {} at {elevation:+.1}° above the horizon.",
                    part.description(),
                    end.name
                );
                if height_exaggeration > 1.5 {
                    body.push_str(&format!(
                        " Height is stretched {height_exaggeration:.0}× against distance here, \
                         so it is drawn far steeper than that; the shaded fan at the antenna \
                         shows the true angle."
                    ));
                }
                (format!("{} — {}", end.role, part.title()), body)
            }
        }
    }
}

/// Finds the part of the beam overlay under the pointer, nearest first.
///
/// The fan wins ties: it is small, sits on top, and is the part someone hovers
/// deliberately.
#[allow(dead_code)]
pub(crate) fn beam_hover_at<'a>(
    ends: &'a [EndBeam; 2],
    pointer: [f64; 2],
    frame: ProfileFrame,
    x_range: (f64, f64),
    scale: PixelScale,
) -> Option<BeamHover<'a>> {
    for end in ends {
        let Some(width) = end.beam.elevation_beamwidth_deg else {
            continue;
        };
        let direction = if end.apex[0] <= frame.path_length_m / 2.0 {
            1.0
        } else {
            -1.0
        };
        // Measured the way the fan is drawn: fixed pixels, y up, opening the
        // way the path runs.
        let (dx, dy) = (
            (pointer[0] - end.apex[0]) * scale.x * direction,
            (pointer[1] - end.apex[1]) * scale.y,
        );
        let half = (width / 2.0).min(WIDEST_DRAWN_BEAM_DEG / 2.0);
        if dx.hypot(dy) <= FAN_RADIUS as f64
            && dx > 0.0
            && (dy.atan2(dx).to_degrees() - end.beam.tilt_deg).abs() <= half
        {
            return Some(BeamHover::Fan(end));
        }
    }

    let mut nearest: Option<(f64, BeamHover<'a>)> = None;
    for end in ends {
        for (part, run) in beam_part_runs(end, frame, x_range) {
            let Some(distance) = scale.distance_to_polyline_px(pointer, &run) else {
                continue;
            };
            if distance <= BEAM_HIT_RADIUS_PX
                && nearest.as_ref().is_none_or(|(best, _)| distance < *best)
            {
                nearest = Some((distance, BeamHover::Part(end, part)));
            }
        }
    }
    nearest.map(|(_, hover)| hover)
}

/// Paints a small true-angle fan at one antenna, in screen space.
///
/// A profile chart stretches height against distance — commonly ten to one — so
/// no angle drawn in plot coordinates can be read as an angle. The line of sight
/// on a typical path descends under two degrees and looks like twenty, and a 9°
/// beam is drawn looking like 70°. The edges across the chart answer where the
/// beam goes; this fan is drawn at a fixed pixel size, immune to the stretch,
/// and answers how wide it is.
pub(crate) fn paint_beam_angle_fan(
    painter: &egui::Painter,
    transform: &egui_plot::PlotTransform,
    end: &EndBeam,
    path_length_m: f64,
) {
    {
        let Some(elevation_width) = end.beam.elevation_beamwidth_deg.filter(|_| end.available())
        else {
            return;
        };
        let anchor =
            transform.position_from_point(&egui_plot::PlotPoint::new(end.apex[0], end.apex[1]));
        // The fan opens the way the path runs, and screen y grows downward.
        let direction = if end.apex[0] <= path_length_m / 2.0 {
            1.0
        } else {
            -1.0
        };
        let offset = |degrees: f64, radius: f32| -> egui::Vec2 {
            let radians = degrees.to_radians();
            egui::vec2(
                direction * radians.cos() as f32 * radius,
                -radians.sin() as f32 * radius,
            )
        };

        let half = (elevation_width / 2.0).min(WIDEST_DRAWN_BEAM_DEG / 2.0);
        let mut fan = vec![anchor];
        for step in 0..=FAN_ARC_SEGMENTS {
            let sweep = end.beam.tilt_deg - half
                + elevation_width.min(WIDEST_DRAWN_BEAM_DEG) * step as f64
                    / FAN_ARC_SEGMENTS as f64;
            fan.push(anchor + offset(sweep, FAN_RADIUS));
        }
        let [r, g, b, _] = end.color.to_array();
        painter.add(egui::Shape::convex_polygon(
            fan,
            egui::Color32::from_rgba_unmultiplied(r, g, b, 70),
            egui::Stroke::new(1.0, end.color),
        ));
        painter.line_segment(
            [anchor, anchor + offset(end.beam.tilt_deg, FAN_RADIUS * 1.1)],
            egui::Stroke::new(1.0, end.color),
        );
        painter.text(
            anchor + offset(end.beam.tilt_deg, FAN_RADIUS * 1.2),
            if direction > 0.0 {
                egui::Align2::LEFT_CENTER
            } else {
                egui::Align2::RIGHT_CENTER
            },
            format!("{elevation_width:.0}°"),
            egui::FontId::proportional(11.0),
            end.color,
        );
    }
}

/// Builds both ends of a link in plot coordinates, ready to draw.
///
/// Both are read from resolved profiles, so a locked azimuth, an inherited
/// system pattern, and a per-node override are all already folded in.
pub(crate) fn link_end_beams(
    src: &ResolvedNodeProfile,
    dst: &ResolvedNodeProfile,
    eval: &LinkEvaluation,
) -> [EndBeam; 2] {
    // The profile is bare earth and the stored heights sit above it, which is
    // the same pair of endpoints the plot draws its line of sight between.
    let tx_elev_m = eval.terrain_profile.first().copied().unwrap_or(0.0) + eval.tx_height_m;
    let rx_elev_m = eval.terrain_profile.last().copied().unwrap_or(0.0) + eval.rx_height_m;
    [
        EndBeam {
            name: src.name.clone(),
            role: "TX",
            beam: src.beam(),
            apex: [0.0, tx_elev_m],
            path_bearing_deg: bearing_deg(src.lat, src.lon, dst.lat, dst.lon),
            path_elevation_deg: path_elevation_angle_deg(rx_elev_m - tx_elev_m, eval.distance_m),
            color: TX_BEAM_COLOR,
        },
        EndBeam {
            name: dst.name.clone(),
            role: "RX",
            beam: dst.beam(),
            apex: [eval.distance_m, rx_elev_m],
            path_bearing_deg: bearing_deg(dst.lat, dst.lon, src.lat, src.lon),
            path_elevation_deg: path_elevation_angle_deg(tx_elev_m - rx_elev_m, eval.distance_m),
            color: RX_BEAM_COLOR,
        },
    ]
}

/// Hover text for the true-scale checkbox.
pub(crate) const TRUE_SCALE_TOOLTIP: &str = "Draw height and distance at the same scale so angles look accurate. Small obstructions may be harder to see. Link results stay the same.";

/// Tooltip for the sea-level baseline, given where the pointer is along it.
pub(crate) fn sea_level_tooltip(
    frame: ProfileFrame,
    x: f64,
    units: crate::app::units::UnitSystem,
) -> (String, String) {
    let bulge = frame.bulge_m(x);
    let midpoint = frame.bulge_m(frame.path_length_m / 2.0);
    let body = if frame.flatten {
        format!(
            "Zero elevation. It is straight here because True terrain elevations / curved ray is selected, which is how \
             sea level looks on a map.\n\nThe curvature has not gone anywhere — it has moved \
             onto the radio, so the line of sight, the Fresnel envelope and the antenna beams \
             all bow downward instead. Over this {} path it is worth {} at \
             the middle.",
            units.distance(frame.path_length_m),
            units.height(midpoint)
        )
    } else {
        format!(
            "Zero elevation, drawn through the same view as the ground.\n\nThe profile bows \
             the ground up onto the chord between the two antennas, so sea level bows with \
             it, and this arch is the Earth's curvature: {} above the chord here, \
             {} at the middle of this {} path. That is what the ground \
             underneath has been lifted by too.\n\nChoose True terrain elevations / curved ray in View to straighten this line \
             and bend the radio paths instead.",
            units.height(bulge),
            units.height(midpoint),
            units.distance(frame.path_length_m)
        )
    };
    (String::from("Sea level"), body)
}

/// Hover text for the beam key under the link profile.
pub(crate) const BEAM_KEY_TOOLTIP: &str = "\
The shaded wedge is a simplified display beam, not a plot of imported measured cuts. It is the beam \
the stored parameters imply. Its azimuth width is where the front-to-back taper \
passes 3 dB down; its elevation width is how tall an antenna concentrating its \
rated gain into that azimuth width would have to be, and tilt aims it.
RF budgets also use any enabled vertical taper or measured elevation cut. Without an elevation response, tilt and the elevation \
beam are shown for aiming and do not change any computed loss. A beam whose \
azimuth points away from this path is drawn faintly, because the elevation cut \
drawn for it points somewhere the antenna is not covering.

The beam is drawn twice, because a profile chart cannot show both things at \
once. Its two edges run the length of the path, against the terrain, and answer \
where the beam goes — but the chart stretches height against distance, so they \
cannot be read as an angle. The small fan at each antenna is drawn at a fixed \
size in true angle, and answers how wide the beam is.";

#[derive(Debug, PartialEq)]
pub(crate) struct ClutterPlotBand {
    pub(crate) class_value: u8,
    pub(crate) points: [[f64; 2]; 4],
}

#[derive(Clone, Copy)]
pub(crate) struct ClutterPlotSample {
    pub(crate) x: f64,
    pub(crate) base: f64,
    pub(crate) clutter: f64,
    pub(crate) class_value: u8,
}

/// Build the filled clutter bands between two adjacent profile samples.
///
/// A land-cover class is a categorical sample, not a value that can be
/// interpolated into the next class. At a class boundary, give each sample its
/// half of the interval and keep its own clutter height throughout that half.
/// Otherwise a zero-height water sample next to a forest sample becomes a tall
/// blue wedge even though the underlying profile correctly says water has no
/// clutter.
pub(crate) fn clutter_plot_bands(
    left: ClutterPlotSample,
    right: ClutterPlotSample,
) -> Vec<ClutterPlotBand> {
    let clutter0 = left.clutter.max(0.0);
    let clutter1 = right.clutter.max(0.0);
    if left.class_value == right.class_value {
        return (clutter0 > 0.0 || clutter1 > 0.0)
            .then_some(ClutterPlotBand {
                class_value: left.class_value,
                points: [
                    [left.x, left.base],
                    [left.x, left.base + clutter0],
                    [right.x, right.base + clutter1],
                    [right.x, right.base],
                ],
            })
            .into_iter()
            .collect();
    }

    let midpoint_x = (left.x + right.x) * 0.5;
    let midpoint_base = (left.base + right.base) * 0.5;
    let mut bands = Vec::with_capacity(2);
    if clutter0 > 0.0 {
        bands.push(ClutterPlotBand {
            class_value: left.class_value,
            points: [
                [left.x, left.base],
                [left.x, left.base + clutter0],
                [midpoint_x, midpoint_base + clutter0],
                [midpoint_x, midpoint_base],
            ],
        });
    }
    if clutter1 > 0.0 {
        bands.push(ClutterPlotBand {
            class_value: right.class_value,
            points: [
                [midpoint_x, midpoint_base],
                [midpoint_x, midpoint_base + clutter1],
                [right.x, right.base + clutter1],
                [right.x, right.base],
            ],
        });
    }
    bands
}
