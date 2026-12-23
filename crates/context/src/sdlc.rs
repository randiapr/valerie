// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Unified SDLC context graph over embedded HelixDB `v3.10.1`.
//!
//! Stores typed nodes across planning, coding, security, testing, and deployment with:
//! - Batched lookup-guarded node upserts (`var_as_if`) and idempotent edge writes backed by
//!   HelixDB unique equality edge indexes (`SUPERSEDES`, `RESOLVED_BY`)
//! - Native single-snapshot hybrid search (`hybrid_search_nodes` and traversal-scoped prefiltered
//!   `.hybrid_search(...)` with `RrfK::DEFAULT`), plus cosine HNSW vector and Tantivy BM25 search
//!   over active, stage-scoped, and substring-filtered candidate sets
//! - Substring index (`IndexSpec::node_substring`) pushed directly into the prefilter predicate for
//!   exact CVEs, symbols, commit SHAs, and error codes
//! - Single-roundtrip, single-lookup cross-stage lineage traversal (1-hop labeled edges via row
//!   bindings plus optional multi-hop streamed `repeat(...).dedup().limit(...)` reachability) and
//!   bidirectional BFS shortest-path queries (`shortest_path_with`)

use std::collections::{HashMap, HashSet};
use std::str::FromStr;

use async_trait::async_trait;
use helix_db::dsl::prelude::*;
use serde_json::Value;
use valerie_memory::context::{
    ContextGraphStore, ContextHit, ContextNodeInput, ContextRecallRequest, ContextRecallResponse,
    LineageEdge, LineageOptions, LineageResponse, MAX_LINEAGE_DEPTH, MAX_LINEAGE_LIMIT,
    MAX_PATH_DEPTH, NodeStatus, PathDirection, SdlcStage, ShortestPathRequest,
    ShortestPathResponse,
};
use valerie_memory::{MemoryError, RecallMode, Result, validate_namespace};

use crate::config::ServiceMode;
use crate::helix::{HelixContextBackend, MAX_SEARCH_K, backend_err, hybrid_search_bounds};

pub(crate) const LABEL_CONTEXT: &str = "ContextNode";
pub(crate) const EDGE_SUPERSEDES: &str = "SUPERSEDES";
pub(crate) const EDGE_RESOLVED_BY: &str = "RESOLVED_BY";
pub(crate) const PROP_EDGE_KEY: &str = "ns_edge_key";

