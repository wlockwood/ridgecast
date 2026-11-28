//! Batch-level progress, keyed by transfer rather than the last worker to write.
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Phase {
    Waiting,
    Connecting,
    Receiving,
}
struct Request {
    phase: Phase,
    host: String,
    backend: String,
}
#[derive(Default)]
pub(super) struct Activity {
    next: u64,
    dirty: bool,
    requests: BTreeMap<u64, Request>,
    fallback: String,
    emitted: Option<(String, Instant)>,
}
impl Activity {
    pub(super) fn begin(&mut self) -> u64 {
        self.dirty = true;
        self.next = self.next.wrapping_add(1);
        self.requests.insert(
            self.next,
            Request {
                phase: Phase::Waiting,
                host: String::new(),
                backend: String::new(),
            },
        );
        self.next
    }
    pub(super) fn update(&mut self, id: u64, phase: Phase, url: &str) {
        if let Some(request) = self.requests.get_mut(&id) {
            self.dirty = true;
            request.phase = phase;
            request.host = reqwest::Url::parse(url)
                .ok()
                .and_then(|url| url.host_str().map(str::to_owned))
                .unwrap_or_default();
            request.backend = crate::engine::lidar::mirrors::resilience::host_group(url);
        }
    }
    pub(super) fn finish(&mut self, id: u64) {
        self.dirty |= self.requests.remove(&id).is_some();
    }
    pub(super) fn fallback(&mut self, text: String) {
        self.dirty |= self.fallback != text;
        self.fallback = text;
    }
    fn summary(&self) -> String {
        let Some(phase) = self.requests.values().map(|request| request.phase).max() else {
            return self.fallback.clone();
        };
        let requests: Vec<_> = self
            .requests
            .values()
            .filter(|request| request.phase == phase)
            .collect();
        let sources: std::collections::BTreeSet<_> = requests
            .iter()
            .map(|request| request.backend.as_str())
            .collect();
        let hosts: std::collections::BTreeSet<_> = requests
            .iter()
            .map(|request| request.host.as_str())
            .filter(|host| !host.is_empty())
            .collect();
        let action = match phase {
            Phase::Waiting => "Waiting for connection slots",
            Phase::Connecting => "Connecting",
            Phase::Receiving => "Receiving bytes",
        };
        let hosts = hosts.into_iter().take(3).collect::<Vec<_>>().join(", ");
        format!(
            "{action}: {} requests, {} sources{}{}",
            requests.len(),
            sources.len(),
            if hosts.is_empty() { "" } else { " — " },
            hosts
        )
    }

    pub(super) fn publish(&mut self, now: Instant) -> Option<String> {
        if !self.dirty
            || self.emitted.as_ref().is_some_and(|(_, when)| {
                now.saturating_duration_since(*when) < Duration::from_millis(750)
            })
        {
            return None;
        }
        self.dirty = false;
        let text = self.summary();
        if self.emitted.as_ref().is_some_and(|(last, _)| *last == text) {
            return None;
        }
        self.emitted = Some((text.clone(), now));
        Some(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn receiving_is_not_overwritten_by_another_workers_connection_or_wait() {
        let mut activity = Activity::default();
        let first = activity.begin();
        activity.update(first, Phase::Receiving, "https://one.example/a");
        let second = activity.begin();
        activity.update(second, Phase::Connecting, "https://two.example/b");
        let third = activity.begin();
        activity.update(third, Phase::Waiting, "https://three.example/c");
        assert!(activity.summary().starts_with("Receiving bytes"));
        activity.finish(first);
        assert!(activity.summary().starts_with("Connecting"));
        activity.finish(second);
        assert!(activity.summary().starts_with("Waiting"));
        activity.finish(third);
        activity.fallback("Preparing LiDAR data".into());
        assert_eq!(activity.summary(), "Preparing LiDAR data");
    }
    #[test]
    fn activity_updates_have_a_readable_dwell_time_and_idle_flush() {
        let now = Instant::now();
        let mut activity = Activity::default();
        let first = activity.begin();
        activity.update(first, Phase::Receiving, "https://one.example/a");
        assert!(activity.publish(now).is_some());
        let second = activity.begin();
        activity.update(second, Phase::Receiving, "https://two.example/b");
        assert!(activity.publish(now + Duration::from_millis(100)).is_none());
        assert!(activity.publish(now + Duration::from_secs(1)).is_some());
        assert!(activity.publish(now + Duration::from_secs(2)).is_none());
    }
    #[test]
    fn equivalent_s3_names_count_as_one_source_in_the_activity_summary() {
        let mut activity = Activity::default();
        let a = activity.begin();
        activity.update(
            a,
            Phase::Receiving,
            "https://usgs-lidar-public.s3.amazonaws.com/project/a",
        );
        let b = activity.begin();
        activity.update(
            b,
            Phase::Receiving,
            "https://s3-us-west-2.amazonaws.com/usgs-lidar-public/project/b",
        );
        assert!(activity.summary().contains("2 requests"));
        assert!(activity.summary().contains("1 source"));
    }
}
