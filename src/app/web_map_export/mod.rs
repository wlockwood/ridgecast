//! Background preparation and atomic publication of the browser map.

mod aggregate;
mod coverage;
mod google_static;
mod html;
mod model;
mod profile;
mod rf;
mod size;

use std::collections::BTreeSet;
use std::fmt;
use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc;

use crate::export_job::ExportControl;

use super::RidgeCastApp;
pub(crate) use aggregate::AggregateOptions;
use aggregate::{AggregateMapV1, aggregate_payload};
use coverage::{
    CoverageImage, WebCoverageError, WebRasterLimits, image_bytes, render_web_coverage,
};
pub(crate) use google_static::GoogleMapsCredentials;
use google_static::GoogleStaticPreview;
pub(crate) use model::{CoverageInput, CoverageStatus, ExportScope, WebMapCapture};
use model::{WebMapModel, WebMapSourceIdentity, build_model};
use profile::build_web_profiles;
pub(crate) use size::MAX_HTML_BYTES;
use size::{ByteLimit, estimate_html_size, profile_samples};

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct WebMapOptions {
    pub aggregate: Option<AggregateOptions>,
    pub scope: ExportScope,
    pub include_coverage: bool,
    pub include_profiles: bool,
    pub reduced_detail: bool,
    pub custom_fields: BTreeSet<String>,
}

impl Default for WebMapOptions {
    fn default() -> Self {
        Self {
            aggregate: None,
            scope: ExportScope::Visible,
            include_coverage: true,
            include_profiles: true,
            reduced_detail: false,
            custom_fields: BTreeSet::new(),
        }
    }
}

impl WebMapOptions {
    pub(crate) fn capture(
        &self,
        app: &RidgeCastApp,
        key: &WebMapSourceKey,
        prepared_coverage: Option<Arc<CoverageInput>>,
    ) -> WebMapCapture {
        WebMapCapture::from_app(
            app,
            self.custom_fields.clone(),
            key.0.clone(),
            prepared_coverage,
        )
    }

    fn raster_limits(&self) -> WebRasterLimits {
        WebRasterLimits {
            resolution_scale: if self.reduced_detail { 0.5 } else { 1.0 },
            ..WebRasterLimits::default()
        }
    }
}

#[derive(Clone, PartialEq)]
pub(crate) struct WebMapSourceKey(WebMapSourceIdentity);

impl WebMapSourceKey {
    pub(crate) fn capture(app: &RidgeCastApp, options: &WebMapOptions) -> Self {
        Self(WebMapSourceIdentity::from_app(app, options))
    }

    pub(crate) fn checking_aggregate_sources(&self) -> bool {
        self.0.checking_aggregate_sources()
    }

    pub(crate) fn same_aggregate_request(&self, other: &Self) -> bool {
        self.0.same_aggregate_request(&other.0)
    }
}

#[derive(Debug)]
pub(crate) enum WebMapExportError {
    Canceled,
    Limit(String),
    Failed(String),
}

impl fmt::Display for WebMapExportError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Canceled => formatter.write_str("Interactive map export canceled."),
            Self::Limit(message) | Self::Failed(message) => formatter.write_str(message),
        }
    }
}

pub(crate) struct WebMapPreview {
    pub aggregate_summary: Option<String>,
    pub site_count: usize,
    pub site_labels: Vec<String>,
    pub link_count: usize,
    pub pair_count: usize,
    pub coverage_cells: usize,
    pub coverage_status: CoverageStatus,
    pub initial_site_name: Option<String>,
    pub coverage_contributors: Vec<String>,
    pub prepared_coverage: Option<Arc<CoverageInput>>,
    pub coverage_limit: Option<String>,
    pub custom_fields: BTreeSet<String>,
    pub estimated_min_bytes: u64,
    pub estimated_max_bytes: u64,
}

pub(crate) struct WebMapPreviewJob {
    pub receiver: mpsc::Receiver<Result<WebMapPreview, WebMapExportError>>,
    control: ExportControl,
}

impl WebMapPreviewJob {
    pub(crate) fn cancel(&self) {
        self.control.cancel();
    }
}

impl Drop for WebMapPreviewJob {
    fn drop(&mut self) {
        self.cancel();
    }
}