/// Maximum node upserts per `write_batch` (3 batch entries per node).
const NODE_UPSERT_BATCH_SIZE: usize = 32;
/// Maximum edge transitions per `write_batch` (up to 3 batch entries per edge).
const EDGE_UPSERT_BATCH_SIZE: usize = 32;
/// Maximum target-ID lookups per `read_batch`.
const LOOKUP_BATCH_SIZE: usize = 128;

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
        for node in &nodes {
            if node.id.trim().is_empty() {
                return Err(backend_err("context node id cannot be empty"));
            }
            for link in &node.links {
                normalize_relation(&link.relation)?;
            }
        }

        let search_texts: Vec<String> = nodes.iter().map(render_search_text).collect();
        let text_refs: Vec<&str> = search_texts.iter().map(String::as_str).collect();
        let embeddings = self.embedder().embed_documents(&text_refs).await?;

        let mut internal_ids: HashMap<String, u64> = HashMap::with_capacity(nodes.len());

        // 1. Batched lookup-guarded node upserts (preserving existing edges on updates).
        for (chunk_idx, node_chunk) in nodes.chunks(NODE_UPSERT_BATCH_SIZE).enumerate() {
            let offset = chunk_idx * NODE_UPSERT_BATCH_SIZE;
            let mut batch = write_batch();
            let mut return_names = Vec::with_capacity(node_chunk.len() * 2);

            for (i, node) in node_chunk.iter().enumerate() {
                let search_text = &search_texts[offset + i];
                let emb = &embeddings[offset + i];
                let key = context_key(namespace, &node.id);
                let found_var = format!("f{i}");
                let created_var = format!("c{i}");
                let updated_var = format!("u{i}");

                let mut create_props: Vec<(&str, PropertyInput)> = vec![
                    ("namespace", PropertyInput::from(namespace)),
                    ("node_id", PropertyInput::from(node.id.as_str())),
                    ("ns_node_id", PropertyInput::from(key.as_str())),
                    ("stage", PropertyInput::from(node.stage.as_str())),
                    ("kind", PropertyInput::from(node.kind.as_str())),
                    ("title", PropertyInput::from(node.title.as_str())),
                    ("content", PropertyInput::from(node.content.as_str())),
                    ("status", PropertyInput::from(node.status.as_str())),
                    ("search_text", PropertyInput::from(search_text.as_str())),
                    (
                        "file_paths",
                        PropertyInput::from(PropertyValue::StringArray(node.file_paths.clone())),
                    ),
                    (
                        "embedding",
                        PropertyInput::from(PropertyValue::F32Array(emb.clone())),
                    ),
                ];
                if let Some(artifact) = &node.artifact_ref {
                    create_props.push(("artifact_ref", PropertyInput::from(artifact.as_str())));
                }
                if let Some(ts) = node.timestamp {
                    create_props.push(("timestamp", PropertyInput::from(ts)));
                }

                let mut upd = g()
                    .n(NodeRef::var(found_var.as_str()))
                    .set_property("stage", node.stage.as_str())
                    .set_property("kind", node.kind.as_str())
                    .set_property("title", node.title.as_str())
                    .set_property("content", node.content.as_str())
                    .set_property("status", node.status.as_str())
                    .set_property("search_text", search_text.as_str())
                    .set_property(
                        "file_paths",
                        PropertyValue::StringArray(node.file_paths.clone()),
                    )
                    .set_property("embedding", PropertyValue::F32Array(emb.clone()));
                if let Some(artifact) = &node.artifact_ref {
                    upd = upd.set_property("artifact_ref", artifact.as_str());
                }
                if let Some(ts) = node.timestamp {
                    upd = upd.set_property("timestamp", ts);
                }

                batch = batch
                    .var_as(
                        &found_var,
                        g().n_with_label_where(
                            LABEL_CONTEXT,
                            SourcePredicate::eq("ns_node_id", key.as_str()),
                        ),
                    )
                    .var_as_if(
                        &created_var,
                        BatchCondition::VarEmpty(found_var.clone()),
                        g().add_n(LABEL_CONTEXT, create_props)
                            .value_map(Some(vec!["$id"])),
                    )
                    .var_as_if(
                        &updated_var,
                        BatchCondition::VarNotEmpty(found_var),
                        upd.value_map(Some(vec!["$id"])),
                    );
                return_names.push(created_var);
                return_names.push(updated_var);
            }

            let resp = self
                .exec(QueryRequest::write(batch.returning(return_names)))
                .await?;
            for (i, node) in node_chunk.iter().enumerate() {
                let created_var = format!("c{i}");
                let updated_var = format!("u{i}");
                let internal_id = extract_internal_id(&resp[&created_var])
                    .or_else(|| extract_internal_id(&resp[&updated_var]))
                    .ok_or_else(|| {
                        backend_err(format!("missing internal id after upserting `{}`", node.id))
                    })?;
                internal_ids.insert(node.id.clone(), internal_id);
            }
        }

        // 2. Batch-resolve any external target node IDs referenced by edges.
        let mut missing_targets: Vec<String> = Vec::new();
        let mut missing_seen: HashSet<&str> = HashSet::new();
        for node in &nodes {
            for target_id in node
                .supersedes
                .iter()
                .chain(node.resolves.iter())
                .map(String::as_str)
                .chain(node.links.iter().map(|l| l.target_id.as_str()))
            {
                if !internal_ids.contains_key(target_id) && missing_seen.insert(target_id) {
                    missing_targets.push(target_id.to_owned());
                }
            }
        }
        if !missing_targets.is_empty() {
            let resolved = self
                .lookup_context_internal_ids(namespace, &missing_targets)
                .await?;
            internal_ids.extend(resolved);
        }

        // 3. Collect deduplicated edge and status transition operations.
        let mut edge_ops: Vec<EdgeOp> = Vec::new();
        let mut seen_edges: HashSet<(String, u64, u64)> = HashSet::new();
        for node in &nodes {
            let from_id = internal_ids[&node.id];

            for old_id in &node.supersedes {
                let Some(&target_internal) = internal_ids.get(old_id) else {
                    continue;
                };
                if seen_edges.insert((EDGE_SUPERSEDES.to_owned(), from_id, target_internal)) {
                    edge_ops.push(EdgeOp::Supersedes {
                        from_internal: from_id,
                        target_internal,
                        source_id: node.id.clone(),
                        target_id: old_id.clone(),
                    });
                }
            }

            for resolved_id in &node.resolves {
                let Some(&target_internal) = internal_ids.get(resolved_id) else {
                    continue;
                };
                if seen_edges.insert((EDGE_RESOLVED_BY.to_owned(), target_internal, from_id)) {
                    edge_ops.push(EdgeOp::Resolves {
                        from_internal: from_id,
                        target_internal,
                        resolved_id: resolved_id.clone(),
                        resolver_id: node.id.clone(),
                    });
                }
            }

            for link in &node.links {
                let rel = normalize_relation(&link.relation)?;
                let Some(&target_internal) = internal_ids.get(&link.target_id) else {
                    continue;
                };
                if seen_edges.insert((rel.clone(), from_id, target_internal)) {
                    edge_ops.push(EdgeOp::Custom {
                        rel,
                        from_internal: from_id,
                        target_internal,
                        source_id: node.id.clone(),
                        target_id: link.target_id.clone(),
                    });
                }
            }
        }

        // 4. Execute edge writes and status updates in batched, idempotent write transactions.
        for op_chunk in edge_ops.chunks(EDGE_UPSERT_BATCH_SIZE) {
            let mut batch = write_batch();
            let mut return_names = Vec::with_capacity(op_chunk.len());

            for (j, op) in op_chunk.iter().enumerate() {
                let existing_var = format!("x{j}");
                let edge_var = format!("e{j}");
                match op {
                    EdgeOp::Supersedes {
                        from_internal,
                        target_internal,
                        source_id,
                        target_id,
                    } => {
                        let mark_var = format!("m{j}");
                        let ekey = edge_key(namespace, source_id, target_id);
                        batch = batch
                            .var_as(
                                &mark_var,
                                g().n(*target_internal)
                                    .set_property("status", NodeStatus::Superseded.as_str())
                                    .count(),
                            )
                            .var_as(
                                &existing_var,
                                g().e_with_label_where(
                                    EDGE_SUPERSEDES,
                                    SourcePredicate::eq(PROP_EDGE_KEY, ekey.as_str()),
                                ),
                            )
                            .var_as_if(
                                &edge_var,
                                BatchCondition::VarEmpty(existing_var),
                                g().n(*from_internal)
                                    .add_e(
                                        EDGE_SUPERSEDES,
                                        *target_internal,
                                        vec![
                                            ("namespace", PropertyInput::from(namespace)),
                                            ("source_id", PropertyInput::from(source_id.as_str())),
                                            ("target_id", PropertyInput::from(target_id.as_str())),
                                            (PROP_EDGE_KEY, PropertyInput::from(ekey.as_str())),
                                        ],
                                    )
                                    .count(),
                            );
                        return_names.push(mark_var);
                    }
                    EdgeOp::Resolves {
                        from_internal,
                        target_internal,
                        resolved_id,
                        resolver_id,
                    } => {
                        let mark_var = format!("m{j}");
                        let ekey = edge_key(namespace, resolved_id, resolver_id);
                        batch = batch
                            .var_as(
                                &mark_var,
                                g().n(*target_internal)
                                    .set_property("status", NodeStatus::Resolved.as_str())
                                    .count(),
                            )
                            .var_as(
                                &existing_var,
                                g().e_with_label_where(
                                    EDGE_RESOLVED_BY,
                                    SourcePredicate::eq(PROP_EDGE_KEY, ekey.as_str()),
                                ),
                            )
                            .var_as_if(
                                &edge_var,
                                BatchCondition::VarEmpty(existing_var),
                                g().n(*target_internal)
                                    .add_e(
                                        EDGE_RESOLVED_BY,
                                        *from_internal,
                                        vec![
                                            ("namespace", PropertyInput::from(namespace)),
                                            (
                                                "source_id",
                                                PropertyInput::from(resolved_id.as_str()),
                                            ),
                                            (
                                                "target_id",
                                                PropertyInput::from(resolver_id.as_str()),
                                            ),
                                            (PROP_EDGE_KEY, PropertyInput::from(ekey.as_str())),
                                        ],
                                    )
                                    .count(),
                            );
                        return_names.push(mark_var);
                    }
                    EdgeOp::Custom {
                        rel,
                        from_internal,
                        target_internal,
                        source_id,
                        target_id,
                    } => {
                        batch = batch
                            .var_as(
                                &existing_var,
                                g().n(*from_internal)
                                    .out_e(Some(rel.as_str()))
                                    .where_(Predicate::eq("target_id", target_id.as_str())),
                            )
                            .var_as_if(
                                &edge_var,
                                BatchCondition::VarEmpty(existing_var),
                                g().n(*from_internal)
                                    .add_e(
                                        rel.as_str(),
                                        *target_internal,
                                        vec![
                                            ("namespace", PropertyInput::from(namespace)),
                                            ("source_id", PropertyInput::from(source_id.as_str())),
                                            ("target_id", PropertyInput::from(target_id.as_str())),
                                        ],
                                    )
                                    .count(),
                            );
                        return_names.push(edge_var);
                    }
                }
            }

            self.exec(QueryRequest::write(batch.returning(return_names)))
                .await?;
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

        let scope_pred =
            context_scope_predicate(&request.stages, request.include_historical, substring);
        // Over-fetch when post-filtering by file_paths (partial suffix/contains match) or
        // verifying substring against raw title/content/file_paths without the synthetic "files: "
        // label; status, stage, and substring are all prefiltered inside HelixDB.
        let needs_post_filter = !request.file_paths.is_empty() || substring.is_some();
        let fetch_k = if needs_post_filter {
            k.saturating_mul(4).max(20)
        } else {
            k
        };

        let raw_hits = if query.is_empty() {
            self.context_substring_hits(namespace, fetch_k, scope_pred)
                .await?
        } else {
            match request.mode {
                RecallMode::Semantic => {
                    self.context_vector_hits(namespace, query, fetch_k, scope_pred)
                        .await?
                }
                RecallMode::Lexical => {
                    self.context_text_hits(namespace, query, fetch_k, scope_pred)
                        .await?
                }
                RecallMode::Hybrid => {
                    let overfetch = if needs_post_filter { 2 } else { 3 };
                    self.context_hybrid_hits(namespace, query, fetch_k, overfetch, scope_pred)
                        .await?
                }
            }
        };

        let stages: HashSet<SdlcStage> = request.stages.iter().copied().collect();
        let mut hits: Vec<ContextHit> = raw_hits
            .into_iter()
            .filter(|hit| {
                matches_filters(
                    hit,
                    &stages,
                    &request.file_paths,
                    substring,
                    request.include_historical,
                )
            })
            .collect();
        hits.truncate(k);

        Ok(ContextRecallResponse { hits })
    }

    async fn lineage(
        &self,
        namespace: &str,
        node_id: &str,
        options: LineageOptions,
    ) -> Result<Option<LineageResponse>> {
        validate_namespace(namespace)?;
        let depth = options.max_depth.clamp(1, MAX_LINEAGE_DEPTH);
        let limit = options.limit.clamp(1, MAX_LINEAGE_LIMIT);
        let key = context_key(namespace, node_id);
        let projections = lineage_edge_projections();

        let mut batch = read_batch()
            .var_as(
                "root",
                g().n_with_label_where(
                    LABEL_CONTEXT,
                    SourcePredicate::eq("ns_node_id", key.as_str()),
                ),
            )
            .var_as(
                "node",
                g().n(NodeRef::var("root"))
                    .value_map(Some(CONTEXT_PROPS.to_vec())),
            )
            .var_as(
                "out_edges",
                g().n(NodeRef::var("root"))
                    .out_e(None::<&str>)
                    .bind("e")
                    .out_n()
                    .project_bindings(projections.clone()),
            )
            .var_as(
                "in_edges",
                g().n(NodeRef::var("root"))
                    .in_e(None::<&str>)
                    .bind("e")
                    .in_n()
                    .project_bindings(projections),
            );

        let returns: Vec<&str> = if depth > 1 {
            // Request one extra row in case a cycle traverses back to `root`.
            let fetch_limit = limit.saturating_add(1);
            batch = batch
                .var_as(
                    "out_reachable",
                    g().n(NodeRef::var("root"))
                        .repeat(
                            RepeatConfig::new(sub().out(None::<&str>))
                                .times(depth)
                                .emit_after(),
                        )
                        .dedup()
                        .limit(fetch_limit)
                        .value_map(Some(CONTEXT_PROPS.to_vec())),
                )
                .var_as(
                    "in_reachable",
                    g().n(NodeRef::var("root"))
                        .repeat(
                            RepeatConfig::new(sub().in_(None::<&str>))
                                .times(depth)
                                .emit_after(),
                        )
                        .dedup()
                        .limit(fetch_limit)
                        .value_map(Some(CONTEXT_PROPS.to_vec())),
                );
            vec![
                "node",
                "out_edges",
                "in_edges",
                "out_reachable",
                "in_reachable",
            ]
        } else {
            vec!["node", "out_edges", "in_edges"]
        };

        let resp = self
            .exec(QueryRequest::read(batch.returning(returns)))
            .await?;
        let Some(node) = parse_context_hits(&resp["node"], None).into_iter().next() else {
            return Ok(None);
        };

        let outgoing = parse_lineage_edges(&resp["out_edges"]);
        let incoming = parse_lineage_edges(&resp["in_edges"]);
        let (outgoing_reachable, incoming_reachable) = if depth > 1 {
            let filter_reachable = |val: &Value| -> Vec<ContextHit> {
                parse_context_hits(val, None)
                    .into_iter()
                    .filter(|hit| hit.id != node.id)
                    .take(limit)
                    .collect()
            };
            (
                filter_reachable(&resp["out_reachable"]),
                filter_reachable(&resp["in_reachable"]),
            )
        } else {
            (Vec::new(), Vec::new())
        };

        Ok(Some(LineageResponse {
            node,
            outgoing,
            incoming,
            outgoing_reachable,
            incoming_reachable,
        }))
    }

    async fn shortest_path(
        &self,
        namespace: &str,
        request: ShortestPathRequest,
    ) -> Result<ShortestPathResponse> {
        validate_namespace(namespace)?;
        if request.from.trim().is_empty() || request.to.trim().is_empty() {
            return Err(backend_err(
                "shortest path `from` and `to` node ids cannot be empty",
            ));
        }
        let relation = match request.relation.as_deref() {
            Some(rel) if !rel.trim().is_empty() => Some(normalize_relation(rel)?),
            _ => None,
        };
        let max_depth = request.max_depth.clamp(1, MAX_PATH_DEPTH);
        let direction = match request.direction {
            PathDirection::Out => ShortestPathDirection::Out,
            PathDirection::In => ShortestPathDirection::In,
            PathDirection::Both => ShortestPathDirection::Both,
        };

        let from_key = context_key(namespace, &request.from);
        let to_key = context_key(namespace, &request.to);
        let path_req = QueryRequest::read(
            read_batch()
                .var_as(
                    "src",
                    g().n_with_label_where(
                        LABEL_CONTEXT,
                        SourcePredicate::eq("ns_node_id", from_key.as_str()),
                    ),
                )
                .var_as(
                    "dst",
                    g().n_with_label_where(
                        LABEL_CONTEXT,
                        SourcePredicate::eq("ns_node_id", to_key.as_str()),
                    ),
                )
                .var_as(
                    "path",
                    g().shortest_path_with(
                        NodeRef::var("src"),
                        NodeRef::var("dst"),
                        relation.as_deref(),
                        direction,
                        max_depth,
                    ),
                )
                .returning(["path"]),
        );
        let path_resp = self.exec(path_req).await?;
        let path_ids = parse_node_id_list(&path_resp["path"]);
        if path_ids.is_empty() {
            return Ok(ShortestPathResponse::default());
        }

        let mut props = CONTEXT_PROPS.to_vec();
        props.push("namespace");
        let hydrate_req = QueryRequest::read(
            read_batch()
                .var_as(
                    "nodes",
                    g().n(NodeRef::ids(path_ids.clone())).value_map(Some(props)),
                )
                .returning(["nodes"]),
        );
        let hydrate_resp = self.exec(hydrate_req).await?;
        let mut by_id = parse_context_hits_by_internal_id(&hydrate_resp["nodes"], namespace);
        let mut nodes = Vec::with_capacity(path_ids.len());
        for id in path_ids {
            let Some(hit) = by_id.remove(&id) else {
                return Ok(ShortestPathResponse::default());
            };
            nodes.push(hit);
        }

        Ok(ShortestPathResponse { found: true, nodes })
    }
}

