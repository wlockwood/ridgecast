//! Admission accounts for equivalent storage backends, never dataset selection.
use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

#[derive(Default)]
struct Backend {
    active: usize,
    picked: u64,
}
#[derive(Default)]
struct Routing {
    sequence: u64,
    backends: HashMap<String, Backend>,
}
static ROUTING: LazyLock<Mutex<Routing>> = LazyLock::new(|| Mutex::new(Routing::default()));

/// Held through the complete fetch, including provider admission and body reads.
pub(super) struct Lease(String);
impl Drop for Lease {
    fn drop(&mut self) {
        if let Some(backend) = ROUTING
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .backends
            .get_mut(&self.0)
        {
            backend.active = backend.active.saturating_sub(1);
        }
    }
}

pub(super) struct Candidate {
    pub index: usize,
    pub backend: String,
    pub admission: u8,
    pub strikes: u32,
    pub affinity: Option<usize>,
}

/// Whole objects favor the least busy eligible backend. Ranged reads keep
/// their validated entity pin and use the weighted object order for failover.
pub(super) fn select(candidates: &[Candidate], preferred: Option<usize>) -> Option<(usize, Lease)> {
    let mut routing = ROUTING.lock().unwrap_or_else(|e| e.into_inner());
    let selected = candidates.iter().min_by_key(|candidate| {
        let state = routing.backends.get(&candidate.backend);
        let (first, second) = candidate.affinity.map_or_else(
            || {
                (
                    state.map_or(0, |state| state.active),
                    state.map_or(0, |state| state.picked),
                )
            },
            |rank| {
                (
                    usize::from(!matches!(preferred, Some(index) if index == candidate.index)),
                    rank as u64,
                )
            },
        );
        // Keep an established pin unless that endpoint is currently deferred.
        let admission = if preferred == Some(candidate.index) && candidate.admission < 2 {
            0
        } else {
            candidate.admission
        };
        (
            admission,
            if candidate.affinity.is_some() {
                0
            } else {
                candidate.strikes
            },
            first,
            second,
            candidate.index,
        )
    })?;
    let group = &selected.backend;
    // Bound idle history without ever discarding accounting for a live lease.
    if routing.backends.len() >= 256
        && !routing.backends.contains_key(group)
        && let Some(oldest) = routing
            .backends
            .iter()
            .filter(|(_, state)| state.active == 0)
            .min_by_key(|(_, state)| state.picked)
            .map(|(group, _)| group.clone())
    {
        routing.backends.remove(&oldest);
    }
    routing.sequence = routing.sequence.wrapping_add(1);
    let sequence = routing.sequence;
    let state = routing.backends.entry(group.clone()).or_default();
    state.active += 1;
    state.picked = sequence;
    Some((selected.index, Lease(group.clone())))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pinned_ranges_keep_their_mirror_until_it_defers() {
        let mut candidates = [
            Candidate {
                index: 0,
                backend: "affinity-one".into(),
                admission: 1,
                strikes: 1,
                affinity: Some(1),
            },
            Candidate {
                index: 1,
                backend: "affinity-two".into(),
                admission: 1,
                strikes: 0,
                affinity: Some(0),
            },
        ];
        assert_eq!(select(&candidates, None).unwrap().0, 1);
        assert_eq!(select(&candidates, Some(0)).unwrap().0, 0);
        candidates[0].admission = 2;
        assert_eq!(select(&candidates, Some(0)).unwrap().0, 1);
    }
}
