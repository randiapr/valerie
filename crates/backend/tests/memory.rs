// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Long-term project memory through the real router: two users, shared and private projects,
//! ownership, masking. `shared_project_memory` runs on the in-memory keyword backend; the
//! ignored `shared_project_memory_on_memvid` runs the same scenario on memvid (needs the
//! embedding model, downloaded once).

use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;
use valerie_backend::auth::{AuthStore, DEFAULT_TOKEN_TTL, LoginLimiter};
use valerie_backend::config::LlmConfig;
use valerie_backend::gateway::Gateway;
use valerie_backend::memory::MemoryService;
use valerie_backend::runner::{Executor, RunManager, RunnerConfig};
use valerie_backend::state::AppState;
use valerie_backend::storage::{self, CatalogConfig, RunStore, StorageConfig};
use valerie_core::{AgentError, AgentSettings, EventSink, RunOutcome};
use valerie_memory::MemoryBackend;
use valerie_memory::keyword::KeywordBackend;
use valerie_types::{CreateSessionResponse, MemoryRecallResponse, SessionMemory};

const PROJECT: &str = "github.com/acme/shop";

struct NoExecutor;

#[async_trait]
impl Executor for NoExecutor {
    async fn execute(
        &self,
        _: &AgentSettings,
        _: &str,
        _: &Path,
        _: &dyn EventSink,
        _: CancellationToken,
    ) -> Result<RunOutcome, AgentError> {
        Err(AgentError::Run("not used".into()))
    }
}

struct App {
    router: Router,
    memory: Arc<MemoryService>,
    store: Arc<dyn RunStore>,
    alice: String,
    bob: String,
    _dir: tempfile::TempDir,
}

async fn iceberg() -> Arc<dyn RunStore> {
    storage::open_store(&StorageConfig {
        catalog: CatalogConfig::Memory,
        ..StorageConfig::default()
    })
    .await
    .unwrap()
}

async fn app(memory: MemoryService) -> App {
    app_on(iceberg().await, memory).await
}

/// A backend process over `store`; two of them on one store model a restart.
async fn app_on(store: Arc<dyn RunStore>, memory: MemoryService) -> App {
    let dir = tempfile::tempdir().unwrap();
    let auth = Arc::new(AuthStore::memory().await.unwrap());
    let mut tokens = Vec::new();
    for (email, name) in [("alice@example.com", "Alice"), ("bob@example.com", "Bob")] {
        let user = auth
            .add_user(email, name, "a long enough password")
            .await
            .unwrap();
        tokens.push(
            auth.issue_token(&user, "test", DEFAULT_TOKEN_TTL)
                .await
                .unwrap()
                .0,
        );
    }
    let runs = Arc::new(RunManager::new(
        store.clone(),
        Arc::new(NoExecutor),
        RunnerConfig {
            data_dir: dir.path().to_owned(),
            model: "claude-opus-5-5".into(),
            max_turns: 5,
            max_concurrent_runs: 1,
        },
    ));
    // As `main` does: records are kept in the `memories` table.
    let memory = Arc::new(memory.with_store(store.clone()));
    let state = AppState {
        store: store.clone(),
        runs,
        llm: Arc::new(Gateway::new(LlmConfig::default(), Some("org-key".into()))),
        auth,
        login: Arc::new(LoginLimiter::default()),
        memory: memory.clone(),
        api_token: Some(Arc::from("admin-token")),
    };
    let bob = tokens.pop().unwrap();
    let alice = tokens.pop().unwrap();
    App {
        router: valerie_backend::api::router(state, None),
        memory,
        store,
        alice,
        bob,
        _dir: dir,
    }
}

impl App {
    async fn call(&self, token: &str, uri: &str, body: serde_json::Value) -> (StatusCode, String) {
        let req = Request::post(uri)
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let resp = self.router.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        (status, String::from_utf8_lossy(&bytes).into_owned())
    }