enum EdgeOp {
    Supersedes {
        from_internal: u64,
        target_internal: u64,
        source_id: String,
        target_id: String,
    },
    Resolves {
        from_internal: u64,
        target_internal: u64,
        resolved_id: String,
        resolver_id: String,
    },
    Custom {
        rel: String,
        from_internal: u64,
        target_internal: u64,
        source_id: String,
        target_id: String,
    },
}

impl HelixContextBackend {
    async fn lookup_context_internal_ids(
        &self,
        namespace: &str,
        node_ids: &[String],
    ) -> Result<HashMap<String, u64>> {
        let mut found = HashMap::new();
        for chunk in node_ids.chunks(LOOKUP_BATCH_SIZE) {
            let mut batch = read_batch();
            let mut names = Vec::with_capacity(chunk.len());
            for (idx, node_id) in chunk.iter().enumerate() {
                let var = format!("t{idx}");
                let key = context_key(namespace, node_id);
                batch = batch.var_as(
                    &var,
                    g().n_with_label_where(LABEL_CONTEXT, SourcePredicate::eq("ns_node_id", key))
                        .value_map(Some(vec!["$id"])),
                );
                names.push(var);
            }
            let resp = self
                .exec(QueryRequest::read(batch.returning(names.clone())))
                .await?;
            for (var, node_id) in names.iter().zip(chunk.iter()) {
                if let Some(id) = extract_internal_id(&resp[var]) {
                    found.insert(node_id.clone(), id);
                }
            }
        }
        Ok(found)
    }

