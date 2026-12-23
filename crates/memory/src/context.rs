// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Unified SDLC context graph types (planning, coding, security, testing, deployment).
//!
//! Each node carries an explicit lifecycle [`NodeStatus`] (`active`, `superseded`, `resolved`),
//! typed provenance edges ([`ContextLinkInput`]), optional file paths and S3 artifact references,
//! and supports active-only scoped recall plus cross-stage lineage traversal.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::{RecallMode, Result};

/// SDLC workflow stage a context node belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SdlcStage {
    Planning,
    Coding,
    Security,
    Testing,
    Deployment,
}

impl SdlcStage {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Planning => "planning",
            Self::Coding => "coding",
            Self::Security => "security",
            Self::Testing => "testing",
            Self::Deployment => "deployment",
        }
    }
}

impl std::str::FromStr for SdlcStage {
    type Err = String;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        match s {
            "planning" => Ok(Self::Planning),
            "coding" => Ok(Self::Coding),
            "security" => Ok(Self::Security),
            "testing" => Ok(Self::Testing),
            "deployment" => Ok(Self::Deployment),
            other => Err(format!(
                "unknown SDLC stage `{other}` (planning, coding, security, testing, deployment)"
            )),
        }
    }
}

/// Lifecycle state of an SDLC context node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeStatus {
    #[default]
    Active,
    Superseded,
    Resolved,
}

impl NodeStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Superseded => "superseded",
            Self::Resolved => "resolved",
        }
    }
}

impl std::str::FromStr for NodeStatus {
    type Err = String;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        match s {
            "active" => Ok(Self::Active),
            "superseded" => Ok(Self::Superseded),
            "resolved" => Ok(Self::Resolved),
            other => Err(format!(
                "unknown node status `{other}` (active, superseded, resolved)"
            )),
        }
    }
}

/// A typed directed edge from the ingested node to another node in the same namespace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextLinkInput {
    /// Edge label, e.g. `IMPLEMENTS`, `MODIFIES`, `VERIFIES`, `FOUND_IN`, `RESOLVED_BY`,
    /// `DEPLOYED_IN`, `CAUSED_BY`, `BLOCKS`.
    pub relation: String,
    /// Target [`ContextNodeInput::id`] in the same namespace.
    pub target_id: String,
}

/// One SDLC context node to store (or update) in the unified context graph.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ContextNodeInput {
    /// Caller-chosen unique ID within the namespace (e.g. `plan/adr-12`, `sec/cve-2026-1234`,
    /// `test/run-42/auth`, `deploy/v0.6.0`).
    pub id: String,
    pub stage: SdlcStage,
    /// Sub-kind within the stage (e.g. `adr`, `spec`, `pr`, `commit`, `cve`, `flake`, `release`).
    pub kind: String,
    pub title: String,
    pub content: String,
    #[serde(default)]
    pub status: NodeStatus,
    /// Workspace-relative file paths this node touches or applies to.
    #[serde(default)]
    pub file_paths: Vec<String>,
    /// Optional S3/ObjectStore key for large raw artifacts (SARIF report, full CI log, SBOM).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact_ref: Option<String>,
    /// Unix epoch seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<i64>,
    /// Existing node IDs in the same namespace that this node supersedes. They are marked
    /// [`NodeStatus::Superseded`] and linked with `SUPERSEDES` edges transactionally.
    #[serde(default)]
    pub supersedes: Vec<String>,
    /// Existing node IDs in the same namespace that this node resolves (e.g. a commit resolving a
    /// `SecurityFinding` or `TestOutcome`). Marked [`NodeStatus::Resolved`] and linked with
    /// `RESOLVED_BY` edges.
    #[serde(default)]
    pub resolves: Vec<String>,
    /// Additional typed provenance edges to existing nodes in the same namespace.
    #[serde(default)]
    pub links: Vec<ContextLinkInput>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpsertContextNodesRequest {
    pub nodes: Vec<ContextNodeInput>,
}

/// Scoped recall query over the SDLC context graph.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextRecallRequest {
    pub query: String,
    #[serde(default = "default_k")]
    pub k: usize,
    #[serde(default)]
    pub mode: RecallMode,
    /// Restrict results to these SDLC stages (empty = all stages).
    #[serde(default)]
    pub stages: Vec<SdlcStage>,
    /// Restrict results to nodes touching at least one of these file paths (empty = all files).
    #[serde(default)]
    pub file_paths: Vec<String>,
    /// Optional exact substring filter (backed by HelixDB `v3.10.1` substring index) for error
    /// codes, CVEs, commit SHAs, or symbol names.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub substring: Option<String>,
    /// When false (default), only [`NodeStatus::Active`] nodes are returned so stale/superseded
    /// context is excluded before reaching the agent.
    #[serde(default)]
    pub include_historical: bool,
}

