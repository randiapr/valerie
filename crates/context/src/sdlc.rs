// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Unified SDLC context graph over embedded HelixDB `v3.9.0`.
//!
//! Stores typed nodes across planning, coding, security, testing, and deployment with:
//! - Tenant-partitioned cosine HNSW vector search + Tantivy BM25 search
//! - HelixDB `v3.9.0` substring index (`IndexSpec::node_substring`) for exact CVEs, symbols,
//!   commit SHAs, and error codes
//! - Transactional `SUPERSEDES` and `RESOLVED_BY` status transitions so default agent recall
//!   returns active, non-stale context while preserving full cross-stage lineage traversal

use std::collections::{HashMap, HashSet};
use std::str::FromStr;

use async_trait::async_trait;
use helix_db::dsl::prelude::*;
use serde_json::Value;
use valerie_memory::context::{
    ContextGraphStore, ContextHit, ContextNodeInput, ContextRecallRequest, ContextRecallResponse,
    LineageEdge, LineageResponse, NodeStatus, SdlcStage,
};
use valerie_memory::{MemoryError, RecallMode, Result, validate_namespace};

use crate::config::ServiceMode;
use crate::helix::{HelixContextBackend, RRF_K, backend_err};

pub(crate) const LABEL_CONTEXT: &str = "ContextNode";

const CONTEXT_PROPS: [&str; 10] = [
    "$id",
    "node_id",
    "stage",
    "kind",
    "title",
    "content",
    "status",
    "file_paths",
    "artifact_ref",
    "timestamp",
];

