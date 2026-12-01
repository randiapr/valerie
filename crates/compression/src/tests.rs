// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

use serde_json::{Value, json};
use valerie_storage::{CatalogConfig, ObjectStore, S3Config, Storage, StorageConfig};

use super::*;

/// Shell output well past the floor: a coloured log with a failure in the middle.
fn noisy_log() -> String {
    let mut lines: Vec<String> = (0..600)
        .map(|i| format!("\u{1b}[32m[{i:04}]\u{1b}[0m compiled module_{i} in 12ms"))
        .collect();
    lines[300] = "error[E0308]: mismatched types in module_300".into();
    lines.join("\n")
}

fn anthropic_body(results: &[(&str, &str, &str)]) -> Value {
    let calls: Vec<Value> = results
        .iter()
        .map(|(id, tool, _)| json!({"type": "tool_use", "id": id, "name": tool, "input": {}}))
        .collect();
    let outputs: Vec<Value> = results
        .iter()
        .map(|(id, _, text)| {
            json!({"type": "tool_result", "tool_use_id": id, "content": [{"type": "text", "text": text}]})
        })
        .collect();
    json!({
        "model": "claude-x",
        "max_tokens": 100,
        "system": [{"type": "text", "text": "sys", "cache_control": {"type": "ephemeral"}}],
        "messages": [
            {"role": "user", "content": [{"type": "text", "text": "build it"}]},
            {"role": "assistant", "content": calls},
            {"role": "user", "content": outputs}
        ]
    })
}

fn result_text(body: &Value, i: usize) -> &str {
    body["messages"][2]["content"][i]["content"][0]["text"]
        .as_str()
        .unwrap()
}

async fn compressor() -> (Compressor, Storage) {
    let storage = Storage::open(&StorageConfig::default()).await.unwrap();
    let c = Compressor::start(&storage, Policy::default())
        .await
        .unwrap();
    (c, storage)
}

fn hash_in(text: &str) -> String {
    let start = text.find(SIGNATURE).expect("marker") + SIGNATURE.len();
    text[start..start + 16].to_owned()
}

#[tokio::test]
async fn shortens_shell_output_but_never_read() {
    let (c, storage) = compressor().await;
    let run = RunId::new();
    let log = noisy_log();
    let mut body = anthropic_body(&[
        ("t1", "shell", &log),
        ("t2", "Read", &log),
        ("t3", "retrieve", &log),
    ]);

    let stats = c.rewrite(run, Dialect::Anthropic, &mut body).await;
    assert_eq!(stats.shortened, 1);
    assert!(stats.saved_tokens > estimate(&log) / 2, "{stats:?}");

    let shell = result_text(&body, 0);
    assert!(shell.contains(SIGNATURE), "{shell}");
    assert!(
        shell.contains("error[E0308]"),
        "errors in the middle survive"
    );
    assert!(!shell.contains('\u{1b}'));
    assert_eq!(result_text(&body, 1), log, "Read is byte-identical");
    assert_eq!(result_text(&body, 2), log, "retrieve is byte-identical");
    assert_eq!(body["system"][0]["cache_control"]["type"], "ephemeral");

    // The original is on the object store and comes back (cleaned of escapes).
    let hash = hash_in(shell);
    let id: BlockId = hash.parse().unwrap();
    let stored = storage
        .objects
        .get(&object_key(run, id))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored, log.as_bytes(), "the exact original is stored");
    let full = c.retrieve(run, &hash, None).await.unwrap().unwrap();
    assert_eq!(full, normalize::clean(&log));
    let narrowed = c
        .retrieve(run, &hash, Some("E0308"))
        .await
        .unwrap()
        .unwrap();
    assert!(
        narrowed.contains("error[E0308]") && narrowed.lines().count() < 10,
        "{narrowed}"
    );

    // Other runs can't see it; bad hashes are refused.
    assert_eq!(c.retrieve(RunId::new(), &hash, None).await.unwrap(), None);
    assert!(matches!(
        c.retrieve(run, "../x", None).await,
        Err(RetrieveError::BadHash(_))
    ));
}

#[tokio::test]
async fn every_turn_renders_the_shared_history_identically() {
    let (c, _) = compressor().await;
    let run = RunId::new();
    let log = noisy_log();
    let mut turn1 = anthropic_body(&[("t1", "shell", &log)]);
    let mut turn2 = turn1.clone();
    turn2["messages"]
        .as_array_mut()
        .unwrap()
        .extend([
            json!({"role": "assistant", "content": [{"type": "tool_use", "id": "t2", "name": "shell", "input": {}}]}),
            json!({"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t2", "content": [{"type": "text", "text": "small"}]}]}),
        ]);
    let mut turn2_again = turn2.clone();

    c.rewrite(run, Dialect::Anthropic, &mut turn1).await;
    c.rewrite(run, Dialect::Anthropic, &mut turn2).await;
    let shared =
        |b: &Value| serde_json::to_string(&b["messages"].as_array().unwrap()[..3]).unwrap();
    assert_eq!(shared(&turn1), shared(&turn2));

    // A fresh process (nothing remembered, original already stored) renders the same bytes.
    let (fresh, _) = compressor().await;
    fresh
        .rewrite(run, Dialect::Anthropic, &mut turn2_again)
        .await;
    assert_eq!(
        serde_json::to_vec(&turn2).unwrap(),
        serde_json::to_vec(&turn2_again).unwrap()
    );
}