pub(crate) fn start_preview(
    mut capture: WebMapCapture,
    options: WebMapOptions,
    ctx: egui::Context,
) -> WebMapPreviewJob {
    let control = ExportControl::default();
    let worker_control = control.clone();
    let (sender, receiver) = mpsc::channel();
    let wake = super::repaint_wake(&ctx);
    std::thread::spawn(move || {
        let _ = sender.send(prepare_preview(&mut capture, &options, &worker_control));
        wake.notify();
    });
    WebMapPreviewJob { receiver, control }
}

fn prepare_preview(
    capture: &mut WebMapCapture,
    options: &WebMapOptions,
    control: &ExportControl,
) -> Result<WebMapPreview, WebMapExportError> {
    capture.prepare_coverage(control)?;
    if let Some(options) = &options.aggregate {
        let map = prepare_aggregate(capture, options, control)?;
        let bytes = write_aggregate_limited(io::sink(), &map, control)?;
        return Ok(WebMapPreview {
            aggregate_summary: Some(map.summary()),
            site_count: 0,
            site_labels: Vec::new(),
            link_count: 0,
            pair_count: 0,
            coverage_cells: map.cells.len(),
            coverage_status: CoverageStatus::Included,
            initial_site_name: None,
            coverage_contributors: Vec::new(),
            prepared_coverage: capture.prepared_coverage(),
            coverage_limit: None,
            custom_fields: BTreeSet::new(),
            estimated_min_bytes: bytes,
            estimated_max_bytes: bytes,
        });
    }
    let model = build_model(capture, control).map_err(|message| failed(control, message))?;
    let (images, coverage_limit) = match render_coverage(capture, options, control) {
        Ok(images) => (images, None),
        Err(WebMapExportError::Limit(message)) => (Vec::new(), Some(message)),
        Err(error) => return Err(error),
    };
    let fixed = fixed_payload_bytes(&images);
    let model_bytes = serialized_bytes(&model, u64::MAX, control)?;
    let (samples, profiled_pairs) = if options.include_profiles {
        let samples = model
            .pairs
            .iter()
            .map(|pair| profile_samples(pair.distance_m))
            .sum();
        (samples, model.pairs.len() as u64)
    } else {
        (0, 0)
    };
    let (estimated_min_bytes, estimated_max_bytes) =
        estimate_html_size(fixed, model_bytes, samples, profiled_pairs);
    Ok(WebMapPreview {
        aggregate_summary: None,
        site_count: model.sites.len(),
        link_count: directed_count(&model),
        pair_count: model.pairs.len(),
        coverage_cells: coverage_cells(capture),
        coverage_status: capture.coverage_status(),
        initial_site_name: model.initial_site.and_then(|id| {
            model
                .sites
                .iter()
                .find(|site| site.id == id)
                .map(|site| site.name.clone())
        }),
        coverage_contributors: capture
            .coverage()
            .into_iter()
            .flat_map(|coverage| coverage.contributor_names().map(str::to_owned))
            .collect(),
        prepared_coverage: capture.prepared_coverage(),
        coverage_limit,
        custom_fields: capture.available_fields(),
        estimated_min_bytes,
        estimated_max_bytes,
        site_labels: model
            .sites
            .into_iter()
            .map(|site| {
                let [longitude, latitude] = site.position;
                format!("{} ({latitude:.5}°, {longitude:.5}°)", site.name)
            })
            .collect(),
    })
}

pub(crate) struct WebMapWritten {
    pub path: PathBuf,
    pub bytes: u64,
    pub site_count: usize,
    pub link_count: usize,
    pub pair_count: usize,
    pub profile_count: usize,
    pub unavailable_profiles: usize,
    pub coverage_cells: usize,
}

pub(crate) enum WebMapExportEvent {
    /// Sent after the staged HTML has been flushed. A changed snapshot
    /// requires a worker-side comparison and another check before renaming.
    AggregateStaged(mpsc::Sender<Option<Box<WebMapCapture>>>),
    Progress {
        message: String,
        completed_links: usize,
        total_links: usize,
    },
    Complete(Result<WebMapWritten, WebMapExportError>),
}

pub(crate) struct WebMapExportJob {
    pub receiver: mpsc::Receiver<WebMapExportEvent>,
    control: ExportControl,
}

impl WebMapExportJob {
    pub(crate) fn cancel(&self) {
        self.control.cancel();
    }
}

impl Drop for WebMapExportJob {
    fn drop(&mut self) {
        self.cancel();
    }
}

