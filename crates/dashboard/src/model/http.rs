// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Concrete HTTP transport over `gloo-net`. Attaches `Authorization: Bearer <token>` and the
//! `x-csrf-token` JSON profile header (backed server-side by `tower-sessions`), and extracts
//! refreshed `x-csrf-token` headers from responses.

use gloo_net::http::{Request, RequestBuilder, Response};
use serde::Serialize;
use serde::de::DeserializeOwned;
use valerie_types::CSRF_TOKEN_HEADER;

use super::error::{ApiError, extract_error_message};
use super::storage;

pub struct HttpResponse<T> {
    pub body: T,
    pub csrf_token: Option<String>,
}

fn attach_headers(
    mut req: RequestBuilder,
    token: Option<&str>,
    include_csrf: bool,
) -> RequestBuilder {
    if let Some(t) = token.filter(|t| !t.is_empty()) {
        req = req.header("Authorization", &format!("Bearer {t}"));
    }
    if include_csrf && let Some(csrf) = storage::load_csrf_token() {
        req = req.header(CSRF_TOKEN_HEADER, &csrf);
    }
    req
}

async fn finish_response(resp: Response, read_401_body: bool) -> Result<Response, ApiError> {
    match resp.status() {
        200..=299 => Ok(resp),
        401 => {
            let msg = if read_401_body {
                let text = resp.text().await.unwrap_or_default();
                let extracted = extract_error_message(&text);
                (!extracted.is_empty()).then_some(extracted)
            } else {
                None
            };
            Err(ApiError::Unauthorized(msg))
        }
        403 => {
            let text = resp.text().await.unwrap_or_default();
            Err(ApiError::Forbidden(extract_error_message(&text)))
        }
        status => {
            let text = resp.text().await.unwrap_or_default();
            Err(ApiError::Http {
                status,
                message: extract_error_message(&text),
            })
        }
    }
}

async fn send_json<T: DeserializeOwned>(
    builder: RequestBuilder,
    body: Option<String>,
    read_401_body: bool,
) -> Result<HttpResponse<T>, ApiError> {
    let req = match body {
        Some(b) => builder
            .header("Content-Type", "application/json")
            .body(b)
            .map_err(|e| ApiError::Network(e.to_string()))?,
        None => builder
            .build()
            .map_err(|e| ApiError::Network(e.to_string()))?,
    };
    let resp = req
        .send()
        .await
        .map_err(|e| ApiError::Network(e.to_string()))?;
    let resp = finish_response(resp, read_401_body).await?;
    let csrf_token = resp.headers().get(CSRF_TOKEN_HEADER);
    let body = resp
        .json::<T>()
        .await
        .map_err(|e| ApiError::Decode(e.to_string()))?;
    Ok(HttpResponse { body, csrf_token })
}

pub async fn get_json<T: DeserializeOwned>(path: &str) -> Result<T, ApiError> {
    let token = storage::load_token();
    let builder = attach_headers(Request::get(path), Some(&token), true);
    Ok(send_json(builder, None, false).await?.body)
}

pub async fn get_json_public<T: DeserializeOwned>(path: &str) -> Result<T, ApiError> {
    Ok(send_json(Request::get(path), None, false).await?.body)
}

pub async fn get_json_with_csrf<T: DeserializeOwned>(
    path: &str,
    explicit_token: Option<&str>,
    include_csrf: bool,
) -> Result<HttpResponse<T>, ApiError> {
    let stored;
    let token = match explicit_token {
        Some(t) => Some(t),
        None => {
            stored = storage::load_token();
            Some(stored.as_str())
        }
    };
    let builder = attach_headers(Request::get(path), token, include_csrf);
    send_json(builder, None, false).await
}

pub async fn post_json<B: Serialize, T: DeserializeOwned>(
    path: &str,
    payload: &B,
) -> Result<T, ApiError> {
    let body = serde_json::to_string(payload).map_err(|e| ApiError::Decode(e.to_string()))?;
    let token = storage::load_token();
    let builder = attach_headers(Request::post(path), Some(&token), true);
    Ok(send_json(builder, Some(body), false).await?.body)
}

pub async fn put_json<B: Serialize, T: DeserializeOwned>(
    path: &str,
    payload: &B,
) -> Result<T, ApiError> {
    let body = serde_json::to_string(payload).map_err(|e| ApiError::Decode(e.to_string()))?;
    let token = storage::load_token();
    let builder = attach_headers(Request::put(path), Some(&token), true);
    Ok(send_json(builder, Some(body), false).await?.body)
}

pub async fn patch_json_with_csrf<B: Serialize, T: DeserializeOwned>(
    path: &str,
    payload: &B,
) -> Result<HttpResponse<T>, ApiError> {
    let body = serde_json::to_string(payload).map_err(|e| ApiError::Decode(e.to_string()))?;
    let token = storage::load_token();
    let builder = attach_headers(Request::patch(path), Some(&token), true);
    send_json(builder, Some(body), false).await
}

pub async fn post_json_empty<B: Serialize>(path: &str, payload: &B) -> Result<(), ApiError> {
    let body = serde_json::to_string(payload).map_err(|e| ApiError::Decode(e.to_string()))?;
    let token = storage::load_token();
    let req = attach_headers(Request::post(path), Some(&token), true)
        .header("Content-Type", "application/json")
        .body(body)
        .map_err(|e| ApiError::Network(e.to_string()))?;
    let resp = req
        .send()
        .await
        .map_err(|e| ApiError::Network(e.to_string()))?;
    finish_response(resp, false).await?;
    Ok(())
}

pub async fn post_empty_json<T: DeserializeOwned>(path: &str) -> Result<T, ApiError> {
    let token = storage::load_token();
    let builder = attach_headers(Request::post(path), Some(&token), true);
    Ok(send_json(builder, None, false).await?.body)
}

pub async fn post_json_public_with_csrf<B: Serialize, T: DeserializeOwned>(
    path: &str,
    payload: &B,
) -> Result<HttpResponse<T>, ApiError> {
    let body = serde_json::to_string(payload).map_err(|e| ApiError::Decode(e.to_string()))?;
    send_json(Request::post(path), Some(body), true).await
}

pub async fn post_empty(path: &str) -> Result<(), ApiError> {
    let token = storage::load_token();
    let builder = attach_headers(Request::post(path), Some(&token), true);
    let resp = builder
        .send()
        .await
        .map_err(|e| ApiError::Network(e.to_string()))?;
    finish_response(resp, false).await?;
    Ok(())
}
