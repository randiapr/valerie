// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Pure presentation formatters consumed by ViewModels.

use jiff::Timestamp;

pub fn tokens(n: u64) -> String {
    match n {
        0..1_000 => n.to_string(),
        1_000..1_000_000 => format!("{:.1}k", n as f64 / 1e3),
        _ => format!("{:.2}M", n as f64 / 1e6),
    }
}

/// Relative age computed from an explicit reference timestamp in milliseconds:
/// `"3m ago"`, `"2h ago"`, or `"YYYY-MM-DD"` for timestamps older than 24 hours.
pub fn age_from(ts: Timestamp, now_ms: i64) -> String {
    let secs = (now_ms - ts.as_millisecond()).max(0) / 1000;
    match secs {
        0..60 => format!("{secs}s ago"),
        60..3_600 => format!("{}m ago", secs / 60),
        3_600..86_400 => format!("{}h ago", secs / 3_600),
        _ => ts.strftime("%Y-%m-%d").to_string(),
    }
}

pub fn time_hms(ts: Timestamp) -> String {
    ts.strftime("%H:%M:%S").to_string()
}

pub fn truncate_chars(text: &str, max_chars: usize) -> String {
    text.chars().take(max_chars).collect()
}

#[cfg(test)]
mod tests {
    use jiff::{civil::datetime, tz::Offset};

    use super::*;

    #[test]
    fn formats_token_counts() {
        assert_eq!(tokens(0), "0");
        assert_eq!(tokens(999), "999");
        assert_eq!(tokens(1_000), "1.0k");
        assert_eq!(tokens(1_540), "1.5k");
        assert_eq!(tokens(999_999), "1000.0k");
        assert_eq!(tokens(1_000_000), "1.00M");
        assert_eq!(tokens(2_345_678), "2.35M");
    }

    #[test]
    fn formats_relative_ages_deterministically() {
        let base = Offset::UTC
            .to_timestamp(datetime(2026, 11, 30, 12, 0, 0, 0))
            .unwrap();
        let base_ms = base.as_millisecond();

        assert_eq!(age_from(base, base_ms - 5_000), "0s ago");
        assert_eq!(age_from(base, base_ms + 45_000), "45s ago");
        assert_eq!(age_from(base, base_ms + 59_000), "59s ago");
        assert_eq!(age_from(base, base_ms + 60_000), "1m ago");
        assert_eq!(age_from(base, base_ms + 3_599_000), "59m ago");
        assert_eq!(age_from(base, base_ms + 3_600_000), "1h ago");
        assert_eq!(age_from(base, base_ms + 86_399_000), "23h ago");
        assert_eq!(age_from(base, base_ms + 86_400_000), "2026-11-30");
    }

    #[test]
    fn formats_hms_and_truncates_utf8_safely() {
        let ts = Offset::UTC
            .to_timestamp(datetime(2026, 11, 30, 9, 5, 7, 0))
            .unwrap();
        assert_eq!(time_hms(ts), "09:05:07");
        assert_eq!(truncate_chars("hello", 10), "hello");
        assert_eq!(truncate_chars("héllo 🚀 world", 7), "héllo 🚀");
    }
}