pub(crate) fn start_export(
    capture: WebMapCapture,
    options: WebMapOptions,
    google_credentials: Option<GoogleMapsCredentials>,
    destination: PathBuf,
    ctx: egui::Context,
) -> WebMapExportJob {
    let control = ExportControl::default();
    let worker_control = control.clone();
    let (sender, receiver) = mpsc::channel();
    let wake = super::repaint_wake(&ctx);
    std::thread::spawn(move || {
        let report = |message: &str, completed_links, total_links| {
            let _ = sender.send(WebMapExportEvent::Progress {
                message: message.to_owned(),
                completed_links,
                total_links,
            });
            wake.notify();
        };
        let result = export(
            &capture,
            &options,
            google_credentials,
            destination,
            &worker_control,
            report,
            || loop {
                worker_control.check()?;
                let (reply, decision) = mpsc::channel();
                sender
                    .send(WebMapExportEvent::AggregateStaged(reply))
                    .map_err(|_| "Coverage export closed.".to_owned())?;
                wake.notify();
                let candidate = decision
                    .recv()
                    .map_err(|_| "Coverage export closed.".to_owned())?;
                worker_control.check()?;
                if let Some(candidate) = candidate {
                    if capture.same_aggregate_inputs(&candidate, &worker_control)? {
                        continue;
                    }
                } else if capture.profile_settings_current() {
                    return Ok(());
                }
                return Err("Coverage inputs changed. The previous file was kept. Review the updated map before exporting again.".into());
            },
        );
        let _ = sender.send(WebMapExportEvent::Complete(result));
        wake.notify();
    });
    WebMapExportJob { receiver, control }
}

fn export(
    capture: &WebMapCapture,
    options: &WebMapOptions,
    google_credentials: Option<GoogleMapsCredentials>,
    destination: PathBuf,
    control: &ExportControl,
    report: impl Fn(&str, usize, usize),
    validate_aggregate: impl FnOnce() -> Result<(), String>,
) -> Result<WebMapWritten, WebMapExportError> {
    if let Some(options) = &options.aggregate {
        report("Preparing coverage bands", 0, 0);
        let map = prepare_aggregate(capture, options, control)?;
        report("Writing the coverage map", 0, 0);
        let mut bytes = 0;
        control
            .publish(&destination, |stage| {
                let file = File::create(stage).map_err(|error| error.to_string())?;
                bytes = write_aggregate_limited(BufWriter::new(file), &map, control)
                    .map_err(|error| error.to_string())?;
                validate_aggregate()?;
                capture
                    .check_aggregate_data(control)
                    .map_err(|error| error.to_string())
            })
            .map_err(|message| failed(control, message))?;
        return Ok(WebMapWritten {
            path: destination,
            bytes,
            site_count: 0,
            link_count: 0,
            pair_count: 0,
            profile_count: 0,
            unavailable_profiles: 0,
            coverage_cells: map.cells.len(),
        });
    }
    report("Preparing sites and links", 0, 0);
    let model = build_model(capture, control).map_err(|message| failed(control, message))?;
    let google_preview = google_credentials
        .map(|credentials| GoogleStaticPreview::build(model.bounds, &credentials))
        .transpose()
        .map_err(|message| failed(control, message.into()))?;
    report("Rendering coverage", 0, 0);
    let images = render_coverage(capture, options, control)?;
    let mut remaining = MAX_HTML_BYTES
        .checked_sub(fixed_payload_bytes(&images) + 2)
        .ok_or_else(html_limit)?;
    remaining -= serialized_bytes(&model, remaining, control)?;
    remaining -= serialized_bytes(&google_preview, remaining, control)?;

    let mut profiles = Vec::new();
    let mut unavailable_profiles = 0;
    if options.include_profiles && !model.pairs.is_empty() {
        let keys: Vec<_> = model.pairs.iter().map(|pair| pair.key).collect();
        let report_step = keys.len().div_ceil(200);
        report("Preparing link profiles", 0, keys.len());
        build_web_profiles(
            capture,
            &keys,
            control,
            |completed, total| {
                if completed == total || completed.is_multiple_of(report_step) {
                    report("Preparing link profiles", completed, total);
                }
            },
            |key, profile| {
                let record = (key, profile);
                remaining = remaining
                    .checked_sub(u64::from(!profiles.is_empty()))
                    .ok_or_else(html_limit)?;
                remaining -= serialized_bytes(&record, remaining, control)?;
                unavailable_profiles += usize::from(!record.1.is_available());
                profiles.push(record);
                Ok(())
            },
        )?;
    }

    report("Writing the HTML file", 0, 0);
    let mut bytes = 0;
    let mut exceeded = false;
    let written = control.publish(&destination, |stage| {
        let file = File::create(stage).map_err(|error| error.to_string())?;
        let mut writer = ByteLimit::new(BufWriter::new(file), MAX_HTML_BYTES);
        let result = html::write_html(
            &mut writer,
            &model,
            &images,
            &profiles,
            google_preview.as_ref(),
            control,
        )
        .and_then(|()| writer.flush().map_err(|error| error.to_string()));
        exceeded = writer.exceeded;
        bytes = writer.bytes;
        result
    });
    written.map_err(|message| {
        if exceeded {
            html_limit()
        } else {
            failed(control, message)
        }
    })?;

    Ok(WebMapWritten {
        path: destination,
        bytes,
        site_count: model.sites.len(),
        link_count: directed_count(&model),
        pair_count: model.pairs.len(),
        profile_count: profiles.len() - unavailable_profiles,
        unavailable_profiles,
        coverage_cells: coverage_cells(capture),
    })
}

