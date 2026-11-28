//! Presentation units. Network and engine values remain metric on disk.

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum UnitSystem {
    #[default]
    Metric,
    UsCustomary,
}

impl UnitSystem {
    pub(crate) const METERS_PER_FOOT: f64 = 0.3048;
    pub(crate) const METERS_PER_MILE: f64 = 1_609.344;

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Metric => "Metric",
            Self::UsCustomary => "US customary",
        }
    }

    /// Whether heights lead with feet, for compact labels built outside this module.
    pub(crate) fn prefers_feet(self) -> bool {
        self == Self::UsCustomary
    }

    /// Height with both unit systems, the selected one first, e.g. `10.0 ft (3.0 m)`.
    pub(crate) fn height(self, meters: f64) -> String {
        match self {
            Self::Metric => format!("{meters:.1} m ({:.1} ft)", meters / Self::METERS_PER_FOOT),
            Self::UsCustomary => {
                format!("{:.1} ft ({meters:.1} m)", meters / Self::METERS_PER_FOOT)
            }
        }
    }

    /// Two-line whole-number elevation for tight plot labels; empty for non-finite input.
    pub(crate) fn stacked_elevation(self, meters: f64) -> String {
        if !meters.is_finite() {
            return String::new();
        }
        let m = meters.round();
        // `-0.0 == 0.0`, so this maps negative zero to positive and avoids printing "-0".
        let m = if m == -0.0 { 0.0 } else { m };
        let ft = (meters / Self::METERS_PER_FOOT).round();
        let ft = if ft == -0.0 { 0.0 } else { ft };
        match self {
            Self::Metric => format!("{m:.0} m\n({ft:.0} ft)"),
            Self::UsCustomary => format!("{ft:.0} ft\n({m:.0} m)"),
        }
    }

    /// Each half switches scale independently (m to km at 1 km, ft to mi at 1 mile), so the two
    /// halves of the string can use different magnitudes.
    pub(crate) fn distance(self, meters: f64) -> String {
        let metric = if meters.abs() < 1_000.0 {
            format!("{meters:.0} m")
        } else {
            format!("{:.2} km", meters / 1_000.0)
        };
        let customary = if meters.abs() < Self::METERS_PER_MILE {
            format!("{:.0} ft", meters / Self::METERS_PER_FOOT)
        } else {
            format!("{:.2} mi", meters / Self::METERS_PER_MILE)
        };
        match self {
            Self::Metric => format!("{metric} ({customary})"),
            Self::UsCustomary => format!("{customary} ({metric})"),
        }
    }

    /// Like `distance` but always km/mi, for ranges where feet and meters are noise.
    pub(crate) fn long_distance(self, meters: f64) -> String {
        let km = meters / 1_000.0;
        let mi = meters / Self::METERS_PER_MILE;
        match self {
            Self::Metric => format!("{km:.2} km ({mi:.2} mi)"),
            Self::UsCustomary => format!("{mi:.2} mi ({km:.2} km)"),
        }
    }

    /// Meters converted to the long display unit (km or mi).
    pub(crate) fn distance_unit(self, meters: f64) -> f64 {
        match self {
            Self::Metric => meters / 1_000.0,
            Self::UsCustomary => meters / Self::METERS_PER_MILE,
        }
    }

    pub(crate) fn meters_from_long_unit(self, value: f64) -> f64 {
        match self {
            Self::Metric => value * 1_000.0,
            Self::UsCustomary => value * Self::METERS_PER_MILE,
        }
    }

    pub(crate) fn long_unit(self) -> &'static str {
        match self {
            Self::Metric => "km",
            Self::UsCustomary => "mi",
        }
    }

    pub(crate) fn short_unit(self) -> &'static str {
        match self {
            Self::Metric => "m",
            Self::UsCustomary => "ft",
        }
    }

    /// Meters converted to the short display unit (m or ft).
    pub(crate) fn height_unit(self, meters: f64) -> f64 {
        match self {
            Self::Metric => meters,
            Self::UsCustomary => meters / Self::METERS_PER_FOOT,
        }
    }

    pub(crate) fn meters_from_short_unit(self, value: f64) -> f64 {
        match self {
            Self::Metric => value,
            Self::UsCustomary => value * Self::METERS_PER_FOOT,
        }
    }

    /// Drag value over a height stored in meters, shown in m or ft with `suffix` after the
    /// unit (e.g. `" offset"`). `meters` changes only when the user edits it.
    pub(crate) fn height_drag(
        self,
        ui: &mut egui::Ui,
        meters: &mut f64,
        range_m: std::ops::RangeInclusive<f64>,
        suffix: &str,
    ) -> egui::Response {
        let mut shown = self.height_unit(*meters);
        let response = ui.add(
            crate::app::ui::drag_value(&mut shown)
                .range(self.height_unit(*range_m.start())..=self.height_unit(*range_m.end()))
                .suffix(format!(" {}{suffix}", self.short_unit())),
        );
        if response.changed() {
            *meters = self.meters_from_short_unit(shown);
        }
        response
    }

    /// Like [`Self::height_drag`] for a distance stored in meters, shown in km or mi.
    pub(crate) fn distance_drag(
        self,
        ui: &mut egui::Ui,
        meters: &mut f64,
        range_m: std::ops::RangeInclusive<f64>,
        suffix: &str,
    ) -> egui::Response {
        let mut shown = self.distance_unit(*meters);
        let response = ui.add(
            crate::app::ui::drag_value(&mut shown)
                .range(self.distance_unit(*range_m.start())..=self.distance_unit(*range_m.end()))
                .suffix(format!(" {}{suffix}", self.long_unit())),
        );
        if response.changed() {
            *meters = self.meters_from_long_unit(shown);
        }
        response
    }

    pub(crate) fn area(self, square_kilometers: f64) -> String {
        let square_miles = square_kilometers * (1_000.0 / Self::METERS_PER_MILE).powi(2);
        match self {
            Self::Metric => format!("{square_kilometers:.2} km² ({square_miles:.2} mi²)"),
            Self::UsCustomary => format!("{square_miles:.2} mi² ({square_kilometers:.2} km²)"),
        }
    }

    pub(crate) fn area_unit(self, square_kilometers: f64) -> f64 {
        match self {
            Self::Metric => square_kilometers,
            Self::UsCustomary => square_kilometers * (1_000.0 / Self::METERS_PER_MILE).powi(2),
        }
    }

    pub(crate) fn square_kilometers_from_area_unit(self, displayed: f64) -> f64 {
        match self {
            Self::Metric => displayed,
            Self::UsCustomary => displayed / (1_000.0 / Self::METERS_PER_MILE).powi(2),
        }
    }

    pub(crate) fn attenuation(self, db_per_meter: f64) -> String {
        let db_per_foot = db_per_meter * Self::METERS_PER_FOOT;
        match self {
            Self::Metric => format!("{db_per_meter:.2} dB/m ({db_per_foot:.2} dB/ft)"),
            Self::UsCustomary => format!("{db_per_foot:.2} dB/ft ({db_per_meter:.2} dB/m)"),
        }
    }

    pub(crate) fn density(self, people_per_square_km: f64) -> String {
        let people_per_square_mile =
            people_per_square_km * (Self::METERS_PER_MILE / 1_000.0).powi(2);
        match self {
            Self::Metric => format!(
                "{people_per_square_km:.0} people/km² ({people_per_square_mile:.0} people/mi²)"
            ),
            Self::UsCustomary => format!(
                "{people_per_square_mile:.0} people/mi² ({people_per_square_km:.0} people/km²)"
            ),
        }
    }

    pub(crate) fn storage_per_distance(self, mib_per_km: f64) -> String {
        let mib_per_mile = mib_per_km * Self::METERS_PER_MILE / 1_000.0;
        match self {
            Self::Metric => format!("{mib_per_km:.1} MiB/km ({mib_per_mile:.1} MiB/mi)"),
            Self::UsCustomary => format!("{mib_per_mile:.1} MiB/mi ({mib_per_km:.1} MiB/km)"),
        }
    }

    /// Population-density slider. The stored value stays in people/km²; the slider shows
    /// people/mi² for US customary and writes back only when the user edits it.
    pub(crate) fn density_slider(
        self,
        ui: &mut egui::Ui,
        people_per_square_km: &mut f64,
        range: std::ops::RangeInclusive<f64>,
        tooltip: impl Into<egui::WidgetText>,
    ) -> egui::Response {
        let factor = (Self::METERS_PER_MILE / 1_000.0).powi(2);
        let mut shown = match self {
            Self::Metric => *people_per_square_km,
            Self::UsCustomary => *people_per_square_km * factor,
        };
        let bounds = match self {
            Self::Metric => range,
            Self::UsCustomary => (*range.start() * factor)..=(*range.end() * factor),
        };
        // Drawing must never rewrite a stored value; see `drawing_a_slider_never_edits_its_value`.
        let bounds = aligned_slider_range(bounds, 100.0);
        let response = ui
            .add(
                crate::app::ui::slider(&mut shown, bounds)
                    .step_by(100.0)
                    .text(format!(
                        "Reference density · {}",
                        self.density(*people_per_square_km)
                    )),
            )
            .on_hover_text(tooltip);
        if response.changed() {
            *people_per_square_km = match self {
                Self::Metric => shown,
                Self::UsCustomary => shown / factor,
            };
        }
        response
    }
}

