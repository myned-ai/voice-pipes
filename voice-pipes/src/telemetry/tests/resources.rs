use super::*;
use std::time::Duration;

#[test]
fn parse_statm_calculates_bytes_accurately() {
    // 16384 resident pages * 4096 = 67,108,864 bytes (64 MB)
    let sample = "32768 16384 4096 128 0 8192 0\n";
    assert_eq!(parse_statm_rss(sample), Some(67_108_864));
}

#[test]
fn parse_statm_handles_empty_or_invalid() {
    assert_eq!(parse_statm_rss(""), None);
    assert_eq!(parse_statm_rss("invalid_string"), None);
}

#[test]
fn parse_stat_cpu_ticks_with_special_comm() {
    // comm with spaces and parentheses: (voice pipes (worker))
    let sample = "1234 (voice pipes (worker)) S 1 1234 1234 0 -1 4194304 100 0 0 0 150 50 0 0";
    // utime = 150, stime = 50 -> 200 ticks * 10 = 2000 ms
    assert_eq!(parse_stat_cpu_ticks(sample), Some(2000));
}

#[test]
fn parse_cgroup_cpu_extracts_usage_usec() {
    let sample = "usage_usec 4500000\nuser_usec 3500000\nsystem_usec 1000000\n";
    // 4500000 usec = 4500 ms
    assert_eq!(parse_cgroup_cpu_usec(sample), Some(4500));
}

#[test]
fn parse_cgroup_memory_trims_and_parses() {
    let sample = "  83886080\n";
    assert_eq!(parse_cgroup_memory(sample), Some(83_886_080));
}

#[test]
fn compute_turn_resources_calculates_delta_and_percent() {
    let t0 = Instant::now();
    let start = ProcessSample {
        timestamp: t0,
        cpu_time_ms: 1000,
        rss_bytes: 60_000_000,
    };
    let end = ProcessSample {
        timestamp: t0 + Duration::from_millis(500),
        cpu_time_ms: 1250, // 250ms CPU time in 500ms wall time = 50% CPU
        rss_bytes: 62_000_000,
    };

    let usage =
        compute_turn_resources(Some(start), Some(end)).expect("should compute resource usage");

    assert_eq!(usage.cpu_time_ms, Some(250));
    assert_eq!(usage.rss_bytes, Some(62_000_000));
    assert_eq!(usage.rss_delta_bytes, Some(2_000_000));
    if let Some(pct) = usage.cpu_percent {
        assert!((pct - 50.0).abs() < 1.0, "CPU percent should be ~50%");
    }
}