fn prepare_aggregate(
    capture: &WebMapCapture,
    options: &AggregateOptions,
    control: &ExportControl,
) -> Result<AggregateMapV1, WebMapExportError> {
    capture.check_aggregate_data(control)?;
    let source = capture.coverage().ok_or_else(|| WebMapExportError::Failed(
        "Coverage only needs completed coverage for the chosen radios. Check that at least one visible radio is enabled.".into(),
    ))?;
    aggregate_payload(source, options, control)
}

fn write_aggregate_limited(
    writer: impl Write,
    map: &AggregateMapV1,
    control: &ExportControl,
) -> Result<u64, WebMapExportError> {
    let mut writer = ByteLimit::new(writer, MAX_HTML_BYTES);
    html::write_aggregate(&mut writer, map, control).map_err(|message| {
        if writer.exceeded {
            WebMapExportError::Limit(format!(
                "Coverage only exceeds the {} MiB HTML limit. Choose fewer radios, a shorter range or a larger cell radius.",
                MAX_HTML_BYTES / (1024 * 1024)
            ))
        } else {
            failed(control, message)
        }
    })?;
    Ok(writer.bytes)
}

fn render_coverage(
    capture: &WebMapCapture,
    options: &WebMapOptions,
    control: &ExportControl,
) -> Result<Vec<CoverageImage>, WebMapExportError> {
    let Some(coverage) = capture.coverage() else {
        return Ok(Vec::new());
    };
    render_web_coverage(coverage, &options.raster_limits(), control).map_err(|error| match error {
        WebCoverageError::Canceled => WebMapExportError::Canceled,
        WebCoverageError::Limit(message) => WebMapExportError::Limit(message),
        WebCoverageError::Failed(message) => WebMapExportError::Failed(message),
    })
}

fn fixed_payload_bytes(images: &[CoverageImage]) -> u64 {
    html::fixed_html_bytes()
        + images
            .iter()
            .map(|image| image_bytes(image.png.len()))
            .sum::<u64>()
}

fn coverage_cells(capture: &WebMapCapture) -> usize {
    capture
        .coverage()
        .map_or(0, |coverage| coverage.cell_count())
}

fn directed_count(model: &WebMapModel) -> usize {
    model.pairs.iter().map(|pair| pair.directions.len()).sum()
}

fn serialized_bytes(
    value: &impl serde::Serialize,
    limit: u64,
    control: &ExportControl,
) -> Result<u64, WebMapExportError> {
    let mut counter = ByteLimit::new(control.writer(io::sink()), limit);
    html::write_json(&mut counter, value).map_err(|error| {
        if counter.exceeded {
            html_limit()
        } else {
            failed(control, error.to_string())
        }
    })?;
    Ok(counter.bytes)
}

fn failed(control: &ExportControl, message: String) -> WebMapExportError {
    if control.canceled() {
        WebMapExportError::Canceled
    } else {
        WebMapExportError::Failed(message)
    }
}

fn html_limit() -> WebMapExportError {
    WebMapExportError::Limit(format!(
        "The interactive map exceeds the {} MiB HTML limit. Try a smaller site selection, lower coverage detail, or export without link profiles.",
        MAX_HTML_BYTES / (1024 * 1024)
    ))
}
