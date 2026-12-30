//! Advanced radio controls; imports execute entirely on a worker.
use crate::engine::propagation::{ItmClimate, ItmPolarization, ItmSettings};

// Keep common radio fields editable across single-site, bulk and test-radio forms.
pub(crate) const TX_POWER_DBM: std::ops::RangeInclusive<f64> = -10.0..=50.0;
pub(crate) const RX_SENSITIVITY_DBM: std::ops::RangeInclusive<f64> = -150.0..=0.0;
pub(crate) const ANTENNA_GAIN_DBI: std::ops::RangeInclusive<f64> = -10.0..=30.0;
pub(crate) const SYSTEM_LOSS_DB: std::ops::RangeInclusive<f64> = 0.0..=30.0;

use crate::graph::models::{MeasuredAntennaPattern, VerticalAntennaResponse};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
    mpsc,
};

/// Collapsible editor for the ITM environment and statistics. Returns true when any value
/// changed this frame. The ranges clamp to ITM's valid domain.
pub(crate) fn itm_settings_ui(ui: &mut egui::Ui, settings: &mut ItmSettings) -> bool {
    let previous = settings.clone();
    ui.collapsing("Advanced ITM environment and statistics", |ui| {
        ui.small("Point-to-point variability mode 12. Percentiles describe predicted loss, not observed uptime.");
        egui::Grid::new("itm_environment_grid").show(ui, |ui| {
            ui.label("Relative dielectric constant");
            ui.add(crate::app::ui::drag_value(&mut settings.dielectric_constant).range(1.000_001..=f64::MAX).speed(0.1))
                .on_hover_text("Relative ground permittivity, finite and greater than 1. Legacy preset: 15. Supply known ground conditions; RidgeCast does not infer soil properties."); ui.end_row();
            ui.label("Ground conductivity (S/m)");
            ui.add(crate::app::ui::drag_value(&mut settings.conductivity_s_per_m).range(0.000_000_001..=f64::MAX).speed(0.0001).max_decimals(9))
                .on_hover_text("Finite positive conductivity in siemens per meter. Legacy preset: 0.005 S/m. Keep measurement/model units explicit."); ui.end_row();
            ui.label("Surface refractivity (N-units)");
            ui.add(crate::app::ui::drag_value(&mut settings.surface_refractivity_n).range(250.0..=400.0))
                .on_hover_text("Minimum monthly mean surface refractivity reduced to sea level: 250–400 N-units. Legacy preset: 301."); ui.end_row();
            ui.label("Statistical confidence (%)");
            ui.add(crate::app::ui::drag_value(&mut settings.confidence_percent).range(1.0..=99.0))
                .on_hover_text("Controls how much predicted loss accounts for variation between situations. Higher percentages generally predict greater loss. This is separate from validity warnings and network success probabilities; it does not guarantee reception. Legacy: 50%."); ui.end_row();
            ui.label("Statistical reliability (%)");
            ui.add(crate::app::ui::drag_value(&mut settings.reliability_percent).range(1.0..=99.0))
                .on_hover_text("Controls how much predicted loss accounts for variation over time. Higher percentages generally predict greater loss. This is a model assumption, not guaranteed field uptime. Legacy: 50%."); ui.end_row();
        });
        egui::ComboBox::from_label("ITM radio climate").selected_text(settings.climate.label()).show_ui(ui, |ui| {
            for climate in ItmClimate::ALL {
                ui.selectable_value(&mut settings.climate, climate, climate.label()).on_hover_text("Explicit radio climate along the modeled path; the default is continental temperate.");
            }
        }).response.on_hover_text("Select the bundled ITM climate code; this controls statistical propagation variability.");
        egui::ComboBox::from_label("ITM polarization").selected_text(format!("{:?}", settings.polarization)).show_ui(ui, |ui| {
            for polarization in [ItmPolarization::Vertical, ItmPolarization::Horizontal] {
                ui.selectable_value(&mut settings.polarization, polarization, format!("{polarization:?}")).on_hover_text("Ground interaction polarization used by ITM; it does not add a separate antenna polarization mismatch loss.");
            }
        }).response.on_hover_text("Explicit propagation polarization. Legacy preset: vertical.");
        if ui.button("Restore legacy ITM preset").on_hover_text("Set ε=15, σ=0.005 S/m, N0=301, continental temperate, vertical, 50% confidence and reliability.").clicked() { *settings = ItmSettings::default(); }
        if !settings.is_legacy() { ui.small("CPU prediction; optimistic free-space pruning is disabled for these assumptions."); }
    }).header_response.on_hover_text("Advanced environmental and statistical assumptions passed directly to the bundled ITM kernel.");
    *settings != previous
}

pub(crate) mod patterns;

