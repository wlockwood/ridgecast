//! One session-only scenario shared by link details and the profile inspector.
use crate::engine::{
    microwave::{Availability, Losses, Path, RainMap, Weather},
    terrain::{geodesic_destination, haversine_distance_m},
};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc,
};

#[derive(Clone, Copy)]
pub(crate) struct Link {
    pub endpoints: [(f64, f64); 2],
    pub mhz: f64,
    pub margin: Option<f64>,
    pub elevation: Option<f64>,
}
impl Link {
    fn geometry(self) -> (f64, (f64, f64)) {
        let [(lat, lon), (y, x)] = self.endpoints;
        let d = haversine_distance_m(lat, lon, y, x);
        let bearing = crate::graph::models::bearing_deg(lat, lon, y, x).to_radians();
        (d / 1000., geodesic_destination(lat, lon, bearing, d / 2.))
    }
}
type Scenario = (Path, Weather);
enum Reply {
    Grid(Option<RainMap>),
    Losses(Scenario, Losses),
}
struct Job {
    cancel: Arc<AtomicBool>,
    rx: mpsc::Receiver<Result<Reply, String>>,
}
impl Drop for Job {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
    }
}
pub(crate) struct Study {
    weather: Weather,
    override_link: bool,
    ghz: f64,
    margin: f64,
    grid: Option<RainMap>,
    job: Option<Job>,
    result: Option<(Scenario, Losses)>,
    status: String,
}
impl Default for Study {
    fn default() -> Self {
        Self {
            weather: Weather::default(),
            override_link: false,
            ghz: 18.,
            margin: 20.,
            grid: None,
            job: None,
            result: None,
            status: String::new(),
        }
    }
}
impl Study {
    fn start(
        &mut self,
        ctx: &egui::Context,
        work: impl FnOnce(&AtomicBool) -> Result<Reply, String> + Send + 'static,
    ) {
        if self.job.is_some() {
            return;
        }
        let ctx = ctx.clone();
        self.status.clear();
        self.result = None;
        let (tx, rx) = mpsc::sync_channel(1);
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = cancel.clone();
        match std::thread::Builder::new()
            .name("link-weather".into())
            .spawn(move || {
                let _ = tx.send(work(&flag));
                ctx.request_repaint();
            }) {
            Ok(_) => self.job = Some(Job { rx, cancel }),
            Err(e) => self.status = e.to_string(),
        }
    }
    fn poll(&mut self) {
        let Some(job) = self.job.as_ref() else { return };
        let result = match job.rx.try_recv() {
            Err(mpsc::TryRecvError::Empty) => return,
            Err(_) => Err("Weather worker stopped.".into()),
            Ok(result) => result,
        };
        let canceled = job.cancel.load(Ordering::Acquire);
        self.job = None;
        if canceled {
            return;
        }
        match result {
            Ok(Reply::Grid(Some(grid))) => self.grid = Some(grid),
            Ok(Reply::Grid(None)) => {}
            Ok(Reply::Losses(key, loss)) => self.result = Some((key, loss)),
            Err(e) => self.status = e,
        }
    }
    pub fn show(&mut self, ui: &mut egui::Ui, link: Link, experimental: bool) {
        if !experimental {
            return;
        }
        ui.collapsing("Microwave weather (experimental)",|ui|{
            self.controls(ui,link);
        }).header_response.on_hover_text("Estimate rain fade, gas loss and annual availability for a line-of-sight path over 5 GHz. A separate scenario leaves network predictions unchanged.");
    }
    fn controls(&mut self, ui: &mut egui::Ui, link: Link) {
        self.poll();
        let (km, midpoint) = link.geometry();
        ui.small("Line of sight only · session estimate · no effect on routing");
        if self.job.is_some() {
            if ui
                .button("Cancel weather study")
                .on_hover_text("Discard the result. Dismiss the file picker if it is still open.")
                .clicked()
                && let Some(job) = &self.job
            {
                job.cancel.store(true, Ordering::Release);
            }
            return;
        }
        if !self.status.is_empty() {
            ui.label(&self.status);
        }
        let automatic = link
            .margin
            .filter(|v| v.is_finite() && link.mhz > 5000. && link.mhz <= 175000.);
        if automatic.is_some() {
            ui.checkbox(&mut self.override_link,"Use a different carrier and margin")
            .on_hover_text("Use your own pre-weather margin at another frequency. No network frequency or propagation setting changes.");
        }
        let (ghz, margin) = if let Some(margin) = automatic.filter(|_| !self.override_link) {
            (link.mhz / 1000., margin)
        } else {
            ui.small("Separate scenario · enter the available margin for this carrier before rain or gas losses.");
            number(
                ui,
                "Carrier",
                &mut self.ghz,
                5.001..=175.,
                " GHz",
                "Microwave frequency for this scenario. Verify the supplied budget applies at this frequency.",
            );
            number(
                ui,
                "Margin",
                &mut self.margin,
                -300.0..=300.,
                " dB",
                "Received signal minus the required receiver level, before rain or gas attenuation.",
            );
            (self.ghz, self.margin)
        };
        let elevation_deg = link.elevation.unwrap_or_default();
        let path = Path {
            ghz,
            length_km: km / elevation_deg.to_radians().cos(),
            elevation_deg,
            clear_margin_db: margin,
        };
        if link.elevation.is_none() {
            ui.small("Level path assumed here. Open Link Profile for the path angle.");
        }
        ui.label(format!(
            "{ghz:.3} GHz · {:.3} km · {margin:.2} dB initial",
            path.length_km
        ));
        if self.grid.is_none() {
            number(
                ui,
                "R0.01",
                &mut self.weather.r001,
                0.0..=500.,
                " mm/h",
                "One-minute rain rate exceeded 0.01% of an average year. The initial 25 mm/h is illustrative.",
            );
            if ui.button("Load P.837 grid…").on_hover_text("Choose the uncompressed 1,441 × 2,881 R0.01 matrix, south row first. Uses the path midpoint. No download.").clicked(){
                self.start(ui.ctx(),|cancel|{
                    let file=pollster::block_on(rfd::AsyncFileDialog::new().add_filter("P.837 text matrix",&["txt","dat"]).pick_file());
                    Ok(Reply::Grid(file.map(|f|RainMap::load(f.path(),cancel)).transpose()?))
                });
                return;
            }
        } else if ui
            .button("Use entered rainfall")
            .on_hover_text("Release the local grid and use the last typed rain rate.")
            .clicked()
        {
            self.grid = None;
        }
        let mut weather = self.weather;
        if let Some(grid) = &self.grid {
            let Some(value) = grid.lookup(midpoint.0, midpoint.1) else {
                ui.label("Invalid midpoint.");
                return;
            };
            weather.r001 = value;
            ui.label(format!(
                "P.837 · {value:.2} mm/h at {:.4}°, {:.4}°",
                midpoint.0, midpoint.1
            ));
        }
        number(
            ui,
            "Target",
            &mut weather.target_percent,
            99.0..=99.999,
            " %",
            "Annual availability to test. Higher values require more reserve for rare rain.",
        );
        number(
            ui,
            "Tilt",
            &mut weather.tilt_deg,
            -90.0..=90.,
            "°",
            "Polarization from horizontal. Use 90° for vertical or 45° for circular.",
        );
        number(
            ui,
            "Dry pressure",
            &mut weather.dry_hpa,
            100.0..=1100.,
            " hPa",
            "Dry air pressure along the path, excluding water vapour partial pressure.",
        );
        number(
            ui,
            "Temperature",
            &mut weather.temperature_c,
            -80.0..=60.,
            " °C",
            "Representative air temperature along the path.",
        );
        number(
            ui,
            "Water vapour",
            &mut weather.vapour_g_m3,
            0.0..=100.,
            " g/m³",
            "Absolute humidity along the path. This has a strong effect near the 22 GHz line.",
        );
        self.weather = Weather {
            r001: self.weather.r001,
            ..weather
        };
        let scenario = (path, weather);
        if ui.button("Calculate availability").on_hover_text("Subtract gas absorption and the rain reserve needed at the selected target from the initial margin.").clicked(){
            self.start(ui.ctx(),move|_|path.evaluate(weather).map(|loss|Reply::Losses(scenario,loss)).map_err(str::to_string));
        }
        if let Some((_, loss)) = self.result.filter(|(old, _)| *old == scenario) {
            results(ui, loss, weather.target_percent);
        }
    }
}

