//! Presentation units. Network and engine values remain metric on disk.

pub(crate) const MAX_ANTENNA_HEIGHT_M: f64 = 1_000.0;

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

    /// Edit density in the displayed unit and keep the stored value in people/km².
    pub(crate) fn density_input(
        self,
        ui: &mut egui::Ui,
        people_per_square_km: &mut f64,
        range: std::ops::RangeInclusive<f64>,
        tooltip: impl Into<egui::WidgetText>,
    ) -> egui::Response {
        let (factor, unit) = match self {
            Self::Metric => (1.0, "people/km²"),
            Self::UsCustomary => ((Self::METERS_PER_MILE / 1_000.0).powi(2), "people/mi²"),
        };
        let previous = *people_per_square_km * factor;
        let mut shown = previous;
        let response = crate::app::ui::numeric_field(
            ui,
            "Reference density",
            crate::app::ui::number_input(
                &mut shown,
                *range.start() * factor..=*range.end() * factor,
                10.0,
                unit,
            ),
            tooltip,
        );
        if shown != previous {
            *people_per_square_km = shown / factor;
        }
        response
    }
}

/// Bounds shared by Coverage, Node Editor, Bulk Edit, and Site Finder.
pub(crate) const COVERAGE_RANGE_M: std::ops::RangeInclusive<f64> = 100.0..=500_000.0;

/// Edit a distance stored in meters using km or mi. Convert the bounds without rounding them.
pub(crate) fn distance_input(
    ui: &mut egui::Ui,
    units: UnitSystem,
    meters: &mut f64,
    range_m: std::ops::RangeInclusive<f64>,
    caption: &str,
    tooltip: impl Into<egui::WidgetText>,
) -> egui::Response {
    let previous = units.distance_unit(*meters);
    let mut shown = previous;
    let range = units.distance_unit(*range_m.start())..=units.distance_unit(*range_m.end());
    let response = crate::app::ui::numeric_field(
        ui,
        caption,
        crate::app::ui::number_input(&mut shown, range, 0.01, units.long_unit()),
        tooltip,
    );
    if shown != previous {
        *meters = units
            .meters_from_long_unit(shown)
            .clamp(*range_m.start(), *range_m.end());
    }
    response
}

/// Edit a height or a short distance in m or ft. The drag speed is independent of the bounds.
pub(crate) fn height_input(
    ui: &mut egui::Ui,
    units: UnitSystem,
    meters: &mut f64,
    range_m: std::ops::RangeInclusive<f64>,
    caption: &str,
    metric_speed: f64,
    tooltip: impl Into<egui::WidgetText>,
) -> egui::Response {
    let previous = units.height_unit(*meters);
    let mut shown = previous;
    let range = units.height_unit(*range_m.start())..=units.height_unit(*range_m.end());
    let response = crate::app::ui::numeric_field(
        ui,
        caption,
        crate::app::ui::number_input(
            &mut shown,
            range,
            units.height_unit(metric_speed),
            units.short_unit(),
        ),
        tooltip,
    );
    if shown != previous {
        *meters = units
            .meters_from_short_unit(shown)
            .clamp(*range_m.start(), *range_m.end());
    }
    response
}

#[cfg(test)]
mod tests {
    use super::{MAX_ANTENNA_HEIGHT_M, UnitSystem};
    use crate::app::test_frame::RunTestFrame;

    #[test]
    fn antenna_height_entry_accepts_tall_masts_and_caps_at_one_kilometer() {
        for (units, lower_m, typed, expected_m) in [
            (UnitSystem::UsCustomary, 1.0, "400", 121.92),
            (UnitSystem::Metric, 1.0, "1000", 1000.0),
            (UnitSystem::Metric, 1.0, "1100", 1000.0),
            (UnitSystem::UsCustomary, 1.0, "3.3", 1.00584),
            (UnitSystem::Metric, 0.1, "0.1", 0.1),
        ] {
            let ctx = egui::Context::default();
            let mut meters = 6.0;
            let mut frame = |events| {
                ctx.run_test_frame(
                    egui::RawInput {
                        events,
                        ..Default::default()
                    },
                    |ui| {
                        super::height_input(
                            ui,
                            units,
                            &mut meters,
                            lower_m..=MAX_ANTENNA_HEIGHT_M,
                            "",
                            1.0,
                            "Antenna height",
                        );
                    },
                )
            };
            let output = frame(Vec::new());
            let suffix = format!(" {}", units.short_unit());
            let pos = output
                .shapes
                .iter()
                .find_map(|shape| match &shape.shape {
                    egui::Shape::Text(text) if text.galley.text().ends_with(&suffix) => {
                        Some(text.pos + text.galley.size() * 0.5)
                    }
                    _ => None,
                })
                .expect("numeric antenna height is visible");
            for pressed in [true, false] {
                frame(vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ]);
            }
            frame(vec![egui::Event::Text(typed.into())]);
            frame(vec![egui::Event::Key {
                key: egui::Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }]);
            assert!(
                (meters - expected_m).abs() < 1e-9,
                "{typed} {} was stored as {meters} m",
                units.short_unit()
            );
        }
    }

    #[test]
    fn numeric_fields_keep_exact_customary_values_when_rendered() {
        let mut resolution_m = UnitSystem::UsCustomary.meters_from_short_unit(50.0);
        let mut radius_m = UnitSystem::UsCustomary.meters_from_long_unit(3.0);
        let ctx = egui::Context::default();
        let _ = ctx.run_test_frame(egui::RawInput::default(), |ui| {
            super::height_input(
                ui,
                UnitSystem::UsCustomary,
                &mut resolution_m,
                1.0..=1_000.0,
                "Global Hex Resolution",
                1.0,
                "Size of the coverage map hexagons.",
            );
            super::distance_input(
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
    fn drawing_a_numeric_field_never_edits_its_value() {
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
            for (height_caption, distance_caption) in
                [("Global Hex Resolution", "Node Coverage Radius"), ("", "")]
            {
                let _ = ctx.run_test_frame(egui::RawInput::default(), |ui| {
                    let height = super::height_input(
                        ui,
                        UnitSystem::UsCustomary,
                        &mut resolution_m,
                        1.0..=1_000.0,
                        height_caption,
                        1.0,
                        "Size of the coverage map hexagons.",
                    );
                    let distance = super::distance_input(
                        ui,
                        UnitSystem::UsCustomary,
                        &mut radius_m,
                        100.0..=500_000.0,
                        distance_caption,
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
                let resp = UnitSystem::UsCustomary.density_input(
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