#[tokio::test]
async fn later_calls_reuse_the_stored_block() {
    let (c, storage) = compressor().await;
    let run = RunId::new();
    let log = noisy_log();
    let mut first = anthropic_body(&[("t1", "shell", &log)]);
    let mut second = first.clone();
    let a = c.rewrite(run, Dialect::Anthropic, &mut first).await;
    let b = c.rewrite(run, Dialect::Anthropic, &mut second).await;
    assert_eq!(a, b);
    assert_eq!(first, second);
    c.flush().await.unwrap();

    // One `compressed_blocks` row although the block was rewritten twice.
    let q = valerie_storage::Query::new(storage.catalog.clone())
        .await
        .unwrap();
    let batches = q
        .sql(
            &format!(
                "SELECT COUNT(*) AS n FROM {}",
                valerie_storage::query::table("compressed_blocks")
            ),
            vec![],
        )
        .await
        .unwrap();
    let n: i64 = batches
        .iter()
        .map(|b| {
            valerie_storage::Cols(b)
                .i64_or_zero("n")
                .unwrap()
                .iter()
                .sum::<i64>()
        })
        .sum();
    assert_eq!(n, 1);
}

#[tokio::test]
async fn duplicate_blocks_in_one_request_store_once() {
    let (c, storage) = compressor().await;
    let run = RunId::new();
    let log = noisy_log();
    let mut body = anthropic_body(&[("t1", "shell", &log), ("t2", "shell", &log)]);
    let stats = c.rewrite(run, Dialect::Anthropic, &mut body).await;
    assert_eq!(stats.shortened, 2);
    assert_eq!(result_text(&body, 0), result_text(&body, 1));
    c.flush().await.unwrap();

    let q = valerie_storage::Query::new(storage.catalog.clone())
        .await
        .unwrap();
    let batches = q
        .sql(
            &format!(
                "SELECT COUNT(*) AS n FROM {}",
                valerie_storage::query::table("compressed_blocks")
            ),
            vec![],
        )
        .await
        .unwrap();
    let n: i64 = batches
        .iter()
        .map(|b| {
            valerie_storage::Cols(b)
                .i64_or_zero("n")
                .unwrap()
                .iter()
                .sum::<i64>()
        })
        .sum();
    assert_eq!(n, 1, "one compressed_blocks row for two identical outputs");
}

#[tokio::test]
async fn small_output_is_only_normalized() {
    let (c, _) = compressor().await;
    let noisy: String = (0..30)
        .map(|i| format!("\u{1b}[1mstep {i}\u{1b}[0m   "))
        .collect::<Vec<_>>()
        .join("\r\n");
    let mut body = anthropic_body(&[("t1", "shell", &noisy)]);
    let stats = c.rewrite(RunId::new(), Dialect::Anthropic, &mut body).await;
    assert_eq!((stats.shortened, stats.normalized), (0, 1));
    assert!(!result_text(&body, 0).contains(['\u{1b}', '\r']));
    assert!(!result_text(&body, 0).contains(SIGNATURE));
}

#[tokio::test]
async fn gemini_function_responses_are_shortened() {
    let (c, _) = compressor().await;
    let run = RunId::new();
    let log = noisy_log();
    let mut body = json!({
        "contents": [
            {"role": "user", "parts": [{"text": "go"}]},
            {"role": "model", "parts": [{"functionCall": {"name": "shell", "args": {}}}]},
            {"role": "user", "parts": [
                {"functionResponse": {"name": "shell", "response": {"result": log}}},
                {"functionResponse": {"name": "Read", "response": {"result": log}}}
            ]}
        ]
    });
    let stats = c.rewrite(run, Dialect::Gemini, &mut body).await;
    assert_eq!(stats.shortened, 1);
    let parts = &body["contents"][2]["parts"];
    let shell = parts[0]["functionResponse"]["response"]["result"]
        .as_str()
        .unwrap();
    assert!(shell.contains(SIGNATURE));
    assert_eq!(
        parts[1]["functionResponse"]["response"]["result"],
        log.as_str()
    );
    assert!(
        c.retrieve(run, &hash_in(shell), None)
            .await
            .unwrap()
            .is_some()
    );
}

#[tokio::test]
async fn unstorable_originals_are_sent_unshortened() {
    // An object store nobody listens on: every check fails.
    let objects = ObjectStore::s3_with_credentials(
        "s3://nowhere",
        &S3Config {
            endpoint: "http://127.0.0.1:9".into(),
            region: "us-east-1".into(),
            path_style: true,
        },
        "id",
        "secret",
    )
    .unwrap();
    let base = Storage::open(&StorageConfig {
        catalog: CatalogConfig::Memory,
        ..StorageConfig::default()
    })
    .await
    .unwrap();
    let storage = Storage::new(base.catalog, objects, base.writer);
    let c = Compressor::start(&storage, Policy::default())
        .await
        .unwrap();

    let log = noisy_log();
    let mut body = anthropic_body(&[("t1", "shell", &log)]);
    let stats = c.rewrite(RunId::new(), Dialect::Anthropic, &mut body).await;
    assert_eq!(stats.shortened, 0);
    let sent = result_text(&body, 0);
    assert!(
        !sent.contains(SIGNATURE),
        "no marker without a stored original"
    );
    assert_eq!(sent, normalize::normalize(&log), "still normalized");
}

#[tokio::test]
async fn disabled_does_nothing() {
    let storage = Storage::open(&StorageConfig::default()).await.unwrap();
    let off = Policy {
        enabled: false,
        ..Policy::default()
    };
    let c = Compressor::start(&storage, off).await.unwrap();
    assert!(!c.enabled());
    let log = noisy_log();
    let mut body = anthropic_body(&[("t1", "shell", &log)]);
    let before = body.clone();
    assert_eq!(
        c.rewrite(RunId::new(), Dialect::Anthropic, &mut body).await,
        CallStats::default()
    );
    assert_eq!(body, before);
    assert!(matches!(
        c.retrieve(RunId::new(), "0123456789abcdef", None).await,
        Err(RetrieveError::Disabled)
    ));
}
