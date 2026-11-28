//! Signal-quality bands and discrete or smoothly blended coverage colours.
//!
//! One set of cut points serves both jobs. They were previously duplicated —
//! once to classify a cell for the population breakdown, and once to colour it on
//! the map — which meant a threshold change had to be made twice and the two
//! could disagree about a cell sitting exactly on a boundary.
//!
//! Lives at the crate root because coverage colouring is not a user-interface
//! concern: the same colours are written into exported rasters and into a
//! headless caller's results, neither of which involves a window.

/// Stored alpha of a full-strength RF coverage fill.
pub(crate) const STANDARD_COVERAGE_ALPHA: u8 = 255;

pub(crate) const MISSING_TERRAIN_RGBA: (u8, u8, u8, u8) = (140, 80, 200, 180);

pub(crate) fn redundancy_color_rgba(count: usize) -> (u8, u8, u8, u8) {
    match count {
        0 => (255, 0, 0, STANDARD_COVERAGE_ALPHA),
        1 => (255, 255, 0, STANDARD_COVERAGE_ALPHA),
        2 => (255, 165, 0, STANDARD_COVERAGE_ALPHA),
        _ => (0, 200, 0, STANDARD_COVERAGE_ALPHA),
    }
}

/// Which band a cell's fade margin falls in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignalBand {
    Good,
    Fair,
    Marginal,
    Poor,
}

impl SignalBand {
    pub const ALL: [Self; 4] = [Self::Good, Self::Fair, Self::Marginal, Self::Poor];

    pub fn label(self) -> &'static str {
        match self {
            Self::Good => "Good",
            Self::Fair => "Fair",
            Self::Marginal => "Marginal",
            Self::Poor => "Poor",
        }
    }

    /// The colour this band paints, without an alpha channel.
    ///
    /// Callers add their own opacity; the map and the exported rasters use
    /// different ones.
    pub fn rgb(self) -> (u8, u8, u8) {
        match self {
            Self::Good => (0, 200, 0),
            Self::Fair => (200, 200, 0),
            Self::Marginal => (255, 100, 0),
            Self::Poor => (200, 0, 0),
        }
    }
}

/// The band a cell falls in.
///
/// The cut points are asymmetric, deliberately: a cell exactly at the marginal
/// threshold is *not* marginal, while a cell exactly at the fair or good
/// threshold does earn that band. Bands are exclusive, so summing over them
/// never counts a cell twice.
///
/// `snr_db` is the cell's fade margin in dB and the thresholds are in the same unit. A NaN
/// margin fails every comparison and lands in `Poor`.
pub fn signal_band(snr_db: f64, snr_good: f64, snr_fair: f64, snr_marginal: f64) -> SignalBand {
    if snr_db >= snr_good {
        SignalBand::Good
    } else if snr_db >= snr_fair {
        SignalBand::Fair
    } else if snr_db > snr_marginal {
        SignalBand::Marginal
    } else {
        SignalBand::Poor
    }
}

/// The discrete colour a cell paints at `snr_db`, with `alpha` applied.
pub fn band_color_rgba(
    snr_db: f64,
    snr_good: f64,
    snr_fair: f64,
    snr_marginal: f64,
    alpha: u8,
) -> (u8, u8, u8, u8) {
    let band = signal_band(snr_db, snr_good, snr_fair, snr_marginal);
    let (red, green, blue) = band.rgb();
    (red, green, blue, alpha)
}

/// Coverage display settings. Classification remains discrete for statistics
/// and filters even when the map interpolates between these colour anchors.
#[derive(Clone, Copy, Debug)]
pub struct CoverageColorScale {
    pub good: f64,
    pub fair: f64,
    pub marginal: f64,
    pub smooth: bool,
}

