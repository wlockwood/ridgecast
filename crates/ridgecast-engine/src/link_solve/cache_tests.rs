use super::*;
use crate::engine::local_raster::{LocalRaster, LocalRasterSource, RasterRole};
use crate::engine::terrain::{RasterBounds, TerrainManagerConfig, TerrainTile};
use crate::graph::link_results::{NetworkLinkCache, PairOutcome, PairRecord, PruneReason};
use crate::graph::models::DirectedLink;
use std::sync::atomic::Ordering;

#[test]
fn pruning_evidence_batches_are_bounded_and_interrupted_tails_survive() {
    let (tx, rx) = std::sync::mpsc::channel();
    let sender = RecordingSender {
        inner: tx,
        pending_records: Mutex::new(Vec::new()),
        record: Mutex::new(crate::perf_log::TaskRecord::start("ledger-test")),
    };
    let cancel = AtomicBool::new(false);
    for peer in 2..=201 {
        let make = |source, target| PairRecord {
            source,
            target,
            outcome: PairOutcome::Pruned {
                reason: PruneReason::OptimisticFreeSpace,
            },
        };
        assert!(sender.send_records(vec![make(1, peer), make(peer, 1)], &cancel, &Wake::noop()));
    }
    // Drop mimics interruption before Finished. Its final 16 records must survive.
    drop(sender);
    let lengths: Vec<_> = rx
        .try_iter()
        .filter_map(|message| match message {
            CalcMessage::LinkCacheRecords(records) => Some(records.len()),
            _ => None,
        })
        .collect();
    assert_eq!(lengths, vec![128, 128, 128, 16]);
}

#[test]
fn link_publication_chunks_preserve_order_and_precede_finished() {
    let (tx, rx) = std::sync::mpsc::channel();
    let sender = RecordingSender {
        inner: tx,
        pending_records: Mutex::new(Vec::new()),
        record: Mutex::new(crate::perf_log::TaskRecord::start("link_solve")),
    };
    let links = (0..257)
        .map(|id| DirectedLink {
            source_id: id,
            target_id: id + 1,
            path_loss_db: 100.0,
            snr_db: 20.0,
            rsl_dbm: -80.0,
            receiver_noise: None,
            provenance: Default::default(),
        })
        .collect();
    assert!(sender.send_links(links, &AtomicBool::new(false), &Wake::noop()));
    sender.send(CalcMessage::Finished).unwrap();
    let messages: Vec<_> = rx.try_iter().collect();
    let lengths: Vec<_> = messages
        .iter()
        .filter_map(|message| {
            if let CalcMessage::PartialResult(links) = message {
                Some(links.len())
            } else {
                None
            }
        })
        .collect();
    assert_eq!(lengths, vec![128, 128, 1]);
    let ids: Vec<_> = messages
        .iter()
        .flat_map(|message| {
            if let CalcMessage::PartialResult(links) = message {
                links.iter().map(|link| link.source_id).collect::<Vec<_>>()
            } else {
                Vec::new()
            }
        })
        .collect();
    assert_eq!(ids, (0..257).collect::<Vec<_>>());
    assert!(matches!(messages.last(), Some(CalcMessage::Finished)));
}

#[test]
fn link_publication_stops_between_chunks_when_canceled() {
    let (tx, rx) = std::sync::mpsc::channel();
    let sender = RecordingSender {
        inner: tx,
        pending_records: Mutex::new(Vec::new()),
        record: Mutex::new(crate::perf_log::TaskRecord::start("link_solve")),
    };
    let cancel = Arc::new(AtomicBool::new(false));
    let wake_cancel = Arc::clone(&cancel);
    let wake = Wake::new(move || wake_cancel.store(true, Ordering::Release));
    let link = DirectedLink {
        source_id: 1,
        target_id: 2,
        path_loss_db: 100.0,
        snr_db: 20.0,
        rsl_dbm: -80.0,
        receiver_noise: None,
        provenance: Default::default(),
    };
    assert!(!sender.send_links(vec![link; 257], &cancel, &wake));
    let messages: Vec<_> = rx.try_iter().collect();
    assert_eq!(messages.len(), 1);
    assert!(matches!(&messages[0], CalcMessage::PartialResult(links) if links.len() == 128));
}