    async fn session(&self, token: &str, project: Option<&str>) -> CreateSessionResponse {
        let mut body = serde_json::json!({"model": "claude-opus-5-5"});
        if let Some(p) = project {
            body["project"] = p.into();
        }
        let (status, body) = self.call(token, "/api/sessions", body).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        serde_json::from_str(&body).unwrap()
    }

    async fn turn(
        &self,
        token: &str,
        s: &CreateSessionResponse,
        n: u32,
        user: &str,
        reply: Option<&str>,
    ) -> StatusCode {
        let mut body = serde_json::json!({"turn": n, "user": user});
        if let Some(r) = reply {
            body["assistant"] = r.into();
        }
        self.call(
            token,
            &format!("/api/sessions/{}/memory/turns", s.run_id),
            body,
        )
        .await
        .0
    }

    async fn recall(
        &self,
        token: &str,
        s: &CreateSessionResponse,
        query: &str,
    ) -> (StatusCode, Vec<String>) {
        let (status, body) = self
            .call(
                token,
                &format!("/api/sessions/{}/memory/recall", s.run_id),
                serde_json::json!({"query": query}),
            )
            .await;
        if status != StatusCode::OK {
            return (status, vec![body]);
        }
        let r: MemoryRecallResponse = serde_json::from_str(&body).unwrap();
        assert!(r.hits.iter().all(|h| h.when.is_some()), "{r:?}");
        (status, r.hits.into_iter().map(|h| h.text).collect())
    }

