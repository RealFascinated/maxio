use std::time::Duration;

use maxio::cache::MetricsLruCache;
use maxio::metrics::rolling::RollingWindow;

#[test]
fn rolling_latency_averages_recent_samples() {
    let window = RollingWindow::<f64>::new(Duration::from_secs(15));
    window.record(0.1);
    window.record(0.2);
    let avg = window.average_seconds().unwrap();
    assert!((avg - 0.15).abs() < 0.001);
}

#[test]
fn rolling_bytes_window_computes_rate() {
    let window = RollingWindow::<u64>::new(Duration::from_secs(10));
    window.record(1_000);
    window.record(2_000);
    let rate = window.bytes_per_sec();
    assert!((rate - 300.0).abs() < 0.001);
}

#[test]
fn rolling_count_window_computes_ops_per_sec() {
    let window = RollingWindow::<()>::new(Duration::from_secs(10));
    window.record(());
    window.record(());
    window.record(());
    let rate = window.ops_per_sec();
    assert!((rate - 0.3).abs() < 0.001);
}

#[test]
fn metrics_lru_evicts_when_at_capacity() {
    let cache = MetricsLruCache::<&str, &str>::new(None, "test", 2);
    cache.insert("first", "1");
    cache.insert("second", "2");
    cache.get(&"first");
    cache.insert("third", "3");

    assert_eq!(cache.get(&"first"), Some("1"));
    assert_eq!(cache.get(&"second"), None);
    assert_eq!(cache.get(&"third"), Some("3"));
}