#[async_trait]
impl ContextGraphStore for HelixContextBackend {
    async fn upsert_nodes(&self, namespace: &str, nodes: Vec<ContextNodeInput>) -> Result<()> {
        validate_namespace(namespace)?;
        if self.mode() == ServiceMode::Reader {
            return Err(backend_err(
                "cannot write SDLC context nodes on read-only replica",
            ));
        }
        if nodes.is_empty() {
            return Ok(());
        }

        let search_texts: Vec<String> = nodes.iter().map(render_search_text).collect();
        let text_refs: Vec<&str> = search_texts.iter().map(String::as_str).collect();
        let embeddings = self.embedder().embed_documents(&text_refs).await?;

        let mut internal_ids: HashMap<String, u64> = HashMap::with_capacity(nodes.len());

        // 1. Upsert all nodes (preserving existing graph edges on in-place updates).
        for (node, (search_text, emb)) in nodes.iter().zip(search_texts.into_iter().zip(embeddings))
        {
            if node.id.trim().is_empty() {
                return Err(backend_err("context node id cannot be empty"));
            }
            let key = context_key(namespace, &node.id);
            let existing = self.lookup_context_internal_id(&key).await?;
            let internal_id = if let Some(eid) = existing {
                let mut upd = g()
                    .n(eid)
                    .set_property("stage", node.stage.as_str())
                    .set_property("kind", node.kind.as_str())
                    .set_property("title", node.title.as_str())
                    .set_property("content", node.content.as_str())
                    .set_property("status", node.status.as_str())
                    .set_property("search_text", search_text)
                    .set_property(
                        "file_paths",
                        PropertyValue::StringArray(node.file_paths.clone()),
                    )
                    .set_property("embedding", PropertyValue::F32Array(emb));
                if let Some(artifact) = &node.artifact_ref {
                    upd = upd.set_property("artifact_ref", artifact.as_str());
                }
                if let Some(ts) = node.timestamp {
                    upd = upd.set_property("timestamp", ts);
                }
                let req = QueryRequest::write(
                    write_batch()
                        .var_as("updated", upd.count())
                        .returning(["updated"]),
                );
                self.exec(req).await?;
                eid
            } else {
                let mut props: Vec<(&str, PropertyInput)> = vec![
                    ("namespace", PropertyInput::from(namespace)),
                    ("node_id", PropertyInput::from(node.id.as_str())),
                    ("ns_node_id", PropertyInput::from(key)),
                    ("stage", PropertyInput::from(node.stage.as_str())),
                    ("kind", PropertyInput::from(node.kind.as_str())),
                    ("title", PropertyInput::from(node.title.as_str())),
                    ("content", PropertyInput::from(node.content.as_str())),
                    ("status", PropertyInput::from(node.status.as_str())),
                    ("search_text", PropertyInput::from(search_text)),
                    (
                        "file_paths",
                        PropertyInput::from(PropertyValue::StringArray(node.file_paths.clone())),
                    ),
                    (
                        "embedding",
                        PropertyInput::from(PropertyValue::F32Array(emb)),
                    ),
                ];
                if let Some(artifact) = &node.artifact_ref {
                    props.push(("artifact_ref", PropertyInput::from(artifact.as_str())));
                }
                if let Some(ts) = node.timestamp {
                    props.push(("timestamp", PropertyInput::from(ts)));
                }
                let req = QueryRequest::write(
                    write_batch()
                        .var_as(
                            "created",
                            g().add_n(LABEL_CONTEXT, props).value_map(Some(vec!["$id"])),
                        )
                        .returning(["created"]),
                );
                let resp = self.exec(req).await?;
                extract_internal_id(&resp["created"]).ok_or_else(|| {
                    backend_err(format!("missing internal id after creating `{}`", node.id))
                })?
            };
            internal_ids.insert(node.id.clone(), internal_id);
        }

        // 2. Apply superseding, resolving, and typed provenance edges.
        for node in &nodes {
            let from_id = internal_ids[&node.id];

            for old_id in &node.supersedes {
                let Some(target_internal) = self
                    .resolve_internal_id(namespace, old_id, &internal_ids)
                    .await?
                else {
                    continue;
                };
                let req = QueryRequest::write(
                    write_batch()
                        .var_as(
                            "mark",
                            g().n(target_internal)
                                .set_property("status", NodeStatus::Superseded.as_str())
                                .count(),
                        )
                        .var_as(
                            "edge",
                            g().n(from_id)
                                .add_e(
                                    "SUPERSEDES",
                                    target_internal,
                                    vec![
                                        ("namespace", PropertyInput::from(namespace)),
                                        ("source_id", PropertyInput::from(node.id.as_str())),
                                        ("target_id", PropertyInput::from(old_id.as_str())),
                                    ],
                                )
                                .count(),
                        )
                        .returning(["mark", "edge"]),
                );
                self.exec(req).await?;
            }

            for resolved_id in &node.resolves {
                let Some(target_internal) = self
                    .resolve_internal_id(namespace, resolved_id, &internal_ids)
                    .await?
                else {
                    continue;
                };
                let req = QueryRequest::write(
                    write_batch()
                        .var_as(
                            "mark",
                            g().n(target_internal)
                                .set_property("status", NodeStatus::Resolved.as_str())
                                .count(),
                        )
                        .var_as(
                            "edge",
                            g().n(target_internal)
                                .add_e(
                                    "RESOLVED_BY",
                                    from_id,
                                    vec![
                                        ("namespace", PropertyInput::from(namespace)),
                                        ("source_id", PropertyInput::from(resolved_id.as_str())),
                                        ("target_id", PropertyInput::from(node.id.as_str())),
                                    ],
                                )
                                .count(),
                        )
                        .returning(["mark", "edge"]),
                );
                self.exec(req).await?;
            }

            for link in &node.links {
                let rel = normalize_relation(&link.relation)?;
                let Some(target_internal) = self
                    .resolve_internal_id(namespace, &link.target_id, &internal_ids)
                    .await?
                else {
                    continue;
                };
                let req = QueryRequest::write(
                    write_batch()
                        .var_as(
                            "edge",
                            g().n(from_id)
                                .add_e(
                                    rel,
                                    target_internal,
                                    vec![
                                        ("namespace", PropertyInput::from(namespace)),
                                        ("source_id", PropertyInput::from(node.id.as_str())),
                                        ("target_id", PropertyInput::from(link.target_id.as_str())),
                                    ],
                                )
                                .count(),
                        )
                        .returning(["edge"]),
                );
                self.exec(req).await?;
            }
        }

        Ok(())
    }

    async fn recall_context(
        &self,
        namespace: &str,
        request: ContextRecallRequest,
    ) -> Result<ContextRecallResponse> {
        validate_namespace(namespace)?;
        let k = request.k.max(1);
        let query = request.query.trim();
        let substring = request
            .substring
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());

        if query.is_empty() && substring.is_none() {
            return Ok(ContextRecallResponse::default());
        }

        let fetch_k = (k * 4).max(20);
        let mut lists: Vec<Vec<ContextHit>> = Vec::new();