impl CoverageColorScale {
    /// Colour for a fade margin in dB. Falls back to the discrete bands when smoothing is off,
    /// the margin or any threshold is non-finite, or the thresholds are not ordered
    /// good >= fair >= marginal.
    pub fn color_rgba(self, margin_db: f64, alpha: u8) -> (u8, u8, u8, u8) {
        if !self.smooth
            || !margin_db.is_finite()
            || !self.good.is_finite()
            || !self.fair.is_finite()
            || !self.marginal.is_finite()
            || self.good < self.fair
            || self.fair < self.marginal
        {
            return band_color_rgba(margin_db, self.good, self.fair, self.marginal, alpha);
        }

        let (low, high, low_db, high_db) = if margin_db >= self.good {
            let (r, g, b) = SignalBand::Good.rgb();
            return (r, g, b, alpha);
        } else if margin_db >= self.fair {
            (SignalBand::Fair, SignalBand::Good, self.fair, self.good)
        } else if margin_db >= self.marginal {
            (
                SignalBand::Marginal,
                SignalBand::Fair,
                self.marginal,
                self.fair,
            )
        } else {
            // There is no configurable Poor cut point. Saturate at red 10 dB
            // below Marginal, keeping the three configured anchors exact.
            (
                SignalBand::Poor,
                SignalBand::Marginal,
                self.marginal - 10.0,
                self.marginal,
            )
        };
        // Equal cut points are skipped by the comparisons above; no interval
        // selected here has zero width, including when all three are equal.
        let fraction = ((margin_db - low_db) / (high_db - low_db)).clamp(0.0, 1.0);
        let (red, green, blue) = perceptual_blend(low, high, fraction);
        (red, green, blue, alpha)
    }
}

type Rgb = (u8, u8, u8);
/// Lookup resolution per ramp segment.
const COLOR_RAMP_STEPS: usize = 1_024;

/// Colour `fraction` (0..=1) of the way from `low` to `high`, where the pair must be one of the
/// three adjacent band pairs; any other pair returns `low`'s colour.
fn perceptual_blend(low: SignalBand, high: SignalBand, fraction: f64) -> Rgb {
    // Three shared ramps occupy about 9 KiB. Conversion happens once on the
    // coverage worker; each cell thereafter does a lookup, and drawing still
    // uses its stored RGBA. Sample more finely than the output's 8-bit channels.
    static RAMPS: std::sync::OnceLock<[[Rgb; COLOR_RAMP_STEPS + 1]; 3]> =
        std::sync::OnceLock::new();
    let segment = match (low, high) {
        (SignalBand::Poor, SignalBand::Marginal) => 0,
        (SignalBand::Marginal, SignalBand::Fair) => 1,
        (SignalBand::Fair, SignalBand::Good) => 2,
        _ => return low.rgb(),
    };
    let ramps = RAMPS.get_or_init(|| {
        let bands = [
            SignalBand::Poor,
            SignalBand::Marginal,
            SignalBand::Fair,
            SignalBand::Good,
        ];
        std::array::from_fn(|segment| {
            let low_rgb = bands[segment].rgb();
            let high_rgb = bands[segment + 1].rgb();
            let low_lab = srgb_to_oklab(low_rgb);
            let high_lab = srgb_to_oklab(high_rgb);
            std::array::from_fn(|step| {
                // Keep the configured palette anchors byte-for-byte exact.
                if step == 0 {
                    return low_rgb;
                }
                if step == COLOR_RAMP_STEPS {
                    return high_rgb;
                }
                let t = step as f64 / COLOR_RAMP_STEPS as f64;
                oklab_to_srgb(std::array::from_fn(|channel| {
                    low_lab[channel] + (high_lab[channel] - low_lab[channel]) * t
                }))
            })
        })
    });
    ramps[segment][(fraction * COLOR_RAMP_STEPS as f64).round() as usize]
}