#[test]
fn repeat_network_solve_reuses_disk_results_and_skips_expensive_phases() {
    let _offline = crate::engine::download_tracker::TestOfflineScope::new();
    let root = tempfile::tempdir().unwrap();
    let source = LocalRasterSource {
        sha256: "a".repeat(64),
        name: "Flat terrain fixture".into(),
        original_path: root.path().join("flat.tif"),
        cached_path: root.path().join("flat.tif"),
        role: RasterRole::BareEarthDem,
        bounds: RasterBounds {
            south: 47.0,
            north: 48.0,
            west: -123.0,
            east: -122.0,
        },
        width: 2,
        height: 2,
        vertical_units: "m".into(),
        vertical_datum: "fixture".into(),
        vertical_offset_m: 0.0,
        enabled: true,
    };
    let terrain = Arc::new(TerrainManager::with_config_prepared(
        Some(root.path().join("terrain")),
        TerrainManagerConfig {
            local_dem_sources: vec![source.clone()],
            enable_3dep: false,
            enable_3dep_s3_mirror: false,
            enable_glo30: false,
            enable_legacy_skadi_fallback: false,
            ..Default::default()
        },
    ));
    terrain
        .local_source_store()
        .insert(LocalRaster {
            tile: Arc::new(TerrainTile {
                bounds: source.bounds,
                width: 2,
                height: 2,
                storage: crate::engine::terrain::TerrainStorage::Dense(vec![100.0; 4]),
            }),
            source,
        })
        .unwrap();
    let land_cover = Arc::new(LandCoverManager::new(Some(root.path().join("landcover"))));
    let population = Arc::new(PopulationManager::with_sources(
        Some(root.path().join("population")),
        Vec::new(),
    ));
    let mut a = crate::graph::models::NodeProfile::default().resolve(None);
    a.id = 1;
    a.lat = 47.5;
    a.lon = -122.5;
    a.node_type = crate::graph::models::NodeType::Repeater;
    let mut b = a.clone();
    b.id = 2;
    b.lon += 0.001;
    let solve = |nodes: Vec<ResolvedNodeProfile>, cutoff| {
        let (sender, receiver) = std::sync::mpsc::channel();
        LinkSolve {
            cache: Some(Arc::new(crate::engine::link_cache::LinkCache::new(
                root.path(),
            ))),
            nodes,
            target: None,
            frequency_mhz: 915.0,
            snr_marginal_db: cutoff,
            ambient_noise: Default::default(),
            propagation: Default::default(),
            land_cover_config: LandCoverConfig {
                enabled: false,
                ..Default::default()
            },
            terrain: terrain.clone(),
            land_cover: land_cover.clone(),
            population: population.clone(),
            lidar_storage: Default::default(),
            population_data_revision: 0,
            propagation_status: "fixture solve".into(),
            cancel: None,
            saved_links: None,
        }
        .run(sender, Wake::noop());
        receiver.try_iter().collect::<Vec<_>>()
    };
    let first = solve(vec![a.clone(), b.clone()], -1000.0);
    let second = solve(vec![a.clone(), b.clone()], -1000.0);
    let links = |messages: &[CalcMessage]| {
        messages
            .iter()
            .flat_map(|message| match message {
                CalcMessage::PartialResult(links) => links
                    .iter()
                    .map(|link| {
                        (
                            link.source_id,
                            link.target_id,
                            link.path_loss_db.to_bits(),
                            link.snr_db.to_bits(),
                        )
                    })
                    .collect(),
                _ => Vec::new(),
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(links(&first).len(), 2);
    assert_eq!(links(&first), links(&second));
    assert!(
        second
            .iter()
            .any(|message| matches!(message, CalcMessage::Finished))
    );
    assert!(second.iter().any(|message| matches!(message, CalcMessage::Progress(_, _, status) if status.contains("cached network links"))), "repeat solve must use its persisted result");
    assert!(!second.iter().any(|message| matches!(message, CalcMessage::Progress(_, _, status) if status == "Preparing link terrain profiles...")));
    let changed = solve(vec![a.clone(), b.clone()], 1000.0);
    assert!(links(&changed).is_empty());
    assert!(!changed.iter().any(|message| matches!(message, CalcMessage::Progress(_, _, status) if status.contains("cached network links"))), "a changed cutoff must miss");
    let empty_hit = solve(vec![a.clone(), b.clone()], 1000.0);
    assert!(links(&empty_hit).is_empty());
    assert!(empty_hit.iter().any(|message| matches!(message, CalcMessage::Progress(_, _, status) if status.contains("cached network links"))));

    // A marker never links, so its pairs must not count toward progress either: the run
    // has to report done == total at the end.
    let mut marker = a.clone();
    marker.id = 3;
    marker.lat += 0.001;
    marker.node_type = crate::graph::models::NodeType::Marker;
    let with_marker = solve(vec![a.clone(), b.clone(), marker], -1000.0);
    let last_progress = with_marker
        .iter()
        .filter_map(|message| match message {
            CalcMessage::Progress(done, total, _) => Some((*done, *total)),
            _ => None,
        })
        .next_back()
        .expect("progress reported");
    assert_eq!(last_progress, (2, 2));

    // Thirteen radios produce 156 directed links: enough to cross a publication boundary
    // both when solving cold and when replaying the resulting cache entry.
    let many: Vec<_> = (1..=13)
        .map(|id| {
            let mut node = a.clone();
            node.id = id;
            node.lon += f64::from(id) * 0.0001;
            node
        })
        .collect();
    let cold = solve(many.clone(), -1000.0);
    let cached = solve(many, -1000.0);
    assert!(cold.iter().any(|message| matches!(message,
        CalcMessage::Progress(_, _, status) if status == "Preparing link terrain profiles...")));
    assert!(cached.iter().any(|message| matches!(message,
        CalcMessage::Progress(_, _, status) if status.contains("cached network links"))));
    assert_eq!(links(&cold).len(), 156);
    assert_eq!(links(&cold), links(&cached));
    for messages in [&cold, &cached] {
        let chunk_lengths: Vec<_> = messages
            .iter()
            .filter_map(|message| match message {
                CalcMessage::PartialResult(links) => Some(links.len()),
                _ => None,
            })
            .collect();
        assert_eq!(chunk_lengths, vec![128, 28]);
        assert!(matches!(messages.last(), Some(CalcMessage::Finished)));
    }

    // Keep the configured source ID, replace its actual immutable payload.
    // Persistent identity must follow data, not session load counters.
    let registered = terrain.config().local_dem_sources[0].clone();
    terrain
        .local_source_store()
        .insert(LocalRaster {
            tile: Arc::new(TerrainTile {
                bounds: registered.bounds,
                width: 2,
                height: 2,
                storage: crate::engine::terrain::TerrainStorage::Dense(vec![200.0; 4]),
            }),
            source: registered,
        })
        .unwrap();
    let replaced = solve(vec![a.clone(), b.clone()], -1000.0);
    assert!(!replaced.iter().any(|message| matches!(message, CalcMessage::Progress(_, _, status) if status.contains("cached network links"))));
    terrain.local_source_store().replace(Vec::new()).unwrap();
    for _ in 0..2 {
        let unavailable = solve(vec![a.clone(), b.clone()], -1000.0);
        assert!(!unavailable.iter().any(|message| matches!(message, CalcMessage::Progress(_, _, status) if status.contains("cached network links"))), "unavailable registered terrain must never be persisted as a fallback solve");
    }
}

#[test]
fn opened_network_reuses_links_saved_for_the_same_inputs() {
    let _offline = crate::engine::download_tracker::TestOfflineScope::new();
    let root = tempfile::tempdir().unwrap();
    let terrain = Arc::new(TerrainManager::with_config_prepared(
        Some(root.path().join("terrain")),
        TerrainManagerConfig {
            enable_3dep: false,
            enable_3dep_s3_mirror: false,
            enable_glo30: false,
            enable_legacy_skadi_fallback: false,
            ..Default::default()
        },
    ));
    let land_cover = Arc::new(LandCoverManager::new(Some(root.path().join("landcover"))));
    let population = Arc::new(PopulationManager::with_sources(
        Some(root.path().join("population")),
        Vec::new(),
    ));
    let mut a = crate::graph::models::NodeProfile::default().resolve(None);
    a.id = 1;
    a.lat = 47.5;
    a.lon = -122.5;
    a.node_type = crate::graph::models::NodeType::Repeater;
    let mut b = a.clone();
    b.id = 2;
    b.lon += 0.001;
    let solve = |saved_links: Option<SavedLinks>| {
        let (sender, receiver) = std::sync::mpsc::channel();
        LinkSolve {
            cache: None,
            nodes: vec![a.clone(), b.clone()],
            target: None,
            frequency_mhz: 915.0,
            snr_marginal_db: -1000.0,
            ambient_noise: Default::default(),
            propagation: Default::default(),
            land_cover_config: LandCoverConfig {
                enabled: false,
                ..Default::default()
            },
            terrain: terrain.clone(),
            land_cover: land_cover.clone(),
            population: population.clone(),
            lidar_storage: Default::default(),
            population_data_revision: 0,
            propagation_status: "fixture solve".into(),
            cancel: None,
            saved_links,
        }
        .run(sender, Wake::noop());
        receiver.try_iter().collect::<Vec<_>>()
    };
    let inputs_of = |messages: &[CalcMessage]| {
        messages.iter().find_map(|message| match message {
            CalcMessage::LinkInputs(inputs) => Some(inputs.clone()),
            _ => None,
        })
    };
    let reused = |messages: &[CalcMessage]| {
        messages.iter().any(|message| {
            matches!(message, CalcMessage::Progress(_, _, status) if status == "Reused links saved with this network")
        })
    };
    let inputs = inputs_of(&solve(None)).expect("a finished run names its inputs");
    let saved = DirectedLink {
        source_id: 1,
        target_id: 2,
        path_loss_db: 100.0,
        snr_db: 12.5,
        rsl_dbm: -80.0,
        receiver_noise: None,
        provenance: Default::default(),
    };

    let opened = solve(Some(SavedLinks {
        inputs: inputs.clone(),
        links: vec![saved.clone()],
        cache: None,
    }));
    assert!(reused(&opened));
    let published: Vec<_> = opened
        .iter()
        .flat_map(|message| match message {
            CalcMessage::PartialResult(links) => links.clone(),
            _ => Vec::new(),
        })
        .collect();
    assert_eq!(published.len(), 1);
    assert_eq!(published[0].snr_db, saved.snr_db);
    assert!(
        published[0].receiver_noise.is_some(),
        "noise floors are sampled fresh"
    );
    assert_eq!(
        inputs_of(&opened),
        Some(inputs.clone()),
        "reused links stay current"
    );

    let cached_record = PairRecord {
        source: 1,
        target: 2,
        outcome: PairOutcome::evaluated(saved.clone(), -1000.0),
    };
    let mut partial = NetworkLinkCache::new(inputs.clone(), -1000.0);
    partial.append(vec![cached_record]);
    assert!(
        partial.get(2, 1).is_none(),
        "the reverse direction is unknown, not a failed link"
    );
    let resumed = solve(Some(SavedLinks {
        inputs: inputs.clone(),
        links: Vec::new(),
        cache: Some(partial.clone()),
    }));
    let result_records: Vec<_> = resumed
        .iter()
        .flat_map(|message| match message {
            CalcMessage::LinkCacheRecords(records) => records.clone(),
            _ => Vec::new(),
        })
        .collect();
    assert!(
        result_records
            .iter()
            .all(|record| record.source == 2 && record.target == 1),
        "resume must only evaluate the missing direction"
    );
    assert_eq!(result_records.len(), 1);
    assert!(resumed.iter().any(|message|matches!(message,CalcMessage::PartialResult(links) if links.iter().any(|link|link.source_id==1 && link.target_id==2 && link.snr_db==12.5))));
    partial.append(vec![PairRecord {
        source: 2,
        target: 1,
        outcome: PairOutcome::evaluated(
            DirectedLink {
                source_id: 2,
                target_id: 1,
                snr_db: -1001.0,
                ..saved.clone()
            },
            -1000.0,
        ),
    }]);
    let complete = solve(Some(SavedLinks {
        inputs: inputs.clone(),
        links: Vec::new(),
        cache: Some(partial),
    }));
    assert!(
        !complete
            .iter()
            .any(|message| matches!(message, CalcMessage::LinkCacheRecords(_))),
        "known below-margin evidence is reusable and must not be re-evaluated"
    );
    assert!(complete.iter().any(|message|matches!(message,CalcMessage::PartialResult(links) if links.len()==1 && links[0].source_id==1)));
    assert!(matches!(complete.last(), Some(CalcMessage::Finished)));
    let mut pruned = NetworkLinkCache::new(inputs.clone(), -1000.0);
    pruned.append(vec![
        PairRecord {
            source: 1,
            target: 2,
            outcome: PairOutcome::Pruned {
                reason: PruneReason::RadioHorizon,
            },
        },
        PairRecord {
            source: 2,
            target: 1,
            outcome: PairOutcome::Pruned {
                reason: PruneReason::RadioHorizon,
            },
        },
    ]);
    let resumed_pruned = solve(Some(SavedLinks {
        inputs: inputs.clone(),
        links: Vec::new(),
        cache: Some(pruned.clone()),
    }));
    assert!(!resumed_pruned.iter().any(|message| matches!(
        message,
        CalcMessage::PartialResult(_) | CalcMessage::LinkCacheRecords(_)
    )));
    assert!(matches!(resumed_pruned.last(), Some(CalcMessage::Finished)));
    let invalidated = solve(Some(SavedLinks {
        inputs: "d".repeat(64),
        links: Vec::new(),
        cache: Some(pruned),
    }));
    assert!(invalidated.iter().any(|message|matches!(message,CalcMessage::LinkCacheRecords(records) if !records.is_empty())),"changed inputs must start new evidence");

    let edited = solve(Some(SavedLinks {
        inputs: "links saved before an edit".into(),
        links: vec![saved],
        cache: None,
    }));
    assert!(!reused(&edited));
    assert!(inputs_of(&edited).is_some());
}