/// egui snaps relative to the range start, so the start must be on the step grid.
fn aligned_slider_range(
    range: std::ops::RangeInclusive<f64>,
    step: f64,
) -> std::ops::RangeInclusive<f64> {
    let first = (*range.start() / step).ceil() * step;
    let last = (*range.end() / step).floor() * step;
    if first <= last { first..=last } else { range }
}

/// Slider over a distance stored in meters, displayed in km or mi. `range_m` is in meters.
/// `meters` changes only when the user edits the slider.
pub(crate) fn distance_slider(
    ui: &mut egui::Ui,
    units: UnitSystem,
    meters: &mut f64,
    range_m: std::ops::RangeInclusive<f64>,
    caption: &str,
    tooltip: impl Into<egui::WidgetText>,
) -> egui::Response {
    let mut shown = units.distance_unit(*meters);
    let step = if meters.abs() < 500.0 { 0.01 } else { 0.1 };
    let range = aligned_slider_range(
        units.distance_unit(*range_m.start())..=units.distance_unit(*range_m.end()),
        step,
    );
    let response = ui
        .add(
            crate::app::ui::slider(&mut shown, range)
                .step_by(step)
                .text(format!(
                    "{} ({}) · {}",
                    caption,
                    units.long_unit(),
                    units.long_distance(*meters)
                )),
        )
        .on_hover_text(tooltip);
    if response.changed() {
        *meters = units.meters_from_long_unit(shown);
    }
    response
}