// A cancelled native picker may still be open. Limit simultaneous workers
// across all editors, including during document changes and spawn errors.
static PICKING: AtomicBool = AtomicBool::new(false);
struct Picker;
impl Drop for Picker {
    fn drop(&mut self) {
        PICKING.store(false, Ordering::Release);
    }
}

/// An in-flight measured-pattern import, kept in egui temp data. The worker owns the file
/// picker and pattern parse; the UI polls `receiver` each frame. `original` is the pattern at start,
/// so a result is dropped if the user edited the pattern meanwhile; `cancel` also drops it.
#[derive(Clone)]
struct PatternImport {
    receiver: Arc<Mutex<PatternImportReceiver>>,
    cancel: Arc<AtomicBool>,
    original: Option<Arc<MeasuredAntennaPattern>>,
}

type PatternImportReceiver = mpsc::Receiver<Result<Option<Arc<MeasuredAntennaPattern>>, String>>;

/// Caller gives each node/system editor a distinct ui.push_id scope. Returns
/// true only after an authored change, including a current completed import.
///
/// The file picker and pattern import run on a worker thread so the UI never blocks; import errors
/// are shown inline until the next import starts.
pub(crate) fn antenna_response_ui(
    ui: &mut egui::Ui,
    vertical: &mut Option<VerticalAntennaResponse>,
    pattern: &mut Option<Arc<MeasuredAntennaPattern>>,
    experimental: bool,
) -> bool {
    let previous_vertical = vertical.clone();
    let previous_pattern = pattern.clone();
    let mut enabled = vertical.is_some();
    if ui.checkbox(&mut enabled, "Local vertical RF taper").on_hover_text("Optional parabolic RF attenuation: −min(Amax,12(offset/full-half-power-width)²). Ray elevation and stored tilt are positive above the horizon. On a node, unchecked inherits any system response.").changed() {
        *vertical = enabled.then(|| VerticalAntennaResponse::new(30.0, 30.0).expect("valid UI preset"));
    }
    if let Some(response) = vertical {
        ui.horizontal(|ui| {
            ui.label("Full half-power width (°)");
            ui.add(crate::app::ui::drag_value(&mut response.beamwidth_deg).range(0.01..=180.0)).on_hover_text("User-supplied full half-power width: (0,180] degrees. Half this offset gives −3 dB. No value is inferred from the display wedge.");
        });
        ui.horizontal(|ui| {
            ui.label("Maximum attenuation (dB)");
            ui.add(crate::app::ui::drag_value(&mut response.maximum_attenuation_db).range(3.0..=f64::MAX)).on_hover_text("Cap on vertical attenuation, finite and at least 3 dB. Applies once; a measured elevation cut takes precedence when present.");
        });
    }
    if !experimental {
        // Measured cuts stay in effect once assigned; Basic and Advanced can
        // only see and remove them, not import or browse more.
        if let Some(value) = pattern {
            ui.weak(format!("Uses an experimental measured pattern: {}.", value.name))
                .on_hover_text("Measured cuts are an approximation of the full 3D pattern. Switch to Experimental mode to import or compare patterns.");
            if ui.button("Clear local measured cuts").on_hover_text("Remove this local pattern. Nodes inherit any system pattern; otherwise the legacy omni/cosine pattern resumes.").clicked() { *pattern = None; }
        }
        return *vertical != previous_vertical || *pattern != previous_pattern;
    }
    let task_id = ui.make_persistent_id("measured_antenna_import");
    let error_id = task_id.with("error");
    let task = ui
        .ctx()
        .data_mut(|data| data.get_temp::<PatternImport>(task_id));
    if let Some(task) = task {
        // A worker that died (or never started) reads as a failed import, not a pending one.
        let reply = task.receiver.try_lock().ok().and_then(|receiver| match receiver.try_recv() {
            Ok(reply) => Some(reply),
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => {
                Some(Err("The antenna import stopped unexpectedly.".to_string()))
            }
        });
        if let Some(reply) = reply {
            ui.ctx().data_mut(|data| data.remove::<PatternImport>(task_id));
            match reply {
                Ok(Some(imported)) if *pattern == task.original && !task.cancel.load(Ordering::Relaxed) => {patterns::remember(ui, imported.clone()); *pattern = Some(imported);},
                Ok(_) => {},
                Err(error) => { ui.ctx().data_mut(|data| data.insert_temp(error_id, error)); },
            }
        } else {
            ui.ctx().request_repaint_after(std::time::Duration::from_millis(100));
            if ui.button("Cancel antenna import").on_hover_text("Cancel the pending picker/import without changing the authored antenna.").clicked() {
                task.cancel.store(true, Ordering::Relaxed);
                ui.ctx().data_mut(|data| data.remove::<PatternImport>(task_id));
            }
        }
    } else if ui.add_enabled(!PICKING.load(Ordering::Acquire),egui::Button::new("Import measured cuts (experimental)…"))
        .on_disabled_hover_text("Finish or close the other antenna file picker first.")
        .on_hover_text("Assign a CSV, Planet MSI/PLN, Radio Mobile ANT or NSMA ADF file up to 1 MiB. Azimuth is periodic; optional elevation is separable. Each cut is normalized to a 0 dB peak relative to rated antenna gain.").clicked() {
        if PICKING.swap(true,Ordering::AcqRel) {return *vertical != previous_vertical || *pattern != previous_pattern;}
        let permit = Picker;
        let (sender, receiver) = mpsc::sync_channel(1);
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = cancel.clone();
        ui.ctx().data_mut(|data| {
            data.remove::<String>(error_id);
            data.insert_temp(task_id, PatternImport { receiver: Arc::new(Mutex::new(receiver)), cancel, original: pattern.clone() });
        });
        let context = ui.ctx().clone();
        // If the thread cannot start, the dropped sender reports the failure through the poll.
        let _ = std::thread::Builder::new().name("antenna-import".to_string()).spawn(move || {
            let _permit=permit;
            let result = rfd::FileDialog::new().add_filter("Antenna cuts", &["csv","msi","pln","ant","adf"]).pick_file()
                .map(|path| crate::graph::antenna_pattern::import_pattern(&path, &worker_cancel).map(Arc::new)).transpose();
            let _ = sender.send(result);
            context.request_repaint();
        });
    }
    patterns::library(ui, pattern);
    if let Some(value) = pattern {
        ui.small("Experimental. Measured azimuth replaces omni and front-to-back settings. Use Directional antenna to edit aim.");
        ui.label(format!(
            "{}: {} azimuth / {} elevation samples (separable cuts)",
            value.name,
            value.azimuth.len(),
            value.elevation.len()
        ));
        if ui.button("Clear local measured cuts").on_hover_text("Remove this local pattern. Nodes inherit any system pattern; otherwise the legacy omni/cosine pattern resumes.").clicked() { *pattern = None; }
    }
    if let Some(error) = ui.ctx().data_mut(|data| data.get_temp::<String>(error_id)) {
        ui.colored_label(egui::Color32::RED, error);
    }
    *vertical != previous_vertical || *pattern != previous_pattern
}

