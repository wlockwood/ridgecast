//! Short-lived encoded metadata reuse across neighboring planning requests.
//! Only opaque hashes are keys; this cache never writes provider data or tokens.
use super::*;
use sha2::{Digest, Sha256};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};
const CAPACITY: usize = 16 * 1024 * 1024;
const ENTRIES: usize = 128;
const TTL: Duration = Duration::from_secs(60);
const OVERHEAD: usize = 256;
struct Entry {
    bytes: Arc<Vec<u8>>,
    expires: Instant,
    touched: Instant,
    charge: usize,
}
struct Cache {
    generation: u64,
    entries: HashMap<String, Entry>,
    bytes: usize,
}
static CACHE: LazyLock<Mutex<Cache>> = LazyLock::new(|| {
    Mutex::new(Cache {
        generation: 0,
        entries: HashMap::new(),
        bytes: 0,
    })
});

pub(super) fn key(method: &str, url: &str, body: &impl serde::Serialize) -> SurfaceResult<String> {
    struct Hashed(Sha256);
    impl std::io::Write for Hashed {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.update(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut hash = Hashed(Sha256::new());
    hash.0.update(method.as_bytes());
    hash.0.update([0]);
    hash.0.update(url.as_bytes());
    hash.0.update([0]);
    serde_json::to_writer(&mut hash, body)
        .map_err(|_| failure("Invalid metadata request identity"))?;
    Ok(format!("{:x}", hash.0.finalize()))
}
pub(super) fn get(key: &str, ctx: &ReadContext) -> SurfaceResult<Option<Arc<Vec<u8>>>> {
    ctx.check()?;
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if cache.generation != ctx.generation {
        cache.entries.clear();
        cache.bytes = 0;
        cache.generation = ctx.generation;
    }
    let now = Instant::now();
    if let Some(entry) = cache.entries.get_mut(key)
        && entry.expires > now
    {
        entry.touched = now;
        return Ok(Some(entry.bytes.clone()));
    }
    if let Some(entry) = cache.entries.remove(key) {
        cache.bytes = cache.bytes.saturating_sub(entry.charge)
    }
    Ok(None)
}
pub(super) fn store(key: String, bytes: Vec<u8>, ctx: &ReadContext) -> SurfaceResult<Arc<Vec<u8>>> {
    ctx.check()?;
    let charge = bytes
        .capacity()
        .saturating_add(key.capacity())
        .saturating_add(OVERHEAD);
    crate::engine::lidar::surface::memory::admit_bytes(charge as u64)?;
    let bytes = Arc::new(bytes);
    if charge > CAPACITY {
        return Ok(bytes);
    }
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    ctx.check()?;
    if cache.generation != ctx.generation {
        cache.entries.clear();
        cache.bytes = 0;
        cache.generation = ctx.generation;
    }
    if let Some(previous) = cache.entries.remove(&key) {
        cache.bytes = cache.bytes.saturating_sub(previous.charge);
    }
    let now = Instant::now();
    let expired: Vec<_> = cache
        .entries
        .iter()
        .filter(|(_, entry)| entry.expires <= now)
        .map(|(key, _)| key.clone())
        .collect();
    for key in expired {
        if let Some(entry) = cache.entries.remove(&key) {
            cache.bytes = cache.bytes.saturating_sub(entry.charge)
        }
    }
    while cache.entries.len() >= ENTRIES || cache.bytes.saturating_add(charge) > CAPACITY {
        let Some(oldest) = cache
            .entries
            .iter()
            .min_by_key(|(_, entry)| entry.touched)
            .map(|(key, _)| key.clone())
        else {
            break;
        };
        if let Some(entry) = cache.entries.remove(&oldest) {
            cache.bytes = cache.bytes.saturating_sub(entry.charge)
        }
    }
    cache.bytes = cache.bytes.saturating_add(charge);
    cache.entries.insert(
        key,
        Entry {
            bytes: bytes.clone(),
            expires: now + TTL,
            touched: now,
            charge,
        },
    );
    Ok(bytes)
}
pub(super) fn encoded(value: &Value) -> SurfaceResult<Vec<u8>> {
    struct Bounded(Vec<u8>);
    impl std::io::Write for Bounded {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            let needed = self
                .0
                .len()
                .checked_add(bytes.len())
                .filter(|size| *size <= MAX_DOCUMENT_BYTES)
                .ok_or_else(|| std::io::Error::other("metadata encoding exceeds limit"))?;
            if needed > self.0.capacity() {
                crate::engine::lidar::surface::memory::reserve_encoded(
                    &mut self.0,
                    bytes.len(),
                    MAX_DOCUMENT_BYTES,
                )
                .map_err(std::io::Error::other)?;
            }
            self.0.extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut encoded = Bounded(Vec::new());
    serde_json::to_writer(&mut encoded, value)
        .map_err(|_| bounded("Metadata encoding exceeds admitted byte allowance"))?;
    Ok(encoded.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::{download_tracker, lidar::cache};
    use std::sync::atomic::AtomicBool;
    fn context() -> ReadContext {
        ReadContext {
            resolution_m: None,
            cancel: Arc::new(AtomicBool::new(false)),
            generation: download_tracker::cancel_all_generation(),
            bounds: crate::engine::lidar::net::world_bounds(),
        }
    }
    #[test]
    fn metadata_cache_bounds_lru_expiry_and_request_identities() {
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let ctx = context();
        {
            let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
            cache.entries.clear();
            cache.bytes = 0;
            cache.generation = ctx.generation;
        }
        let a = key("GET", "https://example.test/search?token=page-one", &()).unwrap();
        let b = key("GET", "https://example.test/search?token=page-two", &()).unwrap();
        assert_ne!(a, b);
        assert!(!a.contains("page-one"));
        let post_a = key(
            "POST",
            "https://example.test/search",
            &json!({"cursor":"one"}),
        )
        .unwrap();
        let post_b = key(
            "POST",
            "https://example.test/search",
            &json!({"cursor":"two"}),
        )
        .unwrap();
        assert_ne!(post_a, post_b);
        for index in 0..5 {
            store(
                format!("entry-{index}"),
                vec![0; MAX_DOCUMENT_BYTES / 2],
                &ctx,
            )
            .unwrap();
        }
        {
            let cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
            assert!(cache.bytes <= CAPACITY);
            assert!(cache.entries.len() <= ENTRIES);
            assert!(!cache.entries.contains_key("entry-0"));
        }
        store(a.clone(), vec![1, 2, 3], &ctx).unwrap();
        assert_eq!(get(&a, &ctx).unwrap().unwrap().as_slice(), [1, 2, 3]);
        CACHE
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entries
            .get_mut(&a)
            .unwrap()
            .expires = Instant::now();
        assert!(get(&a, &ctx).unwrap().is_none());
        ctx.cancel.store(true, std::sync::atomic::Ordering::Release);
        assert_eq!(get(&b, &ctx).unwrap_err().code, SurfaceErrorCode::Canceled);
    }
}