    async fn finish(&self, token: &str, s: &CreateSessionResponse) {
        let (status, body) = self
            .call(
                token,
                &format!("/api/sessions/{}/finish", s.run_id),
                serde_json::json!({"status": "succeeded"}),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        // `finish` commits in the background; wait for it.
        for _ in 0..200 {
            if self.memory.pending() == 0 {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        panic!("memory was not committed after finish");
    }
}

async fn scenario(backend: Arc<dyn MemoryBackend>) {
    let a = app(MemoryService::ready(backend, 5)).await;

    // Alice works on the shop. The remote she sends carries credentials; only the key is kept.
    let s1 = a
        .session(
            &a.alice,
            Some("https://alice:hunter22@GitHub.com/acme/shop.git"),
        )
        .await;
    assert_eq!(
        s1.memory,
        Some(SessionMemory {
            project: PROJECT.into(),
            shared: true
        })
    );
    a.store.flush().await.unwrap();
    let record = a.store.run_record(s1.run_id).await.unwrap().unwrap();
    assert_eq!(record.repo.as_deref(), Some(PROJECT));

    let secret = format!("sk-ant-api03-{}", "Zq9".repeat(12));
    assert_eq!(
        a.turn(
            &a.alice,
            &s1,
            1,
            "Our staging database listens on port 6543.",
            Some("Got it: staging database is on port 6543.")
        )
        .await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        a.turn(
            &a.alice,
            &s1,
            1,
            "Our staging database listens on port 6543.",
            Some("Got it.")
        )
        .await,
        StatusCode::NO_CONTENT,
        "a retried turn is a no-op"
    );
    assert_eq!(
        a.turn(
            &a.alice,
            &s1,
            2,
            &format!("The deploy key is {secret}"),
            None
        )
        .await,
        StatusCode::NO_CONTENT
    );
    let (status, _) = a
        .call(
            &a.alice,
            &format!("/api/sessions/{}/memory/remember", s1.run_id),
            serde_json::json!({"text": "Releases are cut from the release branch every Tuesday."}),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    // Bob can't read or write Alice's session's memory.
    assert_eq!(
        a.recall(&a.bob, &s1, "staging port").await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        a.turn(&a.bob, &s1, 3, "hi", None).await,
        StatusCode::FORBIDDEN
    );
    a.finish(&a.alice, &s1).await;
    assert_eq!(
        a.recall(&a.alice, &s1, "staging").await.0,
        StatusCode::CONFLICT,
        "finished"
    );

    // Bob, in his own clone of the same project, gets what Alice said, attributed to her.
    let s2 = a.session(&a.bob, Some(PROJECT)).await;
    let (status, hits) = a
        .recall(&a.bob, &s2, "Which port is the staging database on?")
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        hits.iter()
            .any(|h| h == "Alice said, \"Our staging database listens on port 6543.\""),
        "attributed to Alice, exactly as she said it: {hits:#?}"
    );
    let (_, hits) = a
        .recall(
            &a.bob,
            &s2,
            "When are releases cut from the release branch?",
        )
        .await;
    assert!(hits.iter().any(|h| h == "Noted in Alice's session: \"Releases are cut from the release branch every Tuesday.\""), "{hits:#?}");
    let (_, hits) = a.recall(&a.bob, &s2, "What is the deploy key?").await;
    assert!(
        hits.iter().all(|h| !h.contains(&secret)),
        "secrets are masked: {hits:#?}"
    );
    assert!(
        hits.iter().any(|h| h.contains("[secret removed]")),
        "{hits:#?}"
    );

    // Bob's own turns never come back to his own session.
    a.turn(&a.bob, &s2, 1, "Bob likes the staging database port", None)
        .await;
    a.memory.commit_all().await;
    let (_, hits) = a.recall(&a.bob, &s2, "staging database port").await;
    assert!(hits.iter().all(|h| !h.starts_with("Bob said")), "{hits:#?}");

    // Another project's memory is separate.
    let other = a.session(&a.alice, Some("github.com/acme/other")).await;
    let (_, hits) = a
        .recall(&a.alice, &other, "Which port is the staging database on?")
        .await;
    assert!(hits.is_empty(), "{hits:#?}");

    // A folder without a git origin: private to its user.
    let local = "local:00112233445566778899aabbccddeeff";
    let mine = a.session(&a.alice, Some(local)).await;
    assert_eq!(
        mine.memory,
        Some(SessionMemory {
            project: local.into(),
            shared: false
        })
    );
    a.turn(
        &a.alice,
        &mine,
        1,
        "The scratch folder keeps benchmark notes",
        None,
    )
    .await;
    a.finish(&a.alice, &mine).await;
    let mine2 = a.session(&a.alice, Some(local)).await;
    let (_, hits) = a
        .recall(&a.alice, &mine2, "benchmark notes in the scratch folder")
        .await;
    assert_eq!(hits.len(), 1, "{hits:#?}");
    let bobs = a.session(&a.bob, Some(local)).await;
    let (_, hits) = a
        .recall(&a.bob, &bobs, "benchmark notes in the scratch folder")
        .await;
    assert!(hits.is_empty(), "same folder id, different user: {hits:#?}");
}

#[tokio::test]
async fn shared_project_memory() {
    scenario(Arc::new(KeywordBackend::new())).await;
}

/// Alice's session stores a turn and a fact; then the index is lost (`second` is a backend
/// with none of it) and a new backend process on the same storage still recalls both.
async fn survives_losing_the_index(
    first: Arc<dyn MemoryBackend>,
    second: Arc<dyn MemoryBackend>,
) -> Arc<dyn RunStore> {
    let store = iceberg().await;
    let a = app_on(store.clone(), MemoryService::ready(first, 5)).await;
    let s1 = a.session(&a.alice, Some(PROJECT)).await;
    a.turn(
        &a.alice,
        &s1,
        1,
        "Our staging database listens on port 6543.",
        None,
    )
    .await;
    a.call(
        &a.alice,
        &format!("/api/sessions/{}/memory/remember", s1.run_id),
        serde_json::json!({"text": "Releases are cut from the release branch every Tuesday."}),
    )
    .await;
    a.finish(&a.alice, &s1).await;
    drop(a);

    let b = app_on(store.clone(), MemoryService::ready(second, 5)).await;
    let s2 = b.session(&b.bob, Some(PROJECT)).await;
    let (status, hits) = b
        .recall(&b.bob, &s2, "Which port is the staging database on?")
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        hits.iter()
            .any(|h| h == "Alice said, \"Our staging database listens on port 6543.\""),
        "rebuilt from storage: {hits:#?}"
    );
    let (_, hits) = b
        .recall(
            &b.bob,
            &s2,
            "When are releases cut from the release branch?",
        )
        .await;
    assert!(
        hits.iter().any(|h| h.contains("every Tuesday")),
        "{hits:#?}"
    );
    store
}

#[tokio::test]
async fn memory_survives_losing_its_index() {
    survives_losing_the_index(
        Arc::new(KeywordBackend::new()),
        Arc::new(KeywordBackend::new()),
    )
    .await;
}

#[tokio::test]
#[ignore = "needs the memvid embedding model (downloaded once, ~134 MB)"]
async fn memvid_memory_survives_losing_its_files_and_a_format_change() {
    let (old, new) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let memvid = |dir: std::path::PathBuf| async move {
        Arc::new(
            valerie_memory::memvid::MemvidBackend::new(dir)
                .await
                .unwrap(),
        ) as Arc<dyn MemoryBackend>
    };
    // Losing the memory directory: `new` is empty.
    let store = survives_losing_the_index(
        memvid(old.path().into()).await,
        memvid(new.path().into()).await,
    )
    .await;

    // A format change: the index in `new` (just rebuilt) is marked as written by another
    // format. Without storage that would be refused; with it, it is rebuilt.
    let marker = std::fs::read_dir(new.path())
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.extension().is_some_and(|e| e == "complete"))
        .expect("a committed namespace");
    let text = std::fs::read_to_string(&marker).unwrap();
    std::fs::write(&marker, text.replace("\"format\":2", "\"format\":1")).unwrap();
    let backend = memvid(new.path().into()).await;
    let ns = marker.file_stem().unwrap().to_str().unwrap().to_owned();
    assert!(
        backend.open_or_create(&ns).await.is_err(),
        "the index alone refuses to discard it"
    );
    drop(backend);
    let c = app_on(
        store,
        MemoryService::ready(memvid(new.path().into()).await, 5),
    )
    .await;
    let s3 = c.session(&c.alice, Some(PROJECT)).await;
    let (status, hits) = c
        .recall(&c.alice, &s3, "Which port is the staging database on?")
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        hits.iter().any(|h| h.contains("6543")),
        "rebuilt after the format change: {hits:#?}"
    );
}

