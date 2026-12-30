use super::ept::stream_tile_results;

use super::*;

#[test]
fn idle_tick_flushes_pending_readiness_before_a_silent_peer_finishes() {
    let (acknowledge, received) = std::sync::mpsc::sync_channel(1);
    let received = std::sync::Mutex::new(received);
    let mut pending = false;
    let mut failed = false;
    let count = stream_tile_results(
        &[0, 1],
        |tile| {
            if *tile == 1
                && received
                    .lock()
                    .unwrap()
                    .recv_timeout(std::time::Duration::from_secs(2))
                    .is_err()
            {
                return Err(SurfaceError::new(
                    SurfaceErrorCode::SurfaceIncomplete,
                    "pending readiness was never flushed",
                ));
            }
            Ok(tile.to_string())
        },
        |event| match event {
            TileFetchProgress::Ready(key) if key == "0" => pending = true,
            TileFetchProgress::Idle if pending => {
                pending = false;
                acknowledge.send(()).unwrap();
            }
            TileFetchProgress::Unavailable(_) => failed = true,
            _ => {}
        },
    )
    .unwrap();
    assert!(!failed);
    assert_eq!(count, 2);
}

#[test]
fn completed_peer_is_reported_before_the_slow_peer_finishes() {
    let (acknowledge, received) = std::sync::mpsc::sync_channel(1);
    let received = std::sync::Mutex::new(received);
    let mut failed = false;
    let count = stream_tile_results(
        &[0, 1],
        |tile| {
            if *tile == 1
                && received
                    .lock()
                    .unwrap()
                    .recv_timeout(std::time::Duration::from_secs(2))
                    .is_err()
            {
                return Err(SurfaceError::new(
                    SurfaceErrorCode::SurfaceIncomplete,
                    "completed peer was hidden by a batch barrier",
                ));
            }
            Ok(tile.to_string())
        },
        |event| match event {
            TileFetchProgress::Unavailable(_) => failed = true,
            TileFetchProgress::Ready(key) if key == "0" => {
                acknowledge.send(()).unwrap();
            }
            _ => {}
        },
    )
    .unwrap();
    assert!(
        !failed,
        "a slow tile prevented completed readiness from being published"
    );
    assert_eq!(count, 2);
}

#[test]
fn unavailable_tile_is_reported_without_crediting_it_as_ready() {
    let mut ready = Vec::new();
    let mut failures = Vec::new();
    let count = stream_tile_results(
        &[0, 1],
        |tile| {
            if *tile == 1 {
                Err(SurfaceError::new(
                    SurfaceErrorCode::PdalFailed,
                    "missing tile",
                ))
            } else {
                Ok("ready".to_string())
            }
        },
        |event| match event {
            TileFetchProgress::Ready(key) => ready.push(key),
            TileFetchProgress::Unavailable(error) => failures.push(error),
            TileFetchProgress::Idle => {}
        },
    )
    .unwrap();
    assert_eq!(count, 1);
    assert_eq!(ready, ["ready"]);
    assert_eq!(failures.len(), 1);
}