/// Slider over a height stored in meters, displayed in m or ft. `metric_step` applies only to
/// metric; US customary always steps by whole feet. `range_m` is in meters.
pub(crate) fn height_slider(
    ui: &mut egui::Ui,
    units: UnitSystem,
    meters: &mut f64,
    range_m: std::ops::RangeInclusive<f64>,
    caption: &str,
    metric_step: f64,
    tooltip: impl Into<egui::WidgetText>,
) -> egui::Response {
    let mut shown = units.height_unit(*meters);
    let step = if units == UnitSystem::Metric {
        metric_step
    } else {
        1.0
    };
    let range = aligned_slider_range(
        units.height_unit(*range_m.start())..=units.height_unit(*range_m.end()),
        step,
    );
    let response = ui
        .add(
            crate::app::ui::slider(&mut shown, range)
                .step_by(step)
                .text(format!(
                    "{} ({}) · {}",
                    caption,
                    units.short_unit(),
                    units.height(*meters)
                )),
        )
        .on_hover_text(tooltip);
    if response.changed() {
        *meters = units.meters_from_short_unit(shown);
    }
    response
}

#[cfg(test)]
mod tests {
    use super::UnitSystem;
    use crate::app::test_frame::RunTestFrame;

    #[test]
    fn slider_steps_are_anchored_to_round_display_values() {
        let feet = super::aligned_slider_range(
            UnitSystem::UsCustomary.height_unit(1.0)..=UnitSystem::UsCustomary.height_unit(1_000.0),
            1.0,
        );
        let miles = super::aligned_slider_range(
            UnitSystem::UsCustomary.distance_unit(100.0)
                ..=UnitSystem::UsCustomary.distance_unit(500_000.0),
            0.1,
        );
        let density = super::aligned_slider_range(
            500.0 * (UnitSystem::METERS_PER_MILE / 1_000.0).powi(2)
                ..=10_000.0 * (UnitSystem::METERS_PER_MILE / 1_000.0).powi(2),
            100.0,
        );

        assert_eq!(*feet.start(), 4.0);
        assert!((*miles.start() - 0.1).abs() < 1e-12);
        assert_eq!(*density.start(), 1_300.0);

        // egui's step_by rounds relative to the slider's lower bound.
        let egui_round =
            |typed: f64, start: f64, step: f64| start + ((typed - start) / step).round() * step;
        assert!((egui_round(50.0, *feet.start(), 1.0) - 50.0).abs() < 1e-12);
        assert!((egui_round(3.0, *miles.start(), 0.1) - 3.0).abs() < 1e-12);
    }