#[tokio::test]
#[ignore = "needs the memvid embedding model (downloaded once, ~134 MB)"]
async fn shared_project_memory_on_memvid() {
    let dir = tempfile::tempdir().unwrap();
    let backend = valerie_memory::memvid::MemvidBackend::new(dir.path())
        .await
        .unwrap();
    scenario(Arc::new(backend)).await;
}

#[tokio::test]
async fn sessions_without_memory() {
    let a = app(MemoryService::disabled()).await;
    let s = a.session(&a.alice, Some(PROJECT)).await;
    assert_eq!(s.memory, None, "memory off on the backend");
    assert_eq!(
        a.recall(&a.alice, &s, "anything").await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );

    let a = app(MemoryService::ready(Arc::new(KeywordBackend::new()), 5)).await;
    let s = a.session(&a.alice, None).await;
    assert_eq!(s.memory, None, "no project");
    assert_eq!(
        a.recall(&a.alice, &s, "anything").await.0,
        StatusCode::BAD_REQUEST
    );
    let (status, _) = a
        .call(
            &a.alice,
            "/api/sessions",
            serde_json::json!({"model": "claude-opus-5-5", "project": "/srv/git/repo.git"}),
        )
        .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "a local path is not a project"
    );
    let (status, _) = a
        .call(
            &a.alice,
            &format!("/api/sessions/{}/memory/remember", s.run_id),
            serde_json::json!({"text": "x".repeat(2001)}),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}