fn default_k() -> usize {
    5
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ContextHit {
    pub id: String,
    pub stage: SdlcStage,
    pub kind: String,
    pub title: String,
    pub content: String,
    pub status: NodeStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub score: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<i64>,
    #[serde(default)]
    pub file_paths: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact_ref: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ContextRecallResponse {
    pub hits: Vec<ContextHit>,
}

/// Default traversal depth for [`ContextGraphStore::lineage`] (immediate 1-hop edges only).
pub const DEFAULT_LINEAGE_DEPTH: usize = 1;
/// Hard upper bound on multi-hop lineage depth.
pub const MAX_LINEAGE_DEPTH: usize = 8;
/// Default cap on deduplicated multi-hop reachable nodes per direction.
pub const DEFAULT_LINEAGE_LIMIT: usize = 64;
/// Hard upper bound on deduplicated multi-hop reachable nodes per direction.
pub const MAX_LINEAGE_LIMIT: usize = 200;
/// Default maximum hop count for [`ShortestPathRequest`].
pub const DEFAULT_PATH_MAX_DEPTH: usize = 6;
/// Hard upper bound on shortest-path hop depth.
pub const MAX_PATH_DEPTH: usize = 16;

/// Options controlling multi-hop lineage expansion in [`ContextGraphStore::lineage`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LineageOptions {
    /// Maximum hop depth (`1..=8`). `1` returns immediate labeled edges only; values `> 1` also
    /// populate `outgoing_reachable` and `incoming_reachable` via streamed `repeat`.
    #[serde(default = "default_lineage_depth")]
    pub max_depth: usize,
    /// Maximum deduplicated reachable nodes returned per direction when `max_depth > 1`.
    #[serde(default = "default_lineage_limit")]
    pub limit: usize,
}

impl Default for LineageOptions {
    fn default() -> Self {
        Self {
            max_depth: DEFAULT_LINEAGE_DEPTH,
            limit: DEFAULT_LINEAGE_LIMIT,
        }
    }
}

fn default_lineage_depth() -> usize {
    DEFAULT_LINEAGE_DEPTH
}

fn default_lineage_limit() -> usize {
    DEFAULT_LINEAGE_LIMIT
}

/// Edge traversal direction for [`ShortestPathRequest`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PathDirection {
    #[default]
    Out,
    In,
    Both,
}

/// Request to find an unweighted shortest path between two SDLC context nodes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShortestPathRequest {
    pub from: String,
    pub to: String,
    /// Optional edge relation label filter (e.g. `SUPERSEDES`, `RESOLVED_BY`, `IMPLEMENTS`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relation: Option<String>,
    /// Edge traversal direction (`out`, `in`, or `both`; defaults to `out`).
    #[serde(default)]
    pub direction: PathDirection,
    /// Maximum path length in hops (`1..=16`; defaults to `6`).
    #[serde(default = "default_path_max_depth")]
    pub max_depth: usize,
}

fn default_path_max_depth() -> usize {
    DEFAULT_PATH_MAX_DEPTH
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ShortestPathResponse {
    /// True when a path was found between `from` and `to` within `max_depth` hops.
    pub found: bool,
    /// Ordered context nodes from `from` to `to` (inclusive); empty when `found` is false.
    pub nodes: Vec<ContextHit>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LineageEdge {
    pub relation: String,
    pub node: ContextHit,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LineageResponse {
    pub node: ContextHit,
    pub outgoing: Vec<LineageEdge>,
    pub incoming: Vec<LineageEdge>,
    /// Deduplicated outgoing nodes reachable within `1..=max_depth` hops when `max_depth > 1`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub outgoing_reachable: Vec<ContextHit>,
    /// Deduplicated incoming nodes reachable within `1..=max_depth` hops when `max_depth > 1`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub incoming_reachable: Vec<ContextHit>,
}

/// Graph-native SDLC context operations implemented by `valerie-context` and its remote client.
#[async_trait]
pub trait ContextGraphStore: Send + Sync {
    async fn upsert_nodes(&self, namespace: &str, nodes: Vec<ContextNodeInput>) -> Result<()>;
    async fn recall_context(
        &self,
        namespace: &str,
        request: ContextRecallRequest,
    ) -> Result<ContextRecallResponse>;
    async fn lineage(
        &self,
        namespace: &str,
        node_id: &str,
        options: LineageOptions,
    ) -> Result<Option<LineageResponse>>;
    async fn shortest_path(
        &self,
        namespace: &str,
        request: ShortestPathRequest,
    ) -> Result<ShortestPathResponse>;
}