/// The full backend is selectable only after its required environmental inputs are explicit.
pub(crate) fn p1812_settings_ui(
    ui: &mut egui::Ui,
    settings: &mut Option<crate::engine::p1812_complete::P1812Settings>,
    units: crate::app::units::UnitSystem,
) -> bool {
    use crate::engine::p1812_complete::{P1812Settings, RadioClimaticZone};
    let before = settings.clone();
    ui.collapsing("Complete P.1812 outdoor assumptions", |ui| {
        let mut enabled = settings.is_some();
        if ui.checkbox(&mut enabled, "Configure complete P.1812 inputs").on_hover_text("Prepare explicit environmental and statistical assumptions before selecting the separately validated CPU outdoor backend.").changed() {
            *settings = enabled.then(P1812Settings::default);
        }
        if let Some(value) = settings {
            ui.small("P.1812-7 outdoor with the ITU-advised P.1812-6 troposcatter correction. Uniform climatic zone; supply measured/map-derived DN and N0. No environmental maps are inferred.");
            let mut dn = value.delta_n_n_per_km.unwrap_or(45.0);
            let mut n0 = value.sea_level_refractivity_n.unwrap_or(326.0);
            ui.horizontal(|ui| {
                ui.label("DN (N/km)");
                if ui.add(crate::app::ui::drag_value(&mut dn).range(-100.0..=156.0)).on_hover_text("Explicit refractivity lapse rate from the relevant ITU environmental data; choosing a numeric value declares that assumption.").changed() {value.delta_n_n_per_km=Some(dn);}
                if value.delta_n_n_per_km.is_none() && ui.button("Use displayed DN").on_hover_text("Explicitly adopt the displayed lapse rate as your planning assumption; it is not derived from the location.").clicked() {value.delta_n_n_per_km=Some(dn);}
            });
            ui.horizontal(|ui| {
                ui.label("N0 (N-units)");
                if ui.add(crate::app::ui::drag_value(&mut n0).range(0.0..=500.0)).on_hover_text("Explicit sea-level surface refractivity from the relevant ITU environmental data.").changed() {value.sea_level_refractivity_n=Some(n0);}
                if value.sea_level_refractivity_n.is_none() && ui.button("Use displayed N0").on_hover_text("Explicitly adopt the displayed refractivity as your planning assumption.").clicked() {value.sea_level_refractivity_n=Some(n0);}
            });
            egui::ComboBox::from_label("Uniform radio-climatic zone").selected_text(value.radio_climatic_zone.map_or("Choose required zone".to_owned(), |v| format!("{v:?}"))).show_ui(ui, |ui| {
                for zone in [RadioClimaticZone::Sea,RadioClimaticZone::CoastalLand,RadioClimaticZone::Inland] {ui.selectable_value(&mut value.radio_climatic_zone,Some(zone),format!("{zone:?}")).on_hover_text("Explicit uniform path-zone assumption; coastal classification is not inferred from elevation or land cover.");}
            }).response.on_hover_text("Application-generated paths use this uniform zone. The engine profile API separately accepts mixed per-sample zones.");
            crate::app::ui::numeric_field(
                ui,
                "Loss non-exceedance time",
                crate::app::ui::number_input(&mut value.time_percent, 1.0..=50.0, 0.1, "%"),
                "Genuine P.1812 time variability input, distinct from availability measured in the field.",
            );
            crate::app::ui::numeric_field(
                ui,
                "Location percentile",
                crate::app::ui::number_input(&mut value.location_percent, 1.0..=99.0, 0.1, "%"),
                "Outdoor location variation percentile. At 50%, the model predicts the median location.",
            );
            units.height_drag(ui, &mut value.prediction_resolution_m, 1.0..=1000.0, " prediction resolution").on_hover_text("Prediction-area resolution used by P.1812 location variability, distinct from terrain profile spacing.");
            egui::ComboBox::from_label("P.1812 polarization").selected_text(format!("{:?}",value.polarization)).show_ui(ui, |ui| {
                for polarization in [ItmPolarization::Vertical,ItmPolarization::Horizontal] {ui.selectable_value(&mut value.polarization,polarization,format!("{polarization:?}")).on_hover_text("Polarization supplied to the complete outdoor model.");}
            }).response.on_hover_text("Complete P.1812 ground-interaction polarization.");
            for (label,distance) in [("TX coast distance",&mut value.coast_distance_tx_km),("RX coast distance",&mut value.coast_distance_rx_km)] {
                ui.horizontal(|ui| {
                    let mut explicit=distance.is_some();
                    if ui.checkbox(&mut explicit,format!("{label} ({})",units.long_unit())).on_hover_text("Enable an explicit distance to coast; otherwise derive coast distance from the declared path-zone profile.").changed() {*distance=explicit.then_some(0.0);}
                    if let Some(v)=distance {
                        // Stored in kilometers; edited in the display unit and written back only on an edit.
                        let mut meters=*v*1000.0;
                        if units.distance_drag(ui,&mut meters,0.0..=3_000_000.0,"").on_hover_text(format!("Declared endpoint coast distance in {}.",if units==crate::app::units::UnitSystem::Metric {"kilometers"} else {"miles"})).changed() {*v=meters/1000.0;}
                    }
                });
            }
            if let Err(reason)=value.validate() {ui.colored_label(egui::Color32::YELLOW,reason);}
        }
    }).header_response.on_hover_text("Required inputs for the separate P.1812 outdoor CPU backend. Existing inspired approximation remains available.");
    *settings != before
}

