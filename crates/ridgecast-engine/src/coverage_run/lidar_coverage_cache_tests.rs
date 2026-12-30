use super::*;

#[test]
fn categorical_fallback_cache_cannot_suppress_a_later_lidar_attempt() {
    assert!(!coverage_cache_entry_is_usable(true, true, 0));
    assert!(coverage_cache_entry_is_usable(true, true, 42));
    assert!(coverage_cache_entry_is_usable(true, false, 0));
    assert!(!coverage_cache_entry_is_usable(false, false, 42));
}