// Oklab matrices and the sRGB transfer functions:
// https://bottosson.github.io/posts/oklab/
// Interpolate in Oklab rather than gamma-encoded bytes, whose darker mixes
// can exaggerate contrast with the orange and yellow anchors.
fn srgb_to_oklab((red, green, blue): Rgb) -> [f64; 3] {
    let [r, g, b] = [red, green, blue].map(|channel| {
        let value = f64::from(channel) / 255.0;
        if value <= 0.04045 {
            value / 12.92
        } else {
            ((value + 0.055) / 1.055).powf(2.4)
        }
    });
    let l = (0.4122214708 * r + 0.5363325363 * g + 0.0514459929 * b).cbrt();
    let m = (0.2119034982 * r + 0.6806995451 * g + 0.1073969566 * b).cbrt();
    let s = (0.0883024619 * r + 0.2817188376 * g + 0.6299787005 * b).cbrt();
    [
        0.2104542553 * l + 0.7936177850 * m - 0.0040720468 * s,
        1.9779984951 * l - 2.4285922050 * m + 0.4505937099 * s,
        0.0259040371 * l + 0.7827717662 * m - 0.8086757660 * s,
    ]
}

fn oklab_to_srgb([lightness, a, b]: [f64; 3]) -> Rgb {
    let l = (lightness + 0.3963377774 * a + 0.2158037573 * b).powi(3);
    let m = (lightness - 0.1055613458 * a - 0.0638541728 * b).powi(3);
    let s = (lightness - 0.0894841775 * a - 1.2914855480 * b).powi(3);
    let [red, green, blue] = [
        4.0767416621 * l - 3.3077115913 * m + 0.2309699292 * s,
        -1.2684380046 * l + 2.6097574011 * m - 0.3413193965 * s,
        -0.0041960863 * l - 0.7034186147 * m + 1.7076147010 * s,
    ]
    .map(|value| {
        let value = value.clamp(0.0, 1.0);
        let encoded = if value <= 0.0031308 {
            12.92 * value
        } else {
            1.055 * value.powf(1.0 / 2.4) - 0.055
        };
        (encoded * 255.0).round() as u8
    });
    (red, green, blue)
}

#[cfg(test)]
mod tests {
    use super::*;

    const GOOD: f64 = 20.0;
    const FAIR: f64 = 10.0;
    const MARGINAL: f64 = 0.0;

    fn smooth_scale() -> CoverageColorScale {
        CoverageColorScale {
            good: GOOD,
            fair: FAIR,
            marginal: MARGINAL,
            smooth: true,
        }
    }

    #[test]
    fn smooth_colors_interpolate_perceptually_and_preserve_opacity() {
        let scale = smooth_scale();
        for (margin, expected) in [
            (-20.0, (200, 0, 0, 150)),
            (-10.0, (200, 0, 0, 150)),
            (-5.0, (228, 63, 0, 150)),
            (0.0, (255, 100, 0, 150)),
            (5.0, (233, 155, 0, 150)),
            (10.0, (200, 200, 0, 150)),
            (15.0, (137, 201, 0, 150)),
            (20.0, (0, 200, 0, 150)),
            (30.0, (0, 200, 0, 150)),
        ] {
            assert_eq!(scale.color_rgba(margin, 150), expected, "{margin} dB");
        }
        assert_eq!(scale.color_rgba(15.0, 37), (137, 201, 0, 37));
    }

    #[test]
    fn disabling_smoothing_restores_the_original_band_boundaries() {
        let scale = CoverageColorScale {
            smooth: false,
            ..smooth_scale()
        };
        for (margin, expected) in [
            (0.0, (200, 0, 0, 150)),
            (0.01, (255, 100, 0, 150)),
            (9.99, (255, 100, 0, 150)),
            (10.0, (200, 200, 0, 150)),
            (19.99, (200, 200, 0, 150)),
            (20.0, (0, 200, 0, 150)),
        ] {
            assert_eq!(scale.color_rgba(margin, 150), expected);
        }
    }

    #[test]
    fn smooth_colors_follow_custom_thresholds() {
        let scale = CoverageColorScale {
            good: 35.0,
            fair: 15.0,
            marginal: -5.0,
            smooth: true,
        };
        assert_eq!(scale.color_rgba(25.0, 150), (137, 201, 0, 150));
        assert_eq!(scale.color_rgba(5.0, 150), (233, 155, 0, 150));
        assert_eq!(scale.color_rgba(-15.0, 150), (200, 0, 0, 150));
    }