        if !query.is_empty() {
            match request.mode {
                RecallMode::Semantic => {
                    lists.push(self.context_vector_hits(namespace, query, fetch_k).await?);
                }
                RecallMode::Lexical => {
                    lists.push(self.context_text_hits(namespace, query, fetch_k).await?);
                }
                RecallMode::Hybrid => {
                    let (sem, lex) = tokio::try_join!(
                        self.context_vector_hits(namespace, query, fetch_k),
                        self.context_text_hits(namespace, query, fetch_k),
                    )?;
                    lists.push(sem);
                    lists.push(lex);
                }
            }
        }

        if let Some(sub) = substring {
            lists.push(self.context_substring_hits(namespace, sub, fetch_k).await?);
        }

        let stages: HashSet<SdlcStage> = request.stages.iter().copied().collect();
        let filtered_lists: Vec<Vec<ContextHit>> = lists
            .into_iter()
            .map(|list| {
                list.into_iter()
                    .filter(|hit| {
                        matches_filters(
                            hit,
                            &stages,
                            &request.file_paths,
                            substring,
                            request.include_historical,
                        )
                    })
                    .collect()
            })
            .collect();

        Ok(ContextRecallResponse {
            hits: fuse_context_rrf(filtered_lists, k),
        })
    }

    async fn lineage(&self, namespace: &str, node_id: &str) -> Result<Option<LineageResponse>> {
        validate_namespace(namespace)?;
        let key = context_key(namespace, node_id);
        let req = QueryRequest::read(
            read_batch()
                .var_as(
                    "node",
                    g().n_with_label_where(
                        LABEL_CONTEXT,
                        SourcePredicate::eq("ns_node_id", key.as_str()),
                    )
                    .value_map(Some(CONTEXT_PROPS.to_vec())),
                )
                .var_as(
                    "out_edges",
                    g().n_with_label_where(
                        LABEL_CONTEXT,
                        SourcePredicate::eq("ns_node_id", key.as_str()),
                    )
                    .out_e(None::<&str>)
                    .value_map(Some(vec!["$label", "target_id"])),
                )
                .var_as(
                    "in_edges",
                    g().n_with_label_where(
                        LABEL_CONTEXT,
                        SourcePredicate::eq("ns_node_id", key.as_str()),
                    )
                    .in_e(None::<&str>)
                    .value_map(Some(vec!["$label", "source_id"])),
                )
                .returning(["node", "out_edges", "in_edges"]),
        );
        let resp = self.exec(req).await?;
        let Some(node) = parse_context_hits(&resp["node"], None).into_iter().next() else {
            return Ok(None);
        };

        let mut outgoing = Vec::new();
        if let Some(edges) = resp["out_edges"].as_array() {
            for edge in edges {
                let Some(rel) = edge.get("$label").and_then(Value::as_str) else {
                    continue;
                };
                let Some(target_id) = edge.get("target_id").and_then(Value::as_str) else {
                    continue;
                };
                if let Some(target) = self.fetch_context_node(namespace, target_id).await? {
                    outgoing.push(LineageEdge {
                        relation: rel.to_owned(),
                        node: target,
                    });
                }
            }
        }

        let mut incoming = Vec::new();
        if let Some(edges) = resp["in_edges"].as_array() {
            for edge in edges {
                let Some(rel) = edge.get("$label").and_then(Value::as_str) else {
                    continue;
                };
                let Some(source_id) = edge.get("source_id").and_then(Value::as_str) else {
                    continue;
                };
                if let Some(source) = self.fetch_context_node(namespace, source_id).await? {
                    incoming.push(LineageEdge {
                        relation: rel.to_owned(),
                        node: source,
                    });
                }
            }
        }

        Ok(Some(LineageResponse {
            node,
            outgoing,
            incoming,
        }))
    }
}

impl HelixContextBackend {
    async fn lookup_context_internal_id(&self, ns_node_id: &str) -> Result<Option<u64>> {
        let req = QueryRequest::read(
            read_batch()
                .var_as(
                    "found",
                    g().n_with_label_where(
                        LABEL_CONTEXT,
                        SourcePredicate::eq("ns_node_id", ns_node_id),
                    )
                    .value_map(Some(vec!["$id"])),
                )
                .returning(["found"]),
        );
        let resp = self.exec(req).await?;
        Ok(extract_internal_id(&resp["found"]))
    }

    async fn resolve_internal_id(
        &self,
        namespace: &str,
        node_id: &str,
        batch_ids: &HashMap<String, u64>,
    ) -> Result<Option<u64>> {
        if let Some(&id) = batch_ids.get(node_id) {
            return Ok(Some(id));
        }
        self.lookup_context_internal_id(&context_key(namespace, node_id))
            .await
    }

