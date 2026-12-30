//! Supplemental microwave margin study. No implicit change to routing or
//! terrain-model validity when exploring a different carrier.
mod gas;
mod grid;
pub use grid::RainMap;
mod rain;
mod spectrum;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Weather {
    /// One-minute rainfall rate exceeded 0.01% of the year, mm/h.
    pub r001: f64,
    pub target_percent: f64,
    pub temperature_c: f64,
    pub dry_hpa: f64,
    pub vapour_g_m3: f64,
    pub tilt_deg: f64,
}
impl Default for Weather {
    fn default() -> Self {
        Self {
            r001: 25.,
            target_percent: 99.99,
            temperature_c: 15.,
            dry_hpa: 1013.25,
            vapour_g_m3: 7.5,
            tilt_deg: 0.,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Path {
    pub ghz: f64,
    pub length_km: f64,
    pub elevation_deg: f64,
    /// Margin before subtracting the two weather terms.
    pub clear_margin_db: f64,
}
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Availability {
    Below99,
    Estimate(f64),
    AtLeast99999,
}
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Losses {
    pub specific_rain_db_km: f64,
    pub effective_rain_km: f64,
    pub rain_db: f64,
    pub gas_db: f64,
    pub remaining_db: f64,
    pub availability: Availability,
}
impl Path {
    /// Evaluable on a worker with no file or network access. Reject extrapolation
    /// outside the terrestrial P.530-19 recommendation's stated range.
    pub fn evaluate(self, w: Weather) -> Result<Losses, &'static str> {
        if !(self.ghz > 5. && self.ghz <= 175.)
            || !(self.length_km > 0. && self.length_km <= 60.)
            || !(-90.0..=90.).contains(&self.elevation_deg)
            || !self.clear_margin_db.is_finite()
        {
            return Err(
                "Choose a terrestrial path over 5 through 175 GHz, at most 60 km, with a finite pre-weather margin.",
            );
        }
        if !(99.0..=99.999).contains(&w.target_percent)
            || !(0.0..=500.).contains(&w.r001)
            || !(-90.0..=90.).contains(&w.tilt_deg)
            || !(-80.0..=60.).contains(&w.temperature_c)
            || !(100.0..=1100.).contains(&w.dry_hpa)
            || !(0.0..=100.).contains(&w.vapour_g_m3)
        {
            return Err("Check the weather, polarization and availability settings.");
        }
        let model = rain::Model::new(self.ghz, self.length_km, self.elevation_deg, w);
        let gas_db = gas::specific(self.ghz, w) * self.length_km;
        let rain_db = model.fade(100. - w.target_percent);
        if ![gas_db, rain_db, model.effective_km]
            .iter()
            .all(|x| x.is_finite() && *x >= 0.)
        {
            return Err("Weather model is undefined on this path.");
        }
        let margin = self.clear_margin_db - gas_db;
        // Invert the annual exceedance curve only within 0.001% to 1%.
        // Keep the endpoint bounds explicit rather than claiming 100%.
        let availability = if margin < model.fade(1.) {
            Availability::Below99
        } else if margin >= model.fade(0.001) {
            Availability::AtLeast99999
        } else {
            let (mut low, mut high) = (0.001, 1.);
            for _ in 0..32 {
                let p = 0.5 * (low + high);
                if model.fade(p) > margin {
                    low = p;
                } else {
                    high = p;
                }
            }
            Availability::Estimate(100. - high)
        };
        Ok(Losses {
            specific_rain_db_km: model.gamma,
            effective_rain_km: model.effective_km,
            rain_db,
            gas_db,
            remaining_db: margin - rain_db,
            availability,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn target_and_inverse_agree_and_bound_extremes() {
        let mut path = Path {
            ghz: 20.,
            length_km: 10.,
            elevation_deg: 0.,
            clear_margin_db: 0.,
        };
        let w = Weather {
            target_percent: 99.9,
            ..Default::default()
        };
        let loss = path.evaluate(w).unwrap();
        assert_eq!(loss.availability, Availability::Below99);
        path.clear_margin_db = loss.gas_db + loss.rain_db;
        let Availability::Estimate(p) = path.evaluate(w).unwrap().availability else {
            panic!()
        };
        assert!((p - 99.9).abs() < 1e-8);
        let dry = path.evaluate(Weather { r001: 0., ..w }).unwrap();
        assert_eq!(dry.rain_db, 0.);
        assert_eq!(dry.availability, Availability::AtLeast99999);
        for ghz in [5., 175.1, f64::NAN] {
            assert!(Path { ghz, ..path }.evaluate(w).is_err());
        }
        assert!(
            path.evaluate(Weather {
                r001: f64::INFINITY,
                ..w
            })
            .is_err()
        );
        assert!(
            Path {
                length_km: 60.1,
                ..path
            }
            .evaluate(w)
            .is_err()
        );
    }
}
