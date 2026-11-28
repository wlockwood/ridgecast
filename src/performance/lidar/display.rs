//! Prepared on the calibration storage worker, never during an egui frame.
#[derive(Clone)]
pub(crate) struct DisplayRow {
    pub title: String,
    pub summary: String,
    pub reason: String,
    pub details: String,
}
/// Formats one row per probe, including the backend decision the runtime would make for that
/// probe's own workload. Does string work for every probe, hence the storage-worker restriction.
pub(crate) fn display_rows(probes: &[super::LidarProbe]) -> Vec<DisplayRow> {
    use crate::performance::lidar::{
        LidarDecisionReason, LidarWorkDescriptor, select_lidar_execution,
    };
    probes.iter().map(|probe| {
        let key=&probe.key;
        let cpu_min=probe.trials.iter().map(|t|t.cpu_wall_seconds).fold(f64::INFINITY,f64::min);
        let cpu_max=probe.trials.iter().map(|t|t.cpu_wall_seconds).fold(0.0,f64::max);
        let gpu_times:Vec<_>=probe.trials.iter().filter_map(|t|t.gpu_wall_seconds).collect();
        let gpu_range=if gpu_times.is_empty() {"GPU unavailable".into()} else {
            format!("GPU {:.3}–{:.3}s",gpu_times.iter().copied().fold(f64::INFINITY,f64::min),gpu_times.iter().copied().fold(0.0,f64::max))
        };
        let decision=select_lidar_execution(probes,&LidarWorkDescriptor {
            machine:key.machine.clone(),adapter:key.adapter.clone(),side:key.side,spacing_m:key.spacing_m,dense:Some(key.dense),remaining_jobs:key.cohort_jobs,pipeline_slots:key.pipeline_slots,
            available_workers:key.workers,storage_identity:key.storage_identity.clone(),device_ready:key.warm,session:key.session,
        });
        let reason=match decision.reason {
            LidarDecisionReason::QualifiedGpu=>"GPU qualifies for this measured worker allowance and workload.",
            LidarDecisionReason::MeasuredCpu=>"CPU selected; the GPU has not cleared five paired trials and a conservative 15% gain.",
            LidarDecisionReason::InsufficientEvidence=>"CPU default; five matching full-worker trials are unavailable.",
            LidarDecisionReason::UnknownWork=>"CPU default; workload is outside the measured classes.",
            LidarDecisionReason::DeviceUnavailable=>"CPU selected; a GPU was unavailable for this measurement.",
        }.to_string();
        let mut details=format!("Adapter: {}\nStorage: {}\nFixture: {}\nFull-path times include decoding, support, production artifact writes and reopen validation. Ranges show observed variation, not confidence intervals. Unmeasured classes remain unavailable.\n",key.adapter.as_deref().unwrap_or("none"),key.storage_identity.as_deref().unwrap_or("unknown; this session only"),probe.fixture_checksum);
        if let Some(storage)=&probe.storage {
            details.push_str(&format!("Memory copy: {:.4}s; buffered writes: {} bytes in {:.4}s; explicit sync: {}\n",storage.memory_read_seconds,storage.write_bytes,storage.write_seconds,storage.synced));
            for read in &storage.reads {details.push_str(&format!("{:?} read: {} files, {} bytes, {:.4}s\n",read.cache_state,read.files,read.bytes,read.seconds));}
            for compression in &storage.compression {details.push_str(&format!("zstd {} diagnostic: {} → {} bytes in {:.4}s; verified production envelope\n",compression.level,compression.input_bytes,compression.output_bytes,compression.seconds));}
        }
        for (index,trial) in probe.trials.iter().enumerate() {
            if let Some(reason)=&trial.gpu_unavailable_reason {details.push_str(&format!("Trial {} GPU unavailable: {reason}\n",index+1));}
            for (backend,stages) in [("CPU",&trial.stages),("GPU",&trial.gpu_stages)] {
                for stage in stages {if let Some(stage_name)=stage.stage {details.push_str(&format!("Trial {} {backend}: {} {:.4}s; {} bytes, {} items\n",index+1,stage_name.label(),stage.elapsed_seconds,stage.bytes,stage.items));}}
            }
        }
        DisplayRow {title:format!("LiDAR {}×{} · {} · {} workers · {} builds · {} slots · {}",key.side,key.side,if key.dense {"dense"} else {"sparse"},key.workers,key.cohort_jobs,key.pipeline_slots,if key.warm {"warm"} else {"first use / cache unknown"}),summary:format!("CPU {cpu_min:.3}–{cpu_max:.3}s · {gpu_range} · {} trials",probe.trials.len()),reason,details}
    }).collect()
}