    #[test]
    fn smooth_colors_handle_equal_thresholds_and_invalid_data() {
        let equal = CoverageColorScale {
            good: 10.0,
            fair: 10.0,
            marginal: 10.0,
            smooth: true,
        };
        assert_eq!(equal.color_rgba(10.0, 150), (0, 200, 0, 150));
        assert_eq!(equal.color_rgba(5.0, 150), (228, 63, 0, 150));
        assert_eq!(smooth_scale().color_rgba(f64::NAN, 150), (200, 0, 0, 150));
        assert_eq!(
            smooth_scale().color_rgba(f64::INFINITY, 150),
            (0, 200, 0, 150)
        );
        assert_eq!(
            smooth_scale().color_rgba(f64::NEG_INFINITY, 150),
            (200, 0, 0, 150)
        );
        let reversed = CoverageColorScale {
            good: 0.0,
            fair: 10.0,
            ..smooth_scale()
        };
        assert_eq!(reversed.color_rgba(5.0, 150), (0, 200, 0, 150));
    }

    #[test]
    fn smooth_ramps_keep_the_anchor_colors_continuous_at_distinct_thresholds() {
        for (margin, expected) in [
            (0.0, (255, 100, 0, 150)),
            (10.0, (200, 200, 0, 150)),
            (20.0, (0, 200, 0, 150)),
        ] {
            for offset in [-0.001, 0.0, 0.001] {
                assert_eq!(smooth_scale().color_rgba(margin + offset, 150), expected);
            }
        }
    }

    fn band(snr_db: f64) -> Option<SignalBand> {
        Some(signal_band(snr_db, GOOD, FAIR, MARGINAL))
    }

    #[test]
    fn a_cell_on_the_good_or_fair_threshold_earns_that_band() {
        assert_eq!(band(GOOD), Some(SignalBand::Good));
        assert_eq!(band(FAIR), Some(SignalBand::Fair));
    }

    #[test]
    fn a_cell_exactly_on_the_marginal_threshold_is_poor_not_marginal() {
        // The asymmetry is deliberate and easy to "fix" by accident.
        assert_eq!(band(MARGINAL), Some(SignalBand::Poor));
        assert_eq!(band(MARGINAL + 0.01), Some(SignalBand::Marginal));
    }

    /// A cell may only ever be reported once. Summing the bands separately is
    /// only a valid breakdown if no margin can land in two of them.
    #[test]
    fn the_bands_are_exclusive_so_a_cell_is_counted_once() {
        // Swept across a range at thresholds that are not the defaults, so the
        // property is tested rather than a few convenient values.
        let (good, fair, marginal) = (18.0, 7.0, -3.0);
        for step in -400..=400 {
            let snr_db = f64::from(step) * 0.1;
            let matched = SignalBand::ALL
                .iter()
                .filter(|candidate| signal_band(snr_db, good, fair, marginal) == **candidate)
                .count();
            assert_eq!(matched, 1, "{snr_db} dB matched {matched} bands");
        }
    }

    #[test]
    fn the_colour_follows_the_band_and_carries_the_requested_alpha() {
        assert_eq!(
            band_color_rgba(25.0, GOOD, FAIR, MARGINAL, 150),
            (0, 200, 0, 150)
        );
        assert_eq!(
            band_color_rgba(12.0, GOOD, FAIR, MARGINAL, 150),
            (200, 200, 0, 150)
        );
        assert_eq!(
            band_color_rgba(5.0, GOOD, FAIR, MARGINAL, 150),
            (255, 100, 0, 150)
        );
        assert_eq!(
            band_color_rgba(-5.0, GOOD, FAIR, MARGINAL, 200),
            (200, 0, 0, 200)
        );
    }

    #[test]
    fn every_band_has_a_distinct_colour_and_a_label() {
        let mut seen = std::collections::HashSet::new();
        for band in SignalBand::ALL {
            assert!(seen.insert(band.rgb()), "{} reuses a colour", band.label());
            assert!(!band.label().is_empty());
        }
    }
}