    #[test]
    fn sliders_keep_exact_customary_values_when_rendered() {
        let mut resolution_m = UnitSystem::UsCustomary.meters_from_short_unit(50.0);
        let mut radius_m = UnitSystem::UsCustomary.meters_from_long_unit(3.0);
        let ctx = egui::Context::default();
        let _ = ctx.run_test_frame(egui::RawInput::default(), |ui| {
            super::height_slider(
                ui,
                UnitSystem::UsCustomary,
                &mut resolution_m,
                1.0..=1_000.0,
                "Global Hex Resolution",
                1.0,
                "Size of the coverage map hexagons.",
            );
            super::distance_slider(
                ui,
                UnitSystem::UsCustomary,
                &mut radius_m,
                100.0..=500_000.0,
                "Node Coverage Radius",
                "Maximum distance to evaluate coverage around each node.",
            );
        });
        assert!((UnitSystem::UsCustomary.height_unit(resolution_m) - 50.0).abs() < 1e-12);
        assert!((UnitSystem::UsCustomary.distance_unit(radius_m) - 3.0).abs() < 1e-12);
    }

    #[test]
    fn drawing_a_slider_never_edits_its_value() {
        // The coverage panel treats `changed()` as an authored edit, and an edit
        // during startup rejects the network being reopened. Cover the metric
        // defaults, values from the old offset grid, and a display value whose
        // round trip through meters lands one ulp off the step grid.
        let ping_pong_miles = 0.1 + 8.0 * 0.1;
        let cases = [
            (50.0, 5_000.0),
            (
                UnitSystem::UsCustomary.meters_from_short_unit(50.28),
                UnitSystem::UsCustomary.meters_from_long_unit(2.96),
            ),
            (
                UnitSystem::UsCustomary.meters_from_short_unit(27.0),
                UnitSystem::UsCustomary.meters_from_long_unit(ping_pong_miles),
            ),
        ];
        let ctx = egui::Context::default();
        for (stored_resolution_m, stored_radius_m) in cases {
            let mut resolution_m = stored_resolution_m;
            let mut radius_m = stored_radius_m;
            for _ in 0..2 {
                let _ = ctx.run_test_frame(egui::RawInput::default(), |ui| {
                    let height = super::height_slider(
                        ui,
                        UnitSystem::UsCustomary,
                        &mut resolution_m,
                        1.0..=1_000.0,
                        "Global Hex Resolution",
                        1.0,
                        "Size of the coverage map hexagons.",
                    );
                    let distance = super::distance_slider(
                        ui,
                        UnitSystem::UsCustomary,
                        &mut radius_m,
                        100.0..=500_000.0,
                        "Node Coverage Radius",
                        "Maximum distance to evaluate coverage around each node.",
                    );
                    assert!(
                        !height.changed(),
                        "{stored_resolution_m} m reported an edit"
                    );
                    assert!(!distance.changed(), "{stored_radius_m} m reported an edit");
                });
            }
            assert_eq!(resolution_m, stored_resolution_m);
            assert_eq!(radius_m, stored_radius_m);
        }

        let mut offset_m = UnitSystem::UsCustomary.meters_from_short_unit(12.0);
        let mut coast_m = UnitSystem::UsCustomary.meters_from_long_unit(7.3);
        for _ in 0..2 {
            let _ = ctx.run_test_frame(egui::RawInput::default(), |ui| {
                let height = UnitSystem::UsCustomary.height_drag(
                    ui,
                    &mut offset_m,
                    -1_000.0..=1_000.0,
                    " offset",
                );
                let distance =
                    UnitSystem::UsCustomary.distance_drag(ui, &mut coast_m, 0.0..=3.0e6, "");
                assert!(
                    !height.changed() && !distance.changed(),
                    "drag reported an edit on draw"
                );
            });
        }
        assert_eq!(
            offset_m,
            UnitSystem::UsCustomary.meters_from_short_unit(12.0)
        );
        assert_eq!(coast_m, UnitSystem::UsCustomary.meters_from_long_unit(7.3));

        let mut density = 3_000.0;
        for _ in 0..2 {
            let _ = ctx.run_test_frame(egui::RawInput::default(), |ui| {
                let resp = UnitSystem::UsCustomary.density_slider(
                    ui,
                    &mut density,
                    0.0..=100_000.0,
                    "Reference density",
                );
                assert!(!resp.changed(), "density reported an edit on draw");
            });
        }
        assert_eq!(density, 3_000.0);
    }