/// Collapsible editor for the optional P.372 atmospheric noise term; `None` means the legacy
/// noise floor. Returns true when the settings changed.
pub(crate) fn atmospheric_settings_ui(
    ui: &mut egui::Ui,
    settings: &mut Option<crate::engine::atmospheric::AtmosphericNoiseSettings>,
) -> bool {
    let before = settings.clone();
    ui.collapsing("Atmospheric noise (20–30 MHz)", |ui| {
        if settings.is_none() && ui.button("Prepare bundled P.372 atmospheric data").on_hover_text("Explicitly select the pinned offline coefficient set. Its digest is verified on the calculation worker; no downloads occur.").clicked() {
            *settings=Some(crate::engine::atmospheric::AtmosphericNoiseSettings::prepared(1,12));
        }
        if let Some(value)=settings {
            ui.small("ITU P.372 software 14.3. Receiver coordinates come from each evaluated point; choose season/month and UTC hour. Measurements override modeled external noise.");
            ui.add(crate::app::ui::drag_value(&mut value.month).range(1..=12).prefix("Month ")).on_hover_text("Required calendar month, 1–12, for the atmospheric coefficient set.");
            ui.add(crate::app::ui::drag_value(&mut value.utc_hour).range(0..=23).prefix("UTC hour ")).on_hover_text("Required UTC hour, 0–23; geographic local-time conversion uses each receiver coordinate.");
            if ui.button("Disable atmospheric component").on_hover_text("Restore the legacy modeled noise floor without an atmospheric term.").clicked() {*settings=None;}
        }
    }).header_response.on_hover_text("Optional atmospheric radio noise in the supported 20–30 MHz overlap. This does not extend propagation frequency support.");
    *settings != before
}