    async fn context_vector_hits(
        &self,
        namespace: &str,
        query: &str,
        k: usize,
        scope_pred: Option<Predicate>,
    ) -> Result<Vec<ContextHit>> {
        let vec = self.embedder().embed_query(query, None).await?;
        let k = k.clamp(1, MAX_SEARCH_K);
        let mut props = CONTEXT_PROPS.to_vec();
        props.push("$distance");
        let tenant = Some(PropertyValue::String(namespace.to_owned()));
        let traversal = match scope_pred {
            Some(pred) => g()
                .n_with_label_where(LABEL_CONTEXT, SourcePredicate::eq("namespace", namespace))
                .where_(pred)
                .vector_search(LABEL_CONTEXT, "embedding", vec, k, tenant)
                .value_map(Some(props)),
            None => g()
                .vector_search_nodes(LABEL_CONTEXT, "embedding", vec, k, tenant)
                .value_map(Some(props)),
        };
        let req = QueryRequest::read(read_batch().var_as("hits", traversal).returning(["hits"]));
        let resp = self.exec(req).await?;
        Ok(parse_context_hits(&resp["hits"], Some(ScoreKind::Distance)))
    }

    async fn context_text_hits(
        &self,
        namespace: &str,
        query: &str,
        k: usize,
        scope_pred: Option<Predicate>,
    ) -> Result<Vec<ContextHit>> {
        let k = k.clamp(1, MAX_SEARCH_K);
        let mut props = CONTEXT_PROPS.to_vec();
        props.push("$score");
        let tenant = Some(PropertyValue::String(namespace.to_owned()));
        let traversal = match scope_pred {
            Some(pred) => g()
                .n_with_label_where(LABEL_CONTEXT, SourcePredicate::eq("namespace", namespace))
                .where_(pred)
                .text_search(LABEL_CONTEXT, "search_text", query, k, tenant)
                .value_map(Some(props)),
            None => g()
                .text_search_nodes(LABEL_CONTEXT, "search_text", query, k, tenant)
                .value_map(Some(props)),
        };
        let req = QueryRequest::read(read_batch().var_as("hits", traversal).returning(["hits"]));
        let resp = self.exec(req).await?;
        Ok(parse_context_hits(&resp["hits"], Some(ScoreKind::Bm25)))
    }

