use super::PrepareProgress;
use crate::engine::lidar::surface as surface_extract;

#[test]
fn preparation_status_names_backend_slots_and_eta_scope() {
    let mut progress = PrepareProgress {
        backend: Some(surface_extract::runtime::SurfaceBackend::Gpu),
        pipeline_slots: 2,
        eta_seconds: Some((4, 8)),
        ..Default::default()
    };
    let rough = progress.label();
    assert!(rough.contains("GPU") && rough.contains("2 slots") && rough.contains("roughly"));
    progress.eta_calibrated = true;
    assert!(!progress.label().contains("roughly"));
    progress.gpu_fallback = true;
    assert!(progress.label().contains("GPU retry on CPU"));
}
