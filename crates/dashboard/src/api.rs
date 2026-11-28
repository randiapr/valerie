// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Backend calls. The API token lives in localStorage and goes in the `Authorization` header
//! (or `?token=` for EventSource, which can't set headers).

use gloo_net::http::{Request, RequestBuilder};
use serde::de::DeserializeOwned;
use valerie_types::{
    CreateRunRequest, CreateRunResponse, RunDetail, RunId, RunSummary, UsageSummary,
};

const TOKEN_KEY: &str = "valerie_api_token";

fn storage() -> Option<web_sys::Storage> {
    web_sys::window()?.local_storage().ok()?
}

pub fn token() -> String {
    storage()
        .and_then(|s| s.get_item(TOKEN_KEY).ok().flatten())
        .unwrap_or_default()
}

pub fn set_token(token: &str) {
    if let Some(s) = storage() {
        let _ = if token.is_empty() {
            s.remove_item(TOKEN_KEY)
        } else {
            s.set_item(TOKEN_KEY, token)
        };
    }
}

fn authed(r: RequestBuilder) -> RequestBuilder {
    let t = token();
    if t.is_empty() {
        r
    } else {
        r.header("Authorization", &format!("Bearer {t}"))
    }
}

async fn send<T: DeserializeOwned>(r: RequestBuilder, body: Option<String>) -> Result<T, String> {
    let req = match body {
        Some(b) => r
            .header("Content-Type", "application/json")
            .body(b)
            .map_err(|e| e.to_string())?,
        None => r.build().map_err(|e| e.to_string())?,
    };
    let resp = req.send().await.map_err(|e| e.to_string())?;
    match resp.status() {
        200..=299 => resp.json().await.map_err(|e| e.to_string()),
        401 => Err("unauthorized: set the API token in the top bar".to_owned()),
        status => {
            let text = resp.text().await.unwrap_or_default();
            let msg = serde_json::from_str::<serde_json::Value>(&text)
                .ok()
                .and_then(|v| v["error"].as_str().map(str::to_owned))
                .unwrap_or(text);
            Err(format!("{status}: {msg}"))
        }
    }
}

pub async fn list_runs() -> Result<Vec<RunSummary>, String> {
    send(authed(Request::get("/api/runs?limit=100")), None).await
}

pub async fn get_run(id: RunId) -> Result<RunDetail, String> {
    send(authed(Request::get(&format!("/api/runs/{id}"))), None).await
}

pub async fn create_run(req: &CreateRunRequest) -> Result<RunId, String> {
    let body = serde_json::to_string(req).map_err(|e| e.to_string())?;
    let r: CreateRunResponse = send(authed(Request::post("/api/runs")), Some(body)).await?;
    Ok(r.run_id)
}

pub async fn cancel_run(id: RunId) -> Result<(), String> {
    let resp = authed(Request::post(&format!("/api/runs/{id}/cancel")))
        .send()
        .await
        .map_err(|e| e.to_string())?;
    if resp.ok() {
        Ok(())
    } else {
        Err(format!("cancel failed: {}", resp.status()))
    }
}

pub async fn usage(days: u32) -> Result<UsageSummary, String> {
    send(
        authed(Request::get(&format!("/api/usage?days={days}"))),
        None,
    )
    .await
}

pub fn events_url(id: RunId) -> String {
    let t = token();
    if t.is_empty() {
        format!("/api/runs/{id}/events")
    } else {
        let encoded: String = js_sys::encode_uri_component(&t).into();
        format!("/api/runs/{id}/events?token={encoded}")
    }
}