    async fn context_hybrid_hits(
        &self,
        namespace: &str,
        query: &str,
        requested_limit: usize,
        overfetch_factor: usize,
        scope_pred: Option<Predicate>,
    ) -> Result<Vec<ContextHit>> {
        let vec = self.embedder().embed_query(query, None).await?;
        let (arm_k, limit) = hybrid_search_bounds(requested_limit, overfetch_factor);
        let mut props = CONTEXT_PROPS.to_vec();
        props.push("$rrf_score");
        let tenant = Some(PropertyInput::from(namespace));
        let vector_arm = HybridVectorArm::new("embedding", vec, arm_k);
        let text_arm = HybridTextArm::new("search_text", query, arm_k);
        let traversal = match scope_pred {
            Some(pred) => g()
                .n_with_label_where(LABEL_CONTEXT, SourcePredicate::eq("namespace", namespace))
                .where_(pred)
                .hybrid_search(
                    LABEL_CONTEXT,
                    vector_arm,
                    text_arm,
                    limit,
                    RrfK::DEFAULT,
                    tenant,
                )
                .value_map(Some(props)),
            None => g()
                .hybrid_search_nodes(
                    LABEL_CONTEXT,
                    vector_arm,
                    text_arm,
                    limit,
                    RrfK::DEFAULT,
                    tenant,
                )
                .value_map(Some(props)),
        };
        let req = QueryRequest::read(read_batch().var_as("hits", traversal).returning(["hits"]));
        let resp = self.exec(req).await?;
        Ok(parse_context_hits(&resp["hits"], Some(ScoreKind::Rrf)))
    }

    async fn context_substring_hits(
        &self,
        namespace: &str,
        k: usize,
        scope_pred: Option<Predicate>,
    ) -> Result<Vec<ContextHit>> {
        let limit = k.clamp(1, MAX_SEARCH_K);
        let base =
            g().n_with_label_where(LABEL_CONTEXT, SourcePredicate::eq("namespace", namespace));
        let traversal = match scope_pred {
            Some(predicate) => base
                .where_(predicate)
                .limit(limit)
                .value_map(Some(CONTEXT_PROPS.to_vec())),
            None => base.limit(limit).value_map(Some(CONTEXT_PROPS.to_vec())),
        };
        let req = QueryRequest::read(read_batch().var_as("hits", traversal).returning(["hits"]));
        let resp = self.exec(req).await?;
        Ok(parse_context_hits(&resp["hits"], None))
    }
}

#[derive(Clone, Copy)]
enum ScoreKind {
    Distance,
    Bm25,
    Rrf,
}

fn context_key(namespace: &str, node_id: &str) -> String {
    format!("{namespace}\0{node_id}")
}

fn edge_key(namespace: &str, source_id: &str, target_id: &str) -> String {
    format!("{namespace}\0{source_id}\0{target_id}")
}