fn number(
    ui: &mut egui::Ui,
    label: &str,
    v: &mut f64,
    range: std::ops::RangeInclusive<f64>,
    unit: &str,
    help: &str,
) {
    ui.horizontal(|ui| {
        ui.label(label);
        ui.add(
            egui::DragValue::new(v)
                .range(range)
                .speed(if unit == " %" { 0.001 } else { 0.05 })
                .max_decimals(3)
                .suffix(unit),
        )
        .on_hover_text(help);
    });
}
fn results(ui: &mut egui::Ui, loss: Losses, target: f64) {
    let estimate = match loss.availability {
        Availability::Below99 => "below 99%".into(),
        Availability::AtLeast99999 => "at least 99.999%".into(),
        Availability::Estimate(value) => format!("{value:.4}%"),
    };
    ui.label(format!("Gas absorption · −{:.3} dB", loss.gas_db));
    ui.label(format!(
        "Rain fade at {target:.3}% · −{:.3} dB",
        loss.rain_db
    ));
    ui.small(format!(
        "{:.3} dB/km · {:.3} km effective rain path",
        loss.specific_rain_db_km, loss.effective_rain_km
    ));
    ui.strong(format!("Remaining margin · {:+.2} dB", loss.remaining_db));
    ui.label(format!("Annual weather availability · {estimate}"));
    ui.small("Rain and uniform gas only. Excludes multipath, wet snow, equipment outages and interference.");
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::test_frame::RunTestFrame;
    #[test]
    fn midpoint_stays_at_date_line_and_both_input_modes_render() {
        let mut link = Link {
            endpoints: [(0., 179.95), (0., -179.95)],
            mhz: 5800.,
            margin: Some(30.),
            elevation: Some(0.),
        };
        let (km, (_, lon)) = link.geometry();
        assert!((km - 11.1195).abs() < 0.001 && (lon.abs() - 180.).abs() < 1e-6);
        let mut study = Study::default();
        let ctx = egui::Context::default();
        for mhz in [5800., 915.] {
            link.mhz = mhz;
            let frame = ctx.run_test_frame(Default::default(), |ui| study.controls(ui, link));
            assert!(!frame.shapes.is_empty());
        }
    }
}