    #[test]
    fn distances_show_selected_unit_then_equivalent() {
        assert_eq!(UnitSystem::Metric.distance(1_609.344), "1.61 km (1.00 mi)");
        assert_eq!(
            UnitSystem::UsCustomary.distance(1_609.344),
            "1.00 mi (1.61 km)"
        );
        assert_eq!(UnitSystem::UsCustomary.height(3.048), "10.0 ft (3.0 m)");
        assert_eq!(UnitSystem::Metric.long_distance(500.0), "0.50 km (0.31 mi)");
        assert_eq!(
            UnitSystem::UsCustomary.long_distance(500.0),
            "0.31 mi (0.50 km)"
        );
    }

    #[test]
    fn stacked_elevation_shows_selected_unit_on_top_without_decimals() {
        assert_eq!(
            UnitSystem::UsCustomary.stacked_elevation(200.0),
            "656 ft\n(200 m)"
        );
        assert_eq!(
            UnitSystem::Metric.stacked_elevation(200.0),
            "200 m\n(656 ft)"
        );
        assert_eq!(
            UnitSystem::UsCustomary.stacked_elevation(190.0),
            "623 ft\n(190 m)"
        );
        assert_eq!(
            UnitSystem::Metric.stacked_elevation(190.0),
            "190 m\n(623 ft)"
        );
        assert_eq!(
            UnitSystem::UsCustomary.stacked_elevation(0.0),
            "0 ft\n(0 m)"
        );
        assert_eq!(UnitSystem::Metric.stacked_elevation(0.0), "0 m\n(0 ft)");
    }

    #[test]
    fn area_density_and_per_length_readouts_follow_the_preference() {
        let units = UnitSystem::UsCustomary;
        assert_eq!(units.area(1.0), "0.39 mi² (1.00 km²)");
        assert_eq!(units.density(1_000.0), "2590 people/mi² (1000 people/km²)");
        assert_eq!(units.attenuation(1.0), "0.30 dB/ft (1.00 dB/m)");
        assert_eq!(units.storage_per_distance(1.0), "1.6 MiB/mi (1.0 MiB/km)");
    }
}
