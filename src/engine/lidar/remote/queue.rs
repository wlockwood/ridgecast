//! Bounded blocking work for independent remote files. The transport still
//! owns the global and per-provider HTTP limits.
use crate::engine::download_tracker;
use crate::engine::lidar::{SurfaceResult, net, surface::memory};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// Drain jobs without waiting for a slow file before handing off a later
/// completion. Results and UI progress are delivered on the calling worker.
pub(crate) fn drain<T: Send>(
    jobs: usize,
    bytes_per_worker: u64,
    work: impl Fn(usize, &AtomicBool, &mut dyn FnMut(T)) -> SurfaceResult<()> + Sync,
    mut report: impl FnMut(T),
) -> SurfaceResult<()> {
    if jobs == 0 {
        return Ok(());
    }
    let available = memory::available();
    let workers = jobs
        .min(net::controlled::HTTP_SLOTS)
        .min((available / bytes_per_worker).max(1) as usize);
    let abort = AtomicBool::new(false);
    if workers == 1 {
        for index in 0..jobs {
            work(index, &abort, &mut report)?;
        }
        return Ok(());
    }

    let policy = download_tracker::current_download_policy();
    let task = download_tracker::current_task_cancellation();
    let trigger = download_tracker::current_trigger();
    let context = download_tracker::current_request_context();
    let batch = net::current_transfer_batch();
    let next = AtomicUsize::new(0);
    std::thread::scope(|scope| {
        let (send, receive) = std::sync::mpsc::sync_channel(workers);
        for _ in 0..workers {
            let (send, work, next, abort) = (send.clone(), &work, &next, &abort);
            let (task, context, batch) = (task.clone(), context.clone(), batch.clone());
            scope.spawn(move || {
                let _trigger = download_tracker::set_download_trigger(trigger);
                let _context = context.map(download_tracker::set_download_context);
                let _batch = net::enter_transfer_batch(batch);
                let run = || {
                    download_tracker::with_download_policy(policy, || {
                        memory::with_available(available / workers as u64, || {
                            while !abort.load(Ordering::Acquire) {
                                let index = next.fetch_add(1, Ordering::Relaxed);
                                if index >= jobs {
                                    break;
                                }
                                let result = work(index, abort, &mut |event| {
                                    let _ = send.send(Ok(event));
                                });
                                if let Err(error) = result {
                                    abort.store(true, Ordering::Release);
                                    let _ = send.send(Err(error));
                                    break;
                                }
                            }
                        });
                    });
                };
                if let Some(task) = task {
                    download_tracker::with_task_cancellation(task, run);
                } else {
                    run();
                }
            });
        }
        drop(send);
        let mut failure = None;
        for event in receive {
            match event {
                Ok(event) if failure.is_none() => report(event),
                Ok(_) => {}
                Err(error) => {
                    failure.get_or_insert(error);
                }
            }
        }
        failure.map_or(Ok(()), Err)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Mutex, mpsc};
    use std::time::Duration;

    #[test]
    fn a_slow_file_does_not_hold_up_the_next_file() {
        let (release, blocked) = mpsc::channel();
        let blocked = Mutex::new(blocked);
        let mut order = Vec::new();
        drain(
            2,
            1,
            |index, _, emit| {
                if index == 0 {
                    blocked
                        .lock()
                        .unwrap()
                        .recv_timeout(Duration::from_secs(3))
                        .unwrap();
                }
                emit(index);
                Ok(())
            },
            |index| {
                order.push(index);
                if index == 1 {
                    release.send(()).unwrap();
                }
            },
        )
        .unwrap();
        assert_eq!(order, [1, 0]);
    }
}