    async fn fetch_context_node(
        &self,
        namespace: &str,
        node_id: &str,
    ) -> Result<Option<ContextHit>> {
        let key = context_key(namespace, node_id);
        let req = QueryRequest::read(
            read_batch()
                .var_as(
                    "node",
                    g().n_with_label_where(LABEL_CONTEXT, SourcePredicate::eq("ns_node_id", key))
                        .value_map(Some(CONTEXT_PROPS.to_vec())),
                )
                .returning(["node"]),
        );
        let resp = self.exec(req).await?;
        Ok(parse_context_hits(&resp["node"], None).into_iter().next())
    }

    async fn context_vector_hits(
        &self,
        namespace: &str,
        query: &str,
        k: usize,
    ) -> Result<Vec<ContextHit>> {
        let vec = self.embedder().embed_query(query, None).await?;
        let mut props = CONTEXT_PROPS.to_vec();
        props.push("$distance");
        let req = QueryRequest::read(
            read_batch()
                .var_as(
                    "hits",
                    g().vector_search_nodes(
                        LABEL_CONTEXT,
                        "embedding",
                        vec,
                        k,
                        Some(PropertyValue::String(namespace.to_owned())),
                    )
                    .value_map(Some(props)),
                )
                .returning(["hits"]),
        );
        let resp = self.exec(req).await?;
        Ok(parse_context_hits(&resp["hits"], Some(ScoreKind::Distance)))
    }

    async fn context_text_hits(
        &self,
        namespace: &str,
        query: &str,
        k: usize,
    ) -> Result<Vec<ContextHit>> {
        let mut props = CONTEXT_PROPS.to_vec();
        props.push("$score");
        let req = QueryRequest::read(
            read_batch()
                .var_as(
                    "hits",
                    g().text_search_nodes(
                        LABEL_CONTEXT,
                        "search_text",
                        query,
                        k,
                        Some(PropertyValue::String(namespace.to_owned())),
                    )
                    .value_map(Some(props)),
                )
                .returning(["hits"]),
        );
        let resp = self.exec(req).await?;
        Ok(parse_context_hits(&resp["hits"], Some(ScoreKind::Bm25)))
    }

    async fn context_substring_hits(
        &self,
        namespace: &str,
        substring: &str,
        k: usize,
    ) -> Result<Vec<ContextHit>> {
        let req = QueryRequest::read(
            read_batch()
                .var_as(
                    "hits",
                    g().n_with_label_where(
                        LABEL_CONTEXT,
                        SourcePredicate::eq("namespace", namespace),
                    )
                    .where_(Predicate::contains("search_text", substring))
                    .limit(k)
                    .value_map(Some(CONTEXT_PROPS.to_vec())),
                )
                .returning(["hits"]),
        );
        let resp = self.exec(req).await?;
        Ok(parse_context_hits(&resp["hits"], None))
    }
}

#[derive(Clone, Copy)]
enum ScoreKind {
    Distance,
    Bm25,
}

fn context_key(namespace: &str, node_id: &str) -> String {
    format!("{namespace}\0{node_id}")
}

fn render_search_text(node: &ContextNodeInput) -> String {
    if node.file_paths.is_empty() {
        format!("{}\n{}", node.title, node.content)
    } else {
        format!(
            "{}\n{}\nfiles: {}",
            node.title,
            node.content,
            node.file_paths.join(" ")
        )
    }
}

fn normalize_relation(rel: &str) -> Result<String> {
    let trimmed = rel.trim();
    let ok = (1..=64).contains(&trimmed.len())
        && trimmed
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_');
    if ok {
        Ok(trimmed.to_ascii_uppercase())
    } else {
        Err(MemoryError::Backend {
            backend: "helix-db",
            message: format!("invalid edge relation `{rel}` (use 1-64 ASCII letters, digits, `_`)"),
        })
    }
}

fn extract_internal_id(val: &Value) -> Option<u64> {
    let first = val.as_array()?.first()?;
    let id = first.get("$id")?;
    id.as_u64()
        .or_else(|| id.as_str().and_then(|s| s.parse::<u64>().ok()))
}