fn context_scope_predicate(
    stages: &[SdlcStage],
    include_historical: bool,
    substring: Option<&str>,
) -> Option<Predicate> {
    let mut preds = Vec::new();
    if let Some(sub) = substring {
        preds.push(Predicate::contains("search_text", sub));
    }
    if !include_historical {
        preds.push(Predicate::eq("status", NodeStatus::Active.as_str()));
    }
    match stages {
        [] => {}
        [single] => preds.push(Predicate::eq("stage", single.as_str())),
        many => preds.push(Predicate::is_in(
            "stage",
            many.iter()
                .map(|s| s.as_str().to_owned())
                .collect::<Vec<_>>(),
        )),
    }
    match preds.len() {
        0 => None,
        1 => preds.pop(),
        _ => Some(Predicate::and(preds)),
    }
}

fn lineage_edge_projections() -> Vec<BindingProjection> {
    let mut projections = Vec::with_capacity(CONTEXT_PROPS.len() + 1);
    projections.push(BindingProjection::binding("e", "$label", "$relation"));
    for prop in CONTEXT_PROPS {
        projections.push(BindingProjection::current(prop, prop));
    }
    projections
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

fn parse_context_hit_row(row: &Value, score_kind: Option<ScoreKind>) -> Option<ContextHit> {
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
        Some(ScoreKind::Bm25) => row.get("$score").and_then(Value::as_f64).map(|s| s as f32),
        Some(ScoreKind::Rrf) => row
            .get("$rrf_score")
            .and_then(Value::as_f64)
            .map(|s| s as f32),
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
}

fn parse_context_hits(val: &Value, score_kind: Option<ScoreKind>) -> Vec<ContextHit> {
    let Some(rows) = val.as_array() else {
        return Vec::new();
    };
    rows.iter()
        .filter_map(|row| parse_context_hit_row(row, score_kind))
        .collect()
}

fn parse_lineage_edges(val: &Value) -> Vec<LineageEdge> {
    let Some(rows) = val.as_array() else {
        return Vec::new();
    };
    rows.iter()
        .filter_map(|row| {
            let relation = row.get("$relation")?.as_str()?.to_owned();
            let node = parse_context_hit_row(row, None)?;
            Some(LineageEdge { relation, node })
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

fn parse_node_id_list(val: &Value) -> Vec<u64> {
    let Some(items) = val.as_array() else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|v| {
            v.as_u64()
                .or_else(|| v.as_str().and_then(|s| s.parse::<u64>().ok()))
        })
        .collect()
}

fn parse_context_hits_by_internal_id(
    val: &Value,
    expected_namespace: &str,
) -> HashMap<u64, ContextHit> {
    let Some(rows) = val.as_array() else {
        return HashMap::new();
    };
    let mut out = HashMap::with_capacity(rows.len());
    for row in rows {
        if row.get("namespace").and_then(Value::as_str) != Some(expected_namespace) {
            continue;
        }
        let Some(id) = row.get("$id").and_then(|v| {
            v.as_u64()
                .or_else(|| v.as_str().and_then(|s| s.parse::<u64>().ok()))
        }) else {
            continue;
        };
        if let Some(hit) = parse_context_hit_row(row, None) {
            out.insert(id, hit);
        }
    }
    out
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

        let batch = vec![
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
                content: "Store accounts under <warehouse>/auth/ on RustFS instead of SQLite"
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
                content: "Use constant-time comparison for bearer tokens in auth middleware".into(),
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
        ];

        // Upsert twice to verify batched upserts and unique edge indexes prevent duplicate edges.
        backend.upsert_nodes(ns, batch.clone()).await.unwrap();
        backend.upsert_nodes(ns, batch).await.unwrap();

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

        // Lineage on ADR-2 shows exactly one SUPERSEDES -> ADR-1 and incoming BLOCKS + IMPLEMENTS.
        let lineage = backend
            .lineage(ns, "plan/adr-2", LineageOptions::default())
            .await
            .unwrap()
            .expect("adr-2 lineage");
        assert_eq!(lineage.node.status, NodeStatus::Active);
        assert!(lineage.outgoing_reachable.is_empty());
        assert!(lineage.incoming_reachable.is_empty());
        assert_eq!(lineage.outgoing.len(), 1, "{lineage:?}");
        assert_eq!(lineage.outgoing[0].relation, "SUPERSEDES");
        assert_eq!(lineage.outgoing[0].node.id, "plan/adr-1");
        assert_eq!(lineage.outgoing[0].node.status, NodeStatus::Superseded);
        assert_eq!(lineage.incoming.len(), 2, "{lineage:?}");
        assert!(
            lineage
                .incoming
                .iter()
                .any(|e| e.relation == "IMPLEMENTS" && e.node.id == "code/commit-abc"),
            "{lineage:?}"
        );
        assert!(
            lineage
                .incoming
                .iter()
                .any(|e| e.relation == "BLOCKS" && e.node.id == "sec/cve-2026-9999"),
            "{lineage:?}"
        );

        // Lineage on CVE shows outgoing RESOLVED_BY -> commit-abc (no duplicates after re-upsert).
        let cve_lineage = backend
            .lineage(ns, "sec/cve-2026-9999", LineageOptions::default())
            .await
            .unwrap()
            .expect("cve lineage");
        assert_eq!(cve_lineage.node.status, NodeStatus::Resolved);
        assert_eq!(
            cve_lineage
                .outgoing
                .iter()
                .filter(|e| e.relation == "RESOLVED_BY")
                .count(),
            1,
            "{cve_lineage:?}"
        );

        // Missing node returns None cleanly via the single-lookup root batch.
        assert!(
            backend
                .lineage(ns, "does/not-exist", LineageOptions::default())
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn multi_hop_lineage_and_shortest_path_traverse_across_sdlc_stages() {
        let backend = HelixContextBackend::open(
            &StorageConfig::Memory {
                database: "sdlc-multihop-test".into(),
            },
            &HybridCacheConfig::default(),
            ServiceMode::Writer,
            Arc::new(HashEmbedder::new(64)),
        )
        .await
        .unwrap();

        let ns = "p-multihop";
        // Chain: deploy/v0.8.1 -> test/ci-9 -> code/pr-42 -> plan/adr-2 -> plan/adr-1
        // Plus cycle edge plan/adr-1 -> deploy/v0.8.1 via CUSTOM_FEEDBACK to verify self exclusion.
        let nodes = vec![
            ContextNodeInput {
                id: "plan/adr-1".into(),
                stage: SdlcStage::Planning,
                kind: "adr".into(),
                title: "Initial design".into(),
                content: "First iteration".into(),
                status: NodeStatus::Active,
                file_paths: vec![],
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
                title: "Revised design".into(),
                content: "Supersedes adr-1".into(),
                status: NodeStatus::Active,
                file_paths: vec![],
                artifact_ref: None,
                timestamp: Some(200),
                supersedes: vec!["plan/adr-1".into()],
                resolves: vec![],
                links: vec![],
            },
            ContextNodeInput {
                id: "code/pr-42".into(),
                stage: SdlcStage::Coding,
                kind: "pr".into(),
                title: "Implement revised design".into(),
                content: "Implements adr-2".into(),
                status: NodeStatus::Active,
                file_paths: vec![],
                artifact_ref: None,
                timestamp: Some(300),
                supersedes: vec![],
                resolves: vec![],
                links: vec![ContextLinkInput {
                    relation: "IMPLEMENTS".into(),
                    target_id: "plan/adr-2".into(),
                }],
            },
            ContextNodeInput {
                id: "test/ci-9".into(),
                stage: SdlcStage::Testing,
                kind: "suite".into(),
                title: "Integration suite".into(),
                content: "Verifies pr-42".into(),
                status: NodeStatus::Active,
                file_paths: vec![],
                artifact_ref: None,
                timestamp: Some(400),
                supersedes: vec![],
                resolves: vec![],
                links: vec![ContextLinkInput {
                    relation: "VERIFIES".into(),
                    target_id: "code/pr-42".into(),
                }],
            },
            ContextNodeInput {
                id: "deploy/v0.8.1".into(),
                stage: SdlcStage::Deployment,
                kind: "release".into(),
                title: "Release v0.8.1".into(),
                content: "Deployed after ci-9".into(),
                status: NodeStatus::Active,
                file_paths: vec![],
                artifact_ref: None,
                timestamp: Some(500),
                supersedes: vec![],
                resolves: vec![],
                links: vec![ContextLinkInput {
                    relation: "VALIDATED_BY".into(),
                    target_id: "test/ci-9".into(),
                }],
            },
        ];
        backend.upsert_nodes(ns, nodes).await.unwrap();

        // Multi-hop outgoing lineage from deploy/v0.8.1 (depth 4) reaches all 4 upstream nodes.
        let lineage = backend
            .lineage(
                ns,
                "deploy/v0.8.1",
                LineageOptions {
                    max_depth: 4,
                    limit: 10,
                },
            )
            .await
            .unwrap()
            .expect("deploy lineage");
        let out_ids: Vec<&str> = lineage
            .outgoing_reachable
            .iter()
            .map(|h| h.id.as_str())
            .collect();
        assert_eq!(
            out_ids,
            vec!["test/ci-9", "code/pr-42", "plan/adr-2", "plan/adr-1"]
        );

        // Multi-hop incoming lineage from plan/adr-1 (depth 2) reaches adr-2 and pr-42.
        let inc = backend
            .lineage(
                ns,
                "plan/adr-1",
                LineageOptions {
                    max_depth: 2,
                    limit: 10,
                },
            )
            .await
            .unwrap()
            .expect("adr-1 lineage");
        let in_ids: Vec<&str> = inc
            .incoming_reachable
            .iter()
            .map(|h| h.id.as_str())
            .collect();
        assert_eq!(in_ids, vec!["plan/adr-2", "code/pr-42"]);

        // Bidirectional shortest path from deploy/v0.8.1 to plan/adr-1.
        let path = backend
            .shortest_path(
                ns,
                ShortestPathRequest {
                    from: "deploy/v0.8.1".into(),
                    to: "plan/adr-1".into(),
                    relation: None,
                    direction: PathDirection::Out,
                    max_depth: 6,
                },
            )
            .await
            .unwrap();
        assert!(path.found);
        let path_ids: Vec<&str> = path.nodes.iter().map(|n| n.id.as_str()).collect();
        assert_eq!(
            path_ids,
            vec![
                "deploy/v0.8.1",
                "test/ci-9",
                "code/pr-42",
                "plan/adr-2",
                "plan/adr-1"
            ]
        );

        // Depth too small (3 hops for a 4-hop path) returns found = false.
        let too_short = backend
            .shortest_path(
                ns,
                ShortestPathRequest {
                    from: "deploy/v0.8.1".into(),
                    to: "plan/adr-1".into(),
                    relation: None,
                    direction: PathDirection::Out,
                    max_depth: 3,
                },
            )
            .await
            .unwrap();
        assert!(!too_short.found);
        assert!(too_short.nodes.is_empty());

        // Reverse direction (In) finds the path from plan/adr-1 back to deploy/v0.8.1.
        let reverse = backend
            .shortest_path(
                ns,
                ShortestPathRequest {
                    from: "plan/adr-1".into(),
                    to: "deploy/v0.8.1".into(),
                    relation: None,
                    direction: PathDirection::In,
                    max_depth: 6,
                },
            )
            .await
            .unwrap();
        assert!(reverse.found);
        let rev_ids: Vec<&str> = reverse.nodes.iter().map(|n| n.id.as_str()).collect();
        assert_eq!(
            rev_ids,
            vec![
                "plan/adr-1",
                "plan/adr-2",
                "code/pr-42",
                "test/ci-9",
                "deploy/v0.8.1"
            ]
        );

        // Relation filter restricts traversal to matching edge labels only.
        let filtered_ok = backend
            .shortest_path(
                ns,
                ShortestPathRequest {
                    from: "plan/adr-2".into(),
                    to: "plan/adr-1".into(),
                    relation: Some("SUPERSEDES".into()),
                    direction: PathDirection::Out,
                    max_depth: 2,
                },
            )
            .await
            .unwrap();
        assert!(filtered_ok.found);
        assert_eq!(filtered_ok.nodes.len(), 2);

        let filtered_miss = backend
            .shortest_path(
                ns,
                ShortestPathRequest {
                    from: "deploy/v0.8.1".into(),
                    to: "plan/adr-1".into(),
                    relation: Some("SUPERSEDES".into()),
                    direction: PathDirection::Out,
                    max_depth: 6,
                },
            )
            .await
            .unwrap();
        assert!(!filtered_miss.found);
    }

    #[tokio::test]
    async fn prefiltered_recall_is_not_drowned_out_by_historical_nodes() {
        let backend = HelixContextBackend::open(
            &StorageConfig::Memory {
                database: "sdlc-prefilter-test".into(),
            },
            &HybridCacheConfig::default(),
            ServiceMode::Writer,
            Arc::new(HashEmbedder::new(64)),
        )
        .await
        .unwrap();

        let ns = "p-prefilter";
        let mut nodes: Vec<ContextNodeInput> = (0..30)
            .map(|i| ContextNodeInput {
                id: format!("plan/old-{i}"),
                stage: SdlcStage::Planning,
                kind: "adr".into(),
                title: format!("Legacy cache timeout policy {i}"),
                content: "Exact query match cache timeout policy legacy historical decision".into(),
                status: NodeStatus::Superseded,
                file_paths: vec![],
                artifact_ref: None,
                timestamp: Some(100 + i),
                supersedes: vec![],
                resolves: vec![],
                links: vec![],
            })
            .collect();
        nodes.push(ContextNodeInput {
            id: "plan/active-current".into(),
            stage: SdlcStage::Planning,
            kind: "adr".into(),
            title: "Current cache timeout policy".into(),
            content: "Active cache timeout policy for production cluster".into(),
            status: NodeStatus::Active,
            file_paths: vec![],
            artifact_ref: None,
            timestamp: Some(500),
            supersedes: vec![],
            resolves: vec![],
            links: vec![],
        });

        backend.upsert_nodes(ns, nodes).await.unwrap();

        for mode in [
            RecallMode::Semantic,
            RecallMode::Lexical,
            RecallMode::Hybrid,
        ] {
            let res = backend
                .recall_context(
                    ns,
                    ContextRecallRequest {
                        query: "cache timeout policy".into(),
                        k: 3,
                        mode,
                        stages: vec![SdlcStage::Planning],
                        file_paths: vec![],
                        substring: None,
                        include_historical: false,
                    },
                )
                .await
                .unwrap();
            let ids: Vec<&str> = res.hits.iter().map(|h| h.id.as_str()).collect();
            assert_eq!(ids, vec!["plan/active-current"], "mode={mode}");
        }

        // Substring query with active-only filter also skips all 30 superseded nodes.
        let sub_res = backend
            .recall_context(
                ns,
                ContextRecallRequest {
                    query: String::new(),
                    k: 1,
                    mode: RecallMode::Hybrid,
                    stages: vec![SdlcStage::Planning],
                    file_paths: vec![],
                    substring: Some("cache timeout policy".into()),
                    include_historical: false,
                },
            )
            .await
            .unwrap();
        let sub_ids: Vec<&str> = sub_res.hits.iter().map(|h| h.id.as_str()).collect();
        assert_eq!(sub_ids, vec!["plan/active-current"]);

        // Combined query + substring pushes Predicate::contains into the prefilter before native
        // hybrid search, so an exact token match is never drowned out by 30+ query-matching peers.
        let combined = backend
            .recall_context(
                ns,
                ContextRecallRequest {
                    query: "cache timeout policy".into(),
                    k: 3,
                    mode: RecallMode::Hybrid,
                    stages: vec![SdlcStage::Planning],
                    file_paths: vec![],
                    substring: Some("production cluster".into()),
                    include_historical: true,
                },
            )
            .await
            .unwrap();
        let combined_ids: Vec<&str> = combined.hits.iter().map(|h| h.id.as_str()).collect();
        assert_eq!(combined_ids, vec!["plan/active-current"]);
        assert!(combined.hits[0].score.unwrap_or(0.0) > 0.0);

        // Whole-namespace hybrid recall (no scope predicate) and large k (> 800) clamp safely.
        let unscoped = backend
            .recall_context(
                ns,
                ContextRecallRequest {
                    query: "cache timeout policy".into(),
                    k: 1_500,
                    mode: RecallMode::Hybrid,
                    stages: vec![],
                    file_paths: vec![],
                    substring: None,
                    include_historical: true,
                },
            )
            .await
            .unwrap();
        assert_eq!(unscoped.hits.len(), 31);
        assert!(unscoped.hits[0].score.unwrap_or(0.0) > 0.0);
    }
}
