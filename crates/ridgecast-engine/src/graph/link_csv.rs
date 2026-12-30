//! Flat CSV rows retain structured RF metadata in JSON-valued columns.

use super::models::DirectedLink;
use std::path::Path;

#[derive(serde::Serialize)]
struct LinkCsvRow {
    source_id: super::models::NodeId,
    target_id: super::models::NodeId,
    path_loss_db: f64,
    snr_db: f64,
    rsl_dbm: f64,
    receiver_noise: String,
    provenance: String,
}

/// Run on a file worker, never during menu rendering. Returns the number of rows written.
/// The file is staged and published by `ExportControl`, so a failure leaves any existing file
/// at `path` untouched.
pub fn write_links_csv<'a>(
    path: &Path,
    links: impl Iterator<Item = &'a DirectedLink>,
) -> Result<u64, String> {
    write_links_csv_cancellable(
        path,
        links,
        true,
        &crate::export_job::ExportControl::default(),
    )
}

pub(crate) fn write_links_csv_cancellable<'a>(
    path: &Path,
    links: impl Iterator<Item = &'a DirectedLink>,
    overwrite: bool,
    control: &crate::export_job::ExportControl,
) -> Result<u64, String> {
    let mut rows = 0;
    control.publish_file(path, overwrite, |staged| {
        let mut writer = csv::Writer::from_path(staged)
            .map_err(|error| format!("Could not create {}: {error}", path.display()))?;
        for link in links {
            control.check()?;
            let row = LinkCsvRow {
                source_id: link.source_id,
                target_id: link.target_id,
                path_loss_db: link.path_loss_db,
                snr_db: link.snr_db,
                rsl_dbm: link.rsl_dbm,
                receiver_noise: serde_json::to_string(&link.receiver_noise)
                    .map_err(|error| error.to_string())?,
                provenance: serde_json::to_string(&link.provenance)
                    .map_err(|error| error.to_string())?,
            };
            writer
                .serialize(row)
                .map_err(|error| format!("Could not write {}: {error}", path.display()))?;
            rows += 1;
        }
        writer
            .flush()
            .map_err(|error| format!("Could not finish {}: {error}", path.display()))?;
        Ok(())
    })?;
    Ok(rows)
}

#[cfg(test)]
mod tests {
    #[test]
    fn menu_file_regression_csv_preserves_nested_prediction_metadata() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("links.csv");
        let link = crate::graph::models::DirectedLink {
            source_id: 1,
            target_id: 2,
            path_loss_db: 120.0,
            snr_db: 15.0,
            rsl_dbm: -90.0,
            receiver_noise: Some(crate::engine::ambient_noise::NoiseFloorSelection {
                modeled_noise_floor_dbm: -110.0,
                effective_noise_floor_dbm: -108.0,
                source: crate::engine::ambient_noise::NoiseFloorSource::Modeled,
            }),
            provenance: crate::engine::propagation::PredictionProvenance::new(
                crate::engine::propagation::PredictionMethod::ItmLongleyRice,
            ),
        };
        assert_eq!(
            crate::graph::link_csv::write_links_csv(&path, std::iter::once(&link)).unwrap(),
            1
        );
        let mut reader = csv::Reader::from_path(&path).unwrap();
        let headers = reader.headers().unwrap().clone();
        let row = reader.records().next().unwrap().unwrap();
        assert_eq!(headers.get(0), Some("source_id"));
        assert_eq!(row.get(0), Some("1"));
        assert_eq!(row.get(1), Some("2"));
        let noise_column = headers
            .iter()
            .position(|field| field == "receiver_noise")
            .unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&row[noise_column]).unwrap(),
            serde_json::to_value(link.receiver_noise).unwrap()
        );
        let provenance_column = headers
            .iter()
            .position(|field| field == "provenance")
            .unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&row[provenance_column]).unwrap(),
            serde_json::to_value(link.provenance).unwrap()
        );
        assert!(reader.records().next().is_none());
    }
}
