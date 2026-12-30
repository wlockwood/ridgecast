use super::*;

#[test]
fn stopping_link_calculation_releases_its_download_scope() {
    use crate::engine::download_tracker::{current_task_active, with_task_cancellation};

    let cancel = LinkCalculationCancel::new();
    let solve = cancel.solve.clone();
    with_task_cancellation(cancel.downloads.clone(), || {
        assert!(current_task_active());
        drop(cancel);
        assert!(solve.load(Ordering::Acquire));
        assert!(!current_task_active());
    });
}

#[test]
fn calculation_backlog_spans_frames_and_finishes_after_all_prior_messages() {
    let (tx, rx) = std::sync::mpsc::channel();
    for index in 0..20 {
        tx.send(CalcMessage::PartialResult(vec![DirectedLink {
            source_id: index,
            target_id: index + 1,
            path_loss_db: 100.0,
            snr_db: 20.0,
            rsl_dbm: -80.0,
            receiver_noise: None,
            provenance: Default::default(),
        }]))
        .unwrap();
    }
    tx.send(CalcMessage::Finished).unwrap();
    drop(tx);
    let first = calc_frame_messages(&rx);
    assert_eq!(
        first.messages.len(),
        8,
        "a frame must leave excess work queued"
    );
    assert!(first.budget_exhausted);
    assert!(
        !first.disconnected,
        "queued messages must precede disconnect handling"
    );
    assert!(
        !first
            .messages
            .iter()
            .any(|message| matches!(message, CalcMessage::Finished))
    );
    let mut delivered = first.messages;
    let mut saw_disconnect = false;
    while !saw_disconnect {
        let frame = calc_frame_messages(&rx);
        assert!(frame.messages.len() <= 8);
        delivered.extend(frame.messages);
        saw_disconnect = frame.disconnected;
    }
    assert_eq!(delivered.len(), 21);
    let mut applied_ids = Vec::new();
    for message in delivered {
        match message {
            CalcMessage::PartialResult(links) => {
                applied_ids.extend(links.into_iter().map(|link| link.source_id));
            }
            CalcMessage::Finished => {
                assert_eq!(
                    applied_ids,
                    (0..20).collect::<Vec<_>>(),
                    "Finished must follow application of every earlier link"
                );
            }
            _ => panic!("unexpected message"),
        }
    }
}

#[test]
fn empty_connected_calculation_channel_does_not_end_the_run() {
    let (_tx, rx) = std::sync::mpsc::channel();
    let frame = calc_frame_messages(&rx);
    assert!(frame.messages.is_empty());
    assert!(!frame.disconnected);
    assert!(!frame.budget_exhausted);
}

#[test]
fn site_score_signatures_are_not_recompared_every_frame_but_setting_changes_are_immediate() {
    let mut caches = NodeSiteScoreCaches::default();
    let t0 = std::time::Instant::now();
    // Nothing has been compared yet, so the first scan is due.
    assert_eq!(caches.rescan_wait(false, 5, t0), None);
    caches.sync_settings(false, 5);
    caches.last_scan = Some(t0);
    let quarter = NodeSiteScoreCaches::RESCAN_INTERVAL / 4;
    assert_eq!(
        caches.rescan_wait(false, 5, t0 + quarter),
        Some(NodeSiteScoreCaches::RESCAN_INTERVAL - quarter)
    );
    assert_eq!(
        caches.rescan_wait(false, 5, t0 + NodeSiteScoreCaches::RESCAN_INTERVAL),
        None
    );
    // Changed scoring settings are never delayed, and the other bucket is independent.
    assert_eq!(caches.rescan_wait(false, 6, t0 + quarter), None);
    assert_eq!(caches.rescan_wait(true, 5, t0 + quarter), None);
}

#[test]
fn dual_node_site_score_caches_retain_area_and_population_across_toggles() {
    let mut caches = NodeSiteScoreCaches::default();
    caches.sync_settings(false, 100);
    caches.sync_settings(true, 200);
    let generation = caches.generation;

    let area_score = crate::engine::site_finder::SiteScoreBreakdown {
        score: 12.5,
        ..Default::default()
    };
    let pop_score = crate::engine::site_finder::SiteScoreBreakdown {
        score: 999.0,
        ..Default::default()
    };

    caches.insert_if_current(generation, false, 1, 77, area_score);
    caches.insert_if_current(generation, true, 1, 77, pop_score);

    // Changing area settings invalidates only the area bucket and keeps population intact.
    caches.sync_settings(false, 101);
    assert!(caches.get(false, 1).is_none());
    assert_eq!(caches.get(true, 1).map(|s| s.score), Some(999.0));

    // Stale generation writes are ignored; current generation writes succeed.
    caches.insert_if_current(generation.wrapping_add(1), false, 1, 77, Default::default());
    assert!(caches.get(false, 1).is_none());
    caches.insert_if_current(
        caches.generation,
        false,
        1,
        77,
        crate::engine::site_finder::SiteScoreBreakdown {
            score: 15.0,
            ..Default::default()
        },
    );
    assert_eq!(caches.get(false, 1).map(|s| s.score), Some(15.0));
    assert_eq!(caches.get(true, 1).map(|s| s.score), Some(999.0));
}