fn parse_context_hits(val: &Value, score_kind: Option<ScoreKind>) -> Vec<ContextHit> {
    let Some(rows) = val.as_array() else {
        return Vec::new();
    };
    rows.iter()
        .filter_map(|row| {
            let id = row.get("node_id")?.as_str()?.to_owned();
            let stage = SdlcStage::from_str(row.get("stage")?.as_str()?).ok()?;
            let kind = row.get("kind")?.as_str()?.to_owned();
            let title = row.get("title")?.as_str()?.to_owned();
            let content = row.get("content")?.as_str()?.to_owned();
            let status = row
                .get("status")
                .and_then(Value::as_str)
                .and_then(|s| NodeStatus::from_str(s).ok())
                .unwrap_or(NodeStatus::Active);
            let file_paths = row
                .get("file_paths")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(ToOwned::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            let artifact_ref = row
                .get("artifact_ref")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            let timestamp = row.get("timestamp").and_then(Value::as_i64);
            let score = match score_kind {
                Some(ScoreKind::Distance) => row
                    .get("$distance")
                    .and_then(Value::as_f64)
                    .map(|d| (1.0 - d) as f32),
                Some(ScoreKind::Bm25) => {
                    row.get("$score").and_then(Value::as_f64).map(|s| s as f32)
                }
                None => None,
            };
            Some(ContextHit {
                id,
                stage,
                kind,
                title,
                content,
                status,
                score,
                timestamp,
                file_paths,
                artifact_ref,
            })
        })
        .collect()
}

fn matches_filters(
    hit: &ContextHit,
    stages: &HashSet<SdlcStage>,
    file_paths: &[String],
    substring: Option<&str>,
    include_historical: bool,
) -> bool {
    if !include_historical && hit.status != NodeStatus::Active {
        return false;
    }
    if !stages.is_empty() && !stages.contains(&hit.stage) {
        return false;
    }
    if !file_paths.is_empty() {
        let overlaps = file_paths.iter().any(|wanted| {
            hit.file_paths
                .iter()
                .any(|p| p == wanted || p.ends_with(wanted) || p.contains(wanted))
        });
        if !overlaps {
            return false;
        }
    }
    if let Some(sub) = substring {
        let haystack = format!(
            "{}\n{}\n{}",
            hit.title,
            hit.content,
            hit.file_paths.join(" ")
        );
        if !haystack.contains(sub) {
            return false;
        }
    }
    true
}

fn fuse_context_rrf(lists: Vec<Vec<ContextHit>>, k: usize) -> Vec<ContextHit> {
    let mut scores: HashMap<String, (f32, ContextHit)> = HashMap::new();
    for list in lists {
        for (rank, hit) in list.into_iter().enumerate() {
            let contrib = 1.0 / (RRF_K + (rank as f32) + 1.0);
            scores
                .entry(hit.id.clone())
                .and_modify(|(s, _)| *s += contrib)
                .or_insert((contrib, hit));
        }
    }
    let mut ranked: Vec<(f32, ContextHit)> = scores.into_values().collect();
    ranked.sort_by(|a, b| {
        b.0.total_cmp(&a.0)
            .then_with(|| b.1.timestamp.cmp(&a.1.timestamp))
            .then_with(|| a.1.id.cmp(&b.1.id))
    });
    ranked
        .into_iter()
        .take(k.max(1))
        .map(|(score, mut hit)| {
            hit.score = Some(score);
            hit
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use valerie_memory::context::ContextLinkInput;

    use crate::config::{HybridCacheConfig, ServiceMode, StorageConfig};
    use crate::helix::test_support::HashEmbedder;

    use super::*;

    #[tokio::test]
    async fn sdlc_graph_superseding_substring_and_lineage() {
        let backend = HelixContextBackend::open(
            &StorageConfig::Memory {
                database: "sdlc-graph-test".into(),
            },
            &HybridCacheConfig::default(),
            ServiceMode::Writer,
            Arc::new(HashEmbedder::new(64)),
        )
        .await
        .unwrap();

        let ns = "p-valerie";

        // Planning: ADR-1 -> superseded by ADR-2.
        backend
            .upsert_nodes(
                ns,
                vec![
                    ContextNodeInput {
                        id: "plan/adr-1".into(),
                        stage: SdlcStage::Planning,
                        kind: "adr".into(),
                        title: "Use local SQLite auth.db".into(),
                        content: "Store user accounts in local auth.db sqlite file".into(),
                        status: NodeStatus::Active,
                        file_paths: vec!["crates/backend/src/auth/mod.rs".into()],
                        artifact_ref: None,
                        timestamp: Some(100),
                        supersedes: vec![],
                        resolves: vec![],
                        links: vec![],
                    },
                    ContextNodeInput {
                        id: "plan/adr-2".into(),
                        stage: SdlcStage::Planning,
                        kind: "adr".into(),
                        title: "Move auth store to RustFS object storage".into(),
                        content:
                            "Store accounts under <warehouse>/auth/ on RustFS instead of SQLite"
                                .into(),
                        status: NodeStatus::Active,
                        file_paths: vec!["crates/backend/src/auth/mod.rs".into()],
                        artifact_ref: None,
                        timestamp: Some(200),
                        supersedes: vec!["plan/adr-1".into()],
                        resolves: vec![],
                        links: vec![],
                    },
                    ContextNodeInput {
                        id: "sec/cve-2026-9999".into(),
                        stage: SdlcStage::Security,
                        kind: "finding".into(),
                        title: "CVE-2026-9999 token comparison timing leak".into(),
                        content:
                            "Use constant-time comparison for bearer tokens in auth middleware"
                                .into(),
                        status: NodeStatus::Active,
                        file_paths: vec!["crates/backend/src/api/auth.rs".into()],
                        artifact_ref: Some("sarif/run-1.json".into()),
                        timestamp: Some(300),
                        supersedes: vec![],
                        resolves: vec![],
                        links: vec![ContextLinkInput {
                            relation: "BLOCKS".into(),
                            target_id: "plan/adr-2".into(),
                        }],
                    },
                    ContextNodeInput {
                        id: "code/commit-abc".into(),
                        stage: SdlcStage::Coding,
                        kind: "commit".into(),
                        title: "Switch bearer token check to subtle::ConstantTimeEq".into(),
                        content: "Fixes CVE-2026-9999 timing leak in bearer auth middleware".into(),
                        status: NodeStatus::Active,
                        file_paths: vec!["crates/backend/src/api/auth.rs".into()],
                        artifact_ref: None,
                        timestamp: Some(400),
                        supersedes: vec![],
                        resolves: vec!["sec/cve-2026-9999".into()],
                        links: vec![ContextLinkInput {
                            relation: "IMPLEMENTS".into(),
                            target_id: "plan/adr-2".into(),
                        }],
                    },
                ],
            )
            .await
            .unwrap();

        // Active recall over planning returns ADR-2 and excludes superseded ADR-1.
        let active_plans = backend
            .recall_context(
                ns,
                ContextRecallRequest {
                    query: "auth storage SQLite RustFS".into(),
                    k: 5,
                    mode: RecallMode::Hybrid,
                    stages: vec![SdlcStage::Planning],
                    file_paths: vec![],
                    substring: None,
                    include_historical: false,
                },
            )
            .await
            .unwrap();
        let ids: Vec<&str> = active_plans.hits.iter().map(|h| h.id.as_str()).collect();
        assert_eq!(ids, vec!["plan/adr-2"]);

        // Historical recall with exact substring finds both the resolved CVE and fixing commit.
        let cve_hits = backend
            .recall_context(
                ns,
                ContextRecallRequest {
                    query: String::new(),
                    k: 5,
                    mode: RecallMode::Hybrid,
                    stages: vec![],
                    file_paths: vec!["crates/backend/src/api/auth.rs".into()],
                    substring: Some("CVE-2026-9999".into()),
                    include_historical: true,
                },
            )
            .await
            .unwrap();
        let cve_ids: HashSet<&str> = cve_hits.hits.iter().map(|h| h.id.as_str()).collect();
        assert!(cve_ids.contains("sec/cve-2026-9999"));
        assert!(cve_ids.contains("code/commit-abc"));

        // Lineage on ADR-2 shows SUPERSEDES -> ADR-1, and incoming BLOCKS + IMPLEMENTS.
        let lineage = backend
            .lineage(ns, "plan/adr-2")
            .await
            .unwrap()
            .expect("adr-2 lineage");
        assert_eq!(lineage.node.status, NodeStatus::Active);
        assert!(
            lineage.outgoing.iter().any(|e| e.relation == "SUPERSEDES"
                && e.node.id == "plan/adr-1"
                && e.node.status == NodeStatus::Superseded),
            "{lineage:?}"
        );
        assert!(
            lineage
                .incoming
                .iter()
                .any(|e| e.relation == "IMPLEMENTS" && e.node.id == "code/commit-abc"),
            "{lineage:?}"
        );
    }
}
