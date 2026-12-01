// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Client-side credential storage: bearer token in `localStorage` and the active `x-csrf-token`
//! JSON profile in memory (backed server-side by `tower-sessions`).

use std::sync::Mutex;
#[cfg(not(target_arch = "wasm32"))]
use std::sync::atomic::{AtomicBool, Ordering};

#[cfg(target_arch = "wasm32")]
const TOKEN_KEY: &str = "valerie_api_token";
#[cfg(target_arch = "wasm32")]
const SIDEBAR_COLLAPSED_KEY: &str = "valerie_sidebar_collapsed";

static CSRF_TOKEN: Mutex<Option<String>> = Mutex::new(None);

#[cfg(not(target_arch = "wasm32"))]
static TEST_TOKEN: Mutex<String> = Mutex::new(String::new());
#[cfg(not(target_arch = "wasm32"))]
static TEST_SIDEBAR_COLLAPSED: AtomicBool = AtomicBool::new(false);

#[cfg(target_arch = "wasm32")]
fn local_storage() -> Option<web_sys::Storage> {
    web_sys::window()?.local_storage().ok()?
}

pub fn load_token() -> String {
    #[cfg(target_arch = "wasm32")]
    {
        local_storage()
            .and_then(|s| s.get_item(TOKEN_KEY).ok().flatten())
            .unwrap_or_default()
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        TEST_TOKEN.lock().map(|g| g.clone()).unwrap_or_default()
    }
}

pub fn save_token(token: &str) {
    #[cfg(target_arch = "wasm32")]
    {
        if let Some(s) = local_storage() {
            let _ = if token.is_empty() {
                s.remove_item(TOKEN_KEY)
            } else {
                s.set_item(TOKEN_KEY, token)
            };
        }
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        if let Ok(mut g) = TEST_TOKEN.lock() {
            g.clear();
            g.push_str(token);
        }
    }
}

pub fn load_csrf_token() -> Option<String> {
    CSRF_TOKEN.lock().ok().and_then(|g| g.clone())
}

pub fn save_csrf_token(raw: &str) {
    if let Ok(mut g) = CSRF_TOKEN.lock() {
        *g = (!raw.is_empty()).then(|| raw.to_owned());
    }
}

pub fn clear_csrf_token() {
    if let Ok(mut g) = CSRF_TOKEN.lock() {
        *g = None;
    }
}

pub fn clear_session() {
    save_token("");
    clear_csrf_token();
}

pub fn load_sidebar_collapsed() -> bool {
    #[cfg(target_arch = "wasm32")]
    {
        local_storage()
            .and_then(|s| s.get_item(SIDEBAR_COLLAPSED_KEY).ok().flatten())
            .is_some_and(|v| v == "1" || v == "true")
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        TEST_SIDEBAR_COLLAPSED.load(Ordering::Relaxed)
    }
}

pub fn save_sidebar_collapsed(collapsed: bool) {
    #[cfg(target_arch = "wasm32")]
    {
        if let Some(s) = local_storage() {
            let _ = s.set_item(SIDEBAR_COLLAPSED_KEY, if collapsed { "1" } else { "0" });
        }
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        TEST_SIDEBAR_COLLAPSED.store(collapsed, Ordering::Relaxed);
    }
}

/// Percent-encodes a query parameter value (`encodeURIComponent` in the browser, RFC 3986
/// fallback on native host tests).
pub fn encode_query_value(value: &str) -> String {
    #[cfg(target_arch = "wasm32")]
    {
        js_sys::encode_uri_component(value).into()
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        percent_encode(value)
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn percent_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char);
            }
            b => {
                use std::fmt::Write;
                let _ = write!(out, "%{b:02X}");
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_query_values_safely() {
        assert_eq!(encode_query_value("vlr_abc-1.2_~"), "vlr_abc-1.2_~");
        assert_eq!(encode_query_value("a+b/c=d&e f"), "a%2Bb%2Fc%3Dd%26e%20f");
    }

    #[test]
    fn stores_and_clears_in_memory_csrf_token() {
        clear_session();
        assert_eq!(load_csrf_token(), None);
        save_csrf_token(r#"{"role":"admin","permissions":[]}"#);
        assert_eq!(
            load_csrf_token().as_deref(),
            Some(r#"{"role":"admin","permissions":[]}"#)
        );
        clear_session();
        assert_eq!(load_csrf_token(), None);
    }
}
