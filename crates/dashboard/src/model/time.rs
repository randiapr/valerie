// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Platform-safe wall-clock timestamp helper.

/// Current UTC Unix timestamp in milliseconds (`js_sys::Date::now` on wasm32, `SystemTime` on
/// native hosts).
pub fn now_millis() -> i64 {
    #[cfg(target_arch = "wasm32")]
    {
        js_sys::Date::now() as i64
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as i64)
    }
}
