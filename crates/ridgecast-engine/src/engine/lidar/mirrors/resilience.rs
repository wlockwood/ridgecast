//! Equivalent object-store URL aliases share one backend.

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

#[cfg(test)]
mod tests {
    use super::*;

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
}
