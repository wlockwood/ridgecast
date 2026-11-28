//! Host health is independent of asset identity. S3 URL aliases share admission.
use std::collections::HashMap;
use std::time::{Duration, Instant};

#[derive(Default)]
pub(super) struct Health {
    endpoints: HashMap<String, (u32, Instant)>,
    retry_after: HashMap<String, Instant>,
}

impl Health {
    pub fn available(&self, endpoint: &str, now: Instant) -> bool {
        self.remaining(endpoint, now).is_zero()
    }

    pub fn success(&mut self, endpoint: &str) {
        self.endpoints.remove(endpoint);
    }

    pub fn defer(&mut self, endpoint: String, until: Instant) {
        if self.retry_after.len() >= 256 {
            let now = Instant::now();
            self.retry_after.retain(|_, until| *until > now);
        }
        if self.retry_after.len() < 256 || self.retry_after.contains_key(&endpoint) {
            let entry = self.retry_after.entry(endpoint).or_insert(until);
            *entry = (*entry).max(until);
        }
    }

    pub fn remaining(&self, endpoint: &str, now: Instant) -> Duration {
        self.endpoints
            .get(endpoint)
            .map_or(Duration::ZERO, |(_, until)| {
                until.saturating_duration_since(now)
            })
            .max(
                self.retry_after
                    .get(endpoint)
                    .map_or(Duration::ZERO, |until| until.saturating_duration_since(now)),
            )
    }

    pub fn failure(&mut self, endpoint: String, now: Instant) {
        let failures = self
            .endpoints
            .get(&endpoint)
            .map_or(1, |(n, _)| n.saturating_add(1));
        if self.endpoints.len() >= 256 && !self.endpoints.contains_key(&endpoint) {
            self.endpoints.retain(|_, (_, until)| *until > now);
            if self.endpoints.len() >= 256 {
                return;
            }
        }
        let seconds = 5u64.saturating_mul(1 << failures.min(3).saturating_sub(1));
        self.endpoints
            .insert(endpoint, (failures, now + Duration::from_secs(seconds)));
    }
}

pub(crate) fn host_group(url: &str) -> String {
    let Ok(url) = reqwest::Url::parse(url) else {
        return url.to_string();
    };
    let host = url.host_str().unwrap_or_default();
    if matches!(
        host,
        "usgs-lidar-public.s3.amazonaws.com"
            | "usgs-lidar-public.s3-us-west-2.amazonaws.com"
            | "usgs-lidar-public.s3.us-west-2.amazonaws.com"
    ) || (host == "s3-us-west-2.amazonaws.com" && url.path().starts_with("/usgs-lidar-public/"))
    {
        return "aws-usgs-lidar-public".to_string();
    }
    if matches!(
        host,
        "noaa-nos-coastal-lidar-pds.s3.amazonaws.com"
            | "noaa-nos-coastal-lidar-pds.s3.us-east-1.amazonaws.com"
    ) {
        return "aws-noaa-coastal-lidar".to_string();
    }
    // Virtual-host and path-style addresses of any AWS bucket share capacity.
    if let Some(prefix) = host.strip_suffix(".amazonaws.com") {
        let bucket = if prefix == "s3" || prefix.starts_with("s3.") || prefix.starts_with("s3-") {
            url.path_segments()
                .and_then(|mut parts| parts.next())
                .filter(|part| !part.is_empty())
        } else {
            prefix.split_once(".s3").and_then(|(bucket, suffix)| {
                (suffix.is_empty() || suffix.starts_with('.') || suffix.starts_with('-'))
                    .then_some(bucket)
            })
        };
        if let Some(bucket) = bucket {
            return match bucket {
                "usgs-lidar-public" => "aws-usgs-lidar-public".into(),
                "noaa-nos-coastal-lidar-pds" => "aws-noaa-coastal-lidar".into(),
                _ => format!("aws-s3:{bucket}"),
            };
        }
    }
    url.origin().ascii_serialization()
}

pub(super) fn endpoint(url: &str) -> String {
    reqwest::Url::parse(url).map_or_else(
        |_| url.to_string(),
        |url| url.origin().ascii_serialization(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failing_endpoint_is_skipped_until_cooldown_and_success_resets_it() {
        let now = Instant::now();
        let mut health = Health::default();
        health.failure("one".into(), now);
        assert!(!health.available("one", now));
        assert!(health.available("two", now));
        assert!(health.available("one", now + Duration::from_secs(5)));
        health.success("one");
        assert!(health.available("one", now));
    }

    #[test]
    fn s3_aliases_share_a_concurrency_group_without_changing_asset_urls() {
        assert_eq!(
            host_group("https://s3-us-west-2.amazonaws.com/usgs-lidar-public/project/ept.json"),
            host_group("https://usgs-lidar-public.s3.us-west-2.amazonaws.com/project/ept.json")
        );
        assert_ne!(
            host_group("https://independent.example/a"),
            host_group("https://other.example/a")
        );
    }

    #[test]
    fn generic_s3_bucket_aliases_share_one_backend_capacity() {
        assert_eq!(
            host_group("https://balanced-bucket.s3.us-east-2.amazonaws.com/a"),
            host_group("https://s3.us-east-2.amazonaws.com/balanced-bucket/b")
        );
        assert_ne!(
            host_group("https://balanced-bucket.s3.us-east-2.amazonaws.com/a"),
            host_group("https://other-bucket.s3.us-east-2.amazonaws.com/a")
        );
    }

    #[test]
    fn explicit_retry_after_survives_failures_and_sibling_success() {
        let now = Instant::now();
        let mut health = Health::default();
        health.defer("provider".into(), now + Duration::from_secs(60));
        health.failure("provider".into(), now);
        assert_eq!(health.remaining("provider", now), Duration::from_secs(60));
        health.success("provider");
        assert_eq!(health.remaining("provider", now), Duration::from_secs(60));
    }
}
