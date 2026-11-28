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

/// Whole objects use least outstanding work, with oldest selection breaking ties.
/// Ranges use stable object affinity: a mirror may expose a different ETag even
/// for identical bytes. Never rotate each range onto a different validator.
pub(super) fn select(
    candidates: &[(usize, String)],
    affinity: Option<&str>,
    preferred: Option<usize>,
) -> Option<(usize, Lease)> {
    let mut routing = ROUTING.lock().unwrap_or_else(|e| e.into_inner());
    let selected = candidates.iter().min_by_key(|(index, group)| {
        let state = routing.backends.get(group);
        match affinity {
            Some(identity) => (
                usize::from(preferred != Some(*index)),
                affinity_score(identity, group),
                *index,
            ),
            None => (
                state.map_or(0, |state| state.active),
                state.map_or(0, |state| state.picked),
                *index,
            ),
        }
    })?;
    let (index, group) = selected;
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
    Some((*index, Lease(group.clone())))
}

fn affinity_score(identity: &str, group: &str) -> u64 {
    // Fixed FNV-1a, independent of process hash seeds and caller scheduling.
    identity
        .bytes()
        .chain([0])
        .chain(group.bytes())
        .fold(0xcbf29ce484222325, |hash, byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x100000001b3)
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn object_affinity_survives_other_work_and_mirror_order_changes() {
        let candidates = vec![(0, "affinity-one".into()), (1, "affinity-two".into())];
        let (first, lease) = select(&candidates, Some("canonical/object"), None).unwrap();
        let (again, other) = select(&candidates, Some("canonical/object"), None).unwrap();
        assert_eq!(first, again);
        drop((lease, other));
        let reversed = vec![candidates[1].clone(), candidates[0].clone()];
        assert_eq!(
            select(&reversed, Some("canonical/object"), None).unwrap().0,
            first
        );
        let choices: std::collections::HashSet<_> = (0..64)
            .map(|n| {
                select(&candidates, Some(&format!("canonical/{n}")), None)
                    .unwrap()
                    .0
            })
            .collect();
        assert_eq!(choices.len(), 2);
    }
}
