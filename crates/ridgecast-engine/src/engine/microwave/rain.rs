//! Liquid rain on a terrestrial line of sight, ITU-R P.838-3 and P.530-19.
use super::Weather;

/// P.838 Tables 1–4. Fit log10(k) and alpha independently to log10(f GHz).
fn coefficients(f: f64, projection: f64) -> (f64, f64) {
    let x = f.log10();
    let fit = |m: f64, b: f64, terms: &[[f64; 3]]| {
        m * x
            + b
            + terms
                .iter()
                .map(|&[a, center, width]| a * (-((x - center) / width).powi(2)).exp())
                .sum::<f64>()
    };
    let kh = 10f64.powf(fit(
        -0.18961,
        0.71147,
        &[
            [-5.33980, -0.10008, 1.13098],
            [-0.35351, 1.26970, 0.45400],
            [-0.23789, 0.86036, 0.15354],
            [-0.94158, 0.64552, 0.16817],
        ],
    ));
    let kv = 10f64.powf(fit(
        -0.16398,
        0.63297,
        &[
            [-3.80595, 0.56934, 0.81061],
            [-3.44965, -0.22911, 0.51059],
            [-0.39902, 0.73042, 0.11899],
            [0.50167, 1.07319, 0.27195],
        ],
    ));
    let ah = fit(
        0.67849,
        -1.95537,
        &[
            [-0.14318, 1.82442, -0.55187],
            [0.29591, 0.77564, 0.19822],
            [0.32177, 0.63773, 0.13164],
            [-5.37610, -0.96230, 1.47828],
            [16.1721, -3.29980, 3.43990],
        ],
    );
    let av = fit(
        -0.053739,
        0.83433,
        &[
            [-0.07771, 2.33840, -0.76284],
            [0.56727, 0.95545, 0.54039],
            [-0.20238, 1.14520, 0.26809],
            [-48.2991, 0.791669, 0.116226],
            [48.5833, 0.791459, 0.116479],
        ],
    );
    // The polarization combination weights alpha by k (equations 4–5).
    let combine = |h: f64, v: f64| 0.5 * (h + v + (h - v) * projection);
    let k = combine(kh, kv);
    (k, combine(kh * ah, kv * av) / k)
}

pub(super) struct Model {
    pub gamma: f64,
    pub effective_km: f64,
    c0: f64,
}
impl Model {
    pub fn new(f: f64, km: f64, elevation_deg: f64, w: Weather) -> Self {
        let projection =
            elevation_deg.to_radians().cos().powi(2) * (2. * w.tilt_deg.to_radians()).cos();
        let (k, alpha) = coefficients(f, projection);
        let gamma = k * w.r001.powf(alpha);
        // P.530-19 equation 32 limits only the arguments of the distance
        // factor. The actual distance and rainfall still enter equation 33.
        let d = km.min(30.);
        let inverse =
            0.477 * d.powf(0.633) * w.r001.max(3.).powf(0.073 * alpha) * f.max(6.).powf(0.123)
                - 10.579 * (1. - (-0.024 * d).exp());
        Self {
            gamma,
            effective_km: km / inverse,
            c0: 0.12 + 0.4 * (f / 10.).log10().max(0.).powf(0.8),
        }
    }
    /// p is an annual exceedance percentage, not a fraction. Equation 33
    /// defines the reference point directly. Equations 34–36 fit other p.
    pub fn fade(&self, p: f64) -> f64 {
        let reference = self.effective_km * self.gamma;
        if (p - 0.01).abs() < 1e-10 {
            return reference;
        }
        let c = self.c0;
        let c1 = 0.07f64.powf(c) * 0.12f64.powf(1. - c);
        let c2 = 0.855 * c + 0.546 * (1. - c);
        let c3 = 0.139 * c + 0.043 * (1. - c);
        reference * c1 * p.powf(-(c2 + c3 * p.log10()))
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn table_five_linear_polarizations() {
        for (f, kh, ah, kv, av) in [
            (10., 0.01217, 1.2571, 0.01129, 1.2156),
            (20., 0.09164, 1.0568, 0.09611, 0.9847),
            (40., 0.4431, 0.8673, 0.4274, 0.8421),
        ] {
            for (projection, k, a) in [(1., kh, ah), (-1., kv, av)] {
                let (actual, exponent) = coefficients(f, projection);
                assert!(
                    (actual - k).abs() < 0.000051 && (exponent - a).abs() < 0.000051,
                    "{f} {projection} {actual} {exponent}"
                );
            }
        }
    }
    #[test]
    fn reference_fade_uses_effective_length() {
        // Independent substitution of P.838 Table 5 rounded coefficients
        // for 20 GHz horizontal, 10 km, 25 mm/h into P.530 equations 32–33.
        let m = Model::new(20., 10., 0., Weather::default());
        assert!((m.effective_km - 6.49644).abs() < 0.003);
        assert!((m.fade(0.01) - 17.86915).abs() < 0.01);
        assert!(m.fade(0.001) > m.fade(0.01) && m.fade(0.01) > m.fade(1.));
    }
}
