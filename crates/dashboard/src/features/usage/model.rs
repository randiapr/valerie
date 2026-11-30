// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Usage Model: API queries and selectable reporting periods.

use valerie_types::UsageSummary;

use crate::model::error::ApiError;
use crate::model::http;

pub const PERIOD_OPTIONS: [u32; 3] = [7, 30, 90];
pub const DEFAULT_DAYS: u32 = 30;

pub fn usage_url(days: u32) -> String {
    format!("/api/usage?days={days}")
}

pub async fn fetch_usage(days: u32) -> Result<UsageSummary, ApiError> {
    http::get_json(&usage_url(days)).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_usage_url() {
        assert_eq!(usage_url(7), "/api/usage?days=7");
        assert_eq!(usage_url(DEFAULT_DAYS), "/api/usage?days=30");
    }
}
