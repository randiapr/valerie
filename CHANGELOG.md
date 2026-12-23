# Changelog

All notable changes to valerie are documented in this file. Every crate shares one version, `version`
under `[workspace.package]` in `Cargo.toml`. A pull request that changes what valerie ships bumps it
and adds its section here (the Changelog check). Pushes to `main` draft the next `vX.Y.Z` release
(`.github/workflows/draft-release.yaml`), and publishing that draft builds and attaches the release
images and CLI archives (`.github/workflows/publish.yaml`).

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and valerie adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html)
(pre-1.0: MINOR bumps may include breaking changes).

## [0.8.1] - 2026-12-23

### Added

- **Multi-hop SDLC context lineage & shortest-path queries** (`valerie-memory`, `valerie-context`,
  `valerie-backend`):
  - Extended `GET /v1/namespaces/{ns}/context/lineage` and `GET /api/sessions/{id}/context/lineage`
    with optional `depth` (`1..=8`, default `1`) and `limit` (`1..=200`, default `64`) query
    parameters, populating `outgoing_reachable` / `incoming_reachable` via HelixDB `v3.10.1`
    streamed `repeat(...).dedup().limit(...)` in the same single-lookup read batch.
  - Added `POST /v1/namespaces/{ns}/context/path` and `POST /api/sessions/{id}/context/path`
    (`ShortestPathRequest` / `ShortestPathResponse` with `from`, `to`, optional `relation`,
    `direction`, and `max_depth`) backed by HelixDB `v3.10.1` bidirectional BFS
    `shortest_path_with` and `$id` point-read hydration.

### Changed

- `valerie-context`:
  - Upgraded embedded `helix-db` and `db` (`helix-db-engine`) from `v3.10.0` to `v3.10.1` (Docker
    `v0.0.23`: native hybrid search, index-served filters/range merges/`$id` point reads, streamed
    repeats, and bidirectional `shortest_path`; storage-compatible with `v3.10.0`).
  - Replaced dual vector + BM25 queries and client-side RRF (`fuse_rrf` / `fuse_context_rrf`) with
    single-snapshot native HelixDB `hybrid_search_nodes` and prefiltered `.hybrid_search(...)`
    (with `RrfK::DEFAULT = 60`, native `$rrf_score`, and strict `arm_k <= 800` / `limit <= arm_k * 2`
    bound clamping).
  - Pushed `Predicate::contains("search_text", sub)` directly into the SDLC prefilter traversal for
    all recall modes so combined `query + substring` recall executes in one query without drowning
    out exact matches.
  - Refactored `lineage` to bind `ns_node_id` once via `NodeRef::var("root")`, cutting unique-index
    lookups per lineage call from 3 to 1.

## [0.8.0] - 2026-12-17

### Added

- **Dashboard-governed LLM models by Core SDLC Role** (`valerie-types`, `valerie-backend`,
  `valerie-dashboard`):
  - Added `SdlcRole` (`architect`, `developer`, `reviewer`, `security`, `qa`, `devops`) and
    `SdlcRoleModels` in `valerie-types`, persisted on user accounts and `<warehouse>/settings/llm.json`
    with backwards-compatible serde defaults.
  - Added Core SDLC Role management to `valerie-backend users add --sdlc-role <role>` /
    `users set-sdlc-role`, `/api/users`, `/api/me`, and the dashboard **Users** page.
  - Added per-role model governance (`role_models`, validated against `allowed_models`) to
    `Gateway`, `/api/settings/llm`, `/api/llm/status`, and the dashboard **LLM Provider** page.
- **`valerie-cli` full-screen `ratatui` TUI & developer UX improvements**:
  - Replaced `rustyline` with a `ratatui` + `crossterm` TUI (`cli/src/tui/`) featuring a live
    Markdown transcript (`pulldown-cmark`), paired tool-call/result cards, unified `edit_file`
    diffs (`similar`), responsive background streaming with PgUp/PgDn and mouse scrolling,
    multi-line composer (`Shift+Enter`/`Alt+Enter`), slash-command autocomplete popup, masked
    `/token` secret input, `/verbose`, `/clear`/`/new`, `/edit` (`$VISUAL`/`$EDITOR`), `/mouse`,
    wide-cell cleanup (`WideCellCleanupBackend`), OSC 2 window titles & OSC 9;4 progress
    indicators (`osc.rs`), and Linux `IUTF8` backspace-erase guard (`utf8_erase.rs`).
  - Added atomic `0600`/`0700` file writes with parent-directory `fsync` (`fs.rs`), persistent
    bounded JSON-lines prompt history, and secret scrubbing across errors, logs, and upload
    warnings (`redact.rs`).
  - Added `valerie completions <shell>` (`clap_complete`), `valerie config show|get|set`,
    `valerie trust list|revoke`, structured `valerie doctor [--json] [--local]`, and `--json`
    output for `runs list`, `runs show`, and `usage`.
  - Added `Last-Event-ID` SSE reconnection (up to 3 retries) and a 45-second stall watchdog to
    `valerie runs follow`.

### Changed

- **Breaking (CLI model governance)**: `valerie-cli` can no longer select or override the LLM model
  or Core SDLC Role (`--model`/`-m`, `/model`, `/role`, and `valerie config set model` are removed
  or rejected). `POST /api/sessions` now rejects any client-supplied `model` with `400 Bad Request`,
  resolves the authenticated user's `sdlc_role` to its governed model server-side, and returns
  `{ run_id, model, sdlc_role, memory }`; `/llm/sessions/{id}/anthropic/...` and `/google/...`
  reject requests whose model does not match the session's governed model.

## [0.7.4] - 2026-12-17

### Changed

- Bumped the pinned Apache-2.0 `rtk` (`--no-default-features`) release from `v1.3.0` to `v1.4.0`
  (`53db0fe8254ac6589b4c7f8ff8e4d00b880a3a56`) across `justfile`, `crates/backend/Dockerfile`,
  `crates/runner/Dockerfile`, `NOTICE`, and `README.md`, and extended
  `rtk_pin_is_the_same_everywhere` to guard both Dockerfiles and `README.md` against pin drift.
- `valerie-core`:
  - Set `RTK_TELEMETRY_DISABLED=1` on every `Rtk` subprocess invocation (`rtk.rs`), scrubbed shell
    command (`exec.rs`), and the `valerie-backend` / `valerie-runner` container images so
    server-side `rtk` calls never emit telemetry pings or consent prompts.
  - Added `v1.4.0`-gated live `rtk rewrite` checks covering diff-bearing `jj log -p` passthrough
    and `npx jest run` rewriting.
- `valerie-compression`:
  - Extended `head-tail` signal matching in `engine/render.rs` with `critical`, `severe`, `emerg`,
    and `timeout` so high-severity log lines in the middle of large outputs survive elision.
- `valerie-backend`:
  - Recorded microsecond compression pipeline timing (`elapsed_us`) via structured `tracing::debug!`
    in `Gateway::compress` without changing Iceberg schemas or prompt-cache stability.

## [0.7.3] - 2026-12-10

### Changed

- `valerie-context`:
  - Upgraded embedded `helix-db` and `db` (`helix-db-engine`) from `v3.9.0` to `v3.10.0` (SlateDB
    `v0.18.1`, hybrid post-quantum `rustls`, batched pull-filter/expansion reads, 1M ID leases, and
    per-root write-batch planning).
  - Switched `HelixContextBackend` to hold `Arc<HelixDB>` directly with explicit
    `QueryTelemetry::Disabled`, typed `IndexDdlReceipt`/`IndexOperationStatus` lifecycle handling,
    and bounded exponential-backoff retry on transient `index_backpressure` errors.
  - Replaced reactive string-matched fencing detection with zero-I/O SlateDB `StorageState` checks
    on `/healthz` (stays `200` while `fenced` to prevent supervisor restart-fencing loops; `503` on
    `failed`/`closed`) and `/readyz` (`200` only when `open` and index authorities are ready), added
    clean `backend.close()` on graceful shutdown, and exposed writer-only `POST /v1/flush`
    (`flush_writer_memtable`) for clean writer handoff.
  - Refined the SDLC context graph (`crates/context/src/sdlc.rs`) with unique equality edge indexes
    (`SUPERSEDES`, `RESOLVED_BY` on `ns_edge_key`), batched lookup-guarded `upsert_nodes` and
    idempotent edge writes, exact traversal-scoped prefiltered vector/BM25/substring recall, and
    single-roundtrip `lineage` traversal via row bindings.

## [0.7.2] - 2026-12-09

### Changed

- Removed 12 stale `memvid-core` advisory ignores from `.cargo/audit.toml`, retaining only
  `RUSTSEC-2026-0194` and `RUSTSEC-2026-0195` with an updated rationale for `quick-xml 0.38.4`
  (transitively pulled by `object_store 0.12.5` via HelixDB's `slatedb`).
- Updated yanked `pin-project-lite` from `0.2.18` to `0.2.19` in `Cargo.lock`.

## [0.7.1] - 2026-12-09

### Changed

- Refactored all workspace `Cargo.toml` manifests to move shared libraries (`axum`, `base64`,
  `getrandom`, `libc`, `regex`, `reqwest`, `sha2`, `subtle`, `tempfile`, and `tower-http`) into
  `[workspace.dependencies]`, sorted dependencies consistently, and removed unused direct
  dependencies (`uuid` in `valerie-backend`, `thiserror` in `valerie-context`, `send_wrapper` in
  `valerie-dashboard`, and `tempfile` in `valerie-memory`).
- Unified `sha2` to `0.11.3` across the workspace (updating hex digest formatting and buffered file
  hashing in `valerie-bench` and `valerie-memory`), bumped `rust-version` to `1.100.1`, and updated
  `getrandom`, `jiff`, `serde`, and `serde_json`.

## [0.7.0] - 2026-12-06

### Added

- `valerie-types`:
  - Admin-only `Permission::LlmManage` (`llm:manage`) capability granted exclusively to `Role::Admin`.
  - Shared LLM provider settings DTOs (`LlmKeySource`, `LlmStoredKeyState`, `LlmProviderSettings`,
    `LlmSettingsResponse`, `ApiKeyUpdate`, `UpdateLlmSettingsRequest`) and Google upstream status
    fields on `LlmStatus`.
- `valerie-backend`:
  - Persistent model gateway settings store (`<warehouse>/settings/llm.json` on S3/RustFS, or in
    memory with `catalog = "memory"`) with AES-256-GCM encryption (`VALERIE_LLM_MASTER_KEY`),
    zeroized key material, non-secret `kid` fingerprints, zero-downtime key rotation
    (`VALERIE_LLM_MASTER_KEY_PREVIOUS`), and safe degraded-mode boot when a master key is missing
    or mismatched.
  - Admin-only dashboard HTTP endpoints (`GET/PUT /api/llm/settings`, `POST /api/llm/settings/reencrypt`)
    with immediate live hot-reload into `Gateway` and `ANTHROPIC_API_KEY`/`GEMINI_API_KEY` env fallbacks.
  - Operator CLI commands `valerie-backend llm status|rotate-key|reset-keys` for auditing,
    rotating, and break-glass recovery of encrypted provider API keys.
- `valerie-dashboard`:
  - New admin-only **LLM Provider** sidebar menu and `/llm-providers` screen to configure Anthropic
    and Google Gemini upstreams, write-only encrypted API keys, allowed model patterns, max tokens
    cap, session idle timeout, connectivity checks, key rotation, and missing/lost key recovery.

### Removed

- **Breaking**: Removed the static `[llm]` section from `valerie-backend`'s TOML `Config`
  (`config/valerie.example.toml`, `deploy/valerie.docker.toml`); model gateway configuration is now
  managed dynamically via the admin **LLM Provider** dashboard menu.

## [0.6.0] - 2026-12-03

### Added

- `valerie-memory`:
  - Provider-agnostic `Embedder` trait plus in-process `Qwen3OnnxEmbedder` (`qwen3` feature: pinned
    INT8 ONNX `Qwen3-Embedding-0.6B` with SHA-256 verification, last-token EOS pooling, Matryoshka
    dimension truncation, L2 normalization, and bounded CPU batching/token caps).
  - Unified SDLC context graph DTOs & `ContextGraphStore` trait (`context` module: planning, coding,
    security, testing, deployment stages, `SUPERSEDES`/`RESOLVED_BY` lifecycle transitions, exact
    substring filtering, and lineage traversal).
  - Thin HTTP `RemoteMemoryBackend` client (`remote` feature) and shared `wire` DTOs supporting
    separate writer and read-only replica URLs.
- `valerie-context` (`crates/context`):
  - Dedicated memory & unified SDLC context service decoupling storage/indexing from
    `valerie-backend`, running embedded HelixDB `v3.9.0` (`memory`, `disk`, or S3/RustFS with
    bounded local NVMe hybrid caches, strong search consistency, tenant-partitioned cosine HNSW +
    Tantivy BM25 RRF, `v3.9.0` substring indexes, and writer-fencing detection) alongside in-process
    `Qwen3-Embedding-0.6B`.
  - Replaces HelixDB's `helix-metrics` with a local Apache-2.0 no-op stub
    (`crates/context/helix-metrics-noop`, with a `TODO` to evaluate a permissive observability
    alternative) to keep the workspace strictly Apache-2.0/permissive.
  - Supports `--mode writer` (single writer) and `--mode reader` (horizontal read-only replicas),
    internal bearer-token auth (`VALERIE_CONTEXT_TOKEN`), Docker image (`crates/context/Dockerfile`),
    and sample configs (`config/context.example.toml`, `deploy/context.docker.toml`).
- `valerie-runner` (`crates/runner`):
  - Ephemeral compute worker decoupling server-side agent execution (`git clone`, shell/test runs,
    NDJSON event streaming, workspace cleanup on completion) from `valerie-backend`.
- `valerie-backend`:
  - `[memory]` now supports `backend = "context" | "keyword"` plus `context_url`,
    `context_read_url`, and `VALERIE_CONTEXT_*` environment overrides, plus session-scoped SDLC
    context endpoints (`/api/sessions/{id}/context/{nodes,recall,lineage}`). Legacy `[memory] dir`
    and `commit_interval_secs` keys still load with a startup warning.
  - `[agent] runner_url` / `VALERIE_RUNNER_URL` delegates server-side runs to `valerie-runner` via
    `RemoteExecutor` with zero local workspaces on the backend.
- `valerie-bench`: defaults to `--memory context` (`--context-url` / `--context-token`), plus
  `--memory keyword` for offline local checks.
- `deploy/docker-compose.yml`, `.github/workflows/publish.yaml`, and `justfile`: added `context`
  and `runner` services and multi-arch GHCR images, `valerie-helix` RustFS bucket initialization,
  `just native-context`, `just native-runner`, `just docker-context-up`, and `just test-qwen3`.

### Removed

- Removed `memvid-core`, the `randiapr/memvid` `[patch.crates-io]` fork, `crates/memory/src/memvid.rs`,
  `MemoryBackendKind::Memvid`, and `just test-memvid`. `valerie-backend` and `valerie-bench` no
  longer link ONNX Runtime (`ort`) or keep local `.mv2` files.

## [0.5.0] - 2026-12-01

### Added

- `valerie-types`: `Role::ALL`, `Organization` + `slugify_organization`, first-run setup DTOs
  (`AuthSetupStatus`, `InitAdminRequest`), backwards-compatible `organization` field on
  `DashboardLoginResponse` and `Me`, and user management DTOs (`UserSummary`, `CreateUserRequest`,
  `UpdateUserRequest`, `ResetUserPasswordRequest`, `RevokeTokensResponse`).
- `valerie-backend`:
  - Organization metadata persistence (`<warehouse>/auth/organization.json`) and idempotent startup
    bootstrapping via `VALERIE_ORG_NAME`/`VALERIE_ORG_SLUG` and
    `VALERIE_ADMIN_EMAIL`/`VALERIE_ADMIN_PASSWORD`/`VALERIE_ADMIN_NAME` (wired into `.env.example`
    and `deploy/docker-compose.yml`), plus `valerie-backend users init-admin` (with optional
    `--org-name`/`--org-slug`).
  - First-run organization & admin setup endpoints (`GET/POST /api/auth/setup`) when no
    `VALERIE_API_TOKEN` and no accounts exist yet, protected by an atomic S3/memory initialization
    sentinel and turning authentication on immediately.
  - Admin-only (`users:manage`) dashboard user management API: `GET/POST /api/users`,
    `PATCH /api/users/{email}` (with self-disable/self-demote guards, last-active-admin
    protection, and `x-csrf-token` session refresh on self-edit),
    `POST /api/users/{email}/reset-password`, and `POST /api/users/{email}/tokens/revoke`.
- `valerie-dashboard`:
  - Dedicated `/setup` page (`src/features/setup/` MVVM module) with a two-step daisyUI 5 wizard
    for configuring the organization (name + auto-derived/editable slug) and creating the initial
    administrator account, plus automatic `/setup` ↔ `/login` routing and organization branding in
    the sidebar and login header.
  - Brand logo (`assets/logo.png`) and favicon (`assets/favicon.png`, `assets/favicon.ico`) across
    the collapsible desktop sidebar rail, mobile header, `/login`, and `/setup` pages, with
    persisted sidebar collapse preference and icon tooltips.
  - RBAC-gated **Users** sidebar menu item and `/users` management screen (`src/features/users/`
    MVVM module) with account stats, live filtering, add/edit/reset-password dialogs, token
    revocation, and enable/disable controls.

## [0.4.0] - 2026-12-01

### Added

- `valerie-core`: `RecallOptions` and `Rtk::recall_with`, plus optional `full`, `from`, `lines`,
  and `grep` parameters on the `recall` tool matching `rtk recall` in `rtk` v1.3.0 (passing `--`
  before the hash and preserving truncation/empty-match notes).

### Changed

- Bumped the pinned Apache-2.0 `rtk` edition (`--no-default-features`) for server-side runs in
  `justfile`, `crates/backend/Dockerfile`, `NOTICE`, and `README.md` from `v1.2.1` to `v1.3.0`
  (adding infrastructure filters for Terraform, OpenTofu, Nix, and Ansible plus upstream git,
  cargo, gain, and permission fixes).
- `valerie-compression`:
  - Preserved leading `ShellHeader` prefixes (`exit_code: …\n---\n`) during classification and
    rendering and classified pretty-printed JSON as `Shape::Json` so JSON outputs from `shell`
    render as structured JSON skeletons instead of bare bracket outlines or char windows.
  - Expanded `head-tail` error retention (20-line tail, `[stderr]`/`timed out`/`assert`/`abort`/
    `cannot find` signals, and 1 trailing context line after middle signal matches).
  - Sharpened multi-word `retrieve` narrowing to match lines containing all query terms first
    before falling back to any-term matching.
- `valerie-types`: updated doc comments on `FinishSessionResponse::rtk` and
  `LlmStatus::compressed` to describe the built-in gateway compression engine.

### Fixed

- `valerie-compression`:
  - Kept the last non-blank visible redraw in `normalize::clean` so trailing `\r` or clear-line
    escape sequences (`\r\x1b[K`) no longer wipe completed progress lines.
  - Deduplicated identical `BlockId`s within a single `Compressor::rewrite` call so duplicate
    tool outputs in one request store once and never create duplicate `compressed_blocks` rows.
- `valerie-core`: passed `--` to `rtk rewrite` and scrubbed `RTK_REWRITE_HOST` (matching `rtk`
  v1.3.0's delegate contract) so commands starting with `-` (such as `--help`) are not parsed as
  `rtk rewrite` flags and treated as rewrites.
- `valerie-core`: resolved `rtk` on `PATH` using `std::env::consts::EXE_SUFFIX` so binary
  detection works on Windows as well as Unix.

## [0.3.1] - 2026-12-01

### Changed

- Replaced `chrono` across the workspace (`valerie-types`, `valerie-storage`, `valerie-compression`,
  `valerie-backend`, `valerie-cli`, `valerie-dashboard`, and `valerie-bench`) with `jiff` 1.0,
  removing the unused dependency from `valerie-core` and keeping RFC 3339 UTC JSON serialization
  and microsecond Iceberg timestamp storage unchanged.

## [0.3.0] - 2026-11-30

### Added

- `valerie-types`: hierarchical RBAC `Role` (`admin > head > lead > member`), `Permission`
  (`runs:read`, `runs:create`, `runs:cancel`, `usage:read`, `users:manage`), `UserProfile` with
  ASCII-safe `x-csrf-token` header JSON codec, `DashboardLoginRequest`/`DashboardLoginResponse`,
  and backwards-compatible `role`/`permissions` fields on `Me`.
- `valerie-backend`:
  - Per-account RBAC roles in `AuthStore` (legacy accounts default to `member`), configurable via
    `valerie-backend users add --role` and `valerie-backend users set-role`.
  - Memory-based `tower-sessions` (`MemoryStore`) backing `POST /api/auth/login`,
    `POST /api/auth/logout`, and `GET /api/me` with `x-csrf-token` JSON profile headers.
  - Server-side RBAC enforcement across `/api/runs*` and `/api/usage`, plus
    `require_dashboard_session` restricting dashboard `/api/*` endpoints (`/api/runs*`,
    `/api/usage`, `/api/auth/logout`) to active dashboard sessions (`valerie.sid` cookie +
    matching `x-csrf-token` header, or `?csrf=` on SSE `/events`) while keeping CLI routes
    (`/api/sessions/*`, `/api/me`, `/api/llm/status`, `/llm/*`) Bearer-authenticated.
- `valerie-dashboard`:
  - Dedicated `/login` page supporting both account (email + password) and API token sign-in.
  - Responsive daisyUI 5 drawer sidebar (`AppShell`) replacing the top navbar, with
    RBAC-filtered navigation, user profile + role badge, route permission guards (`AccessDenied`),
    and sign-out.
  - Native-host unit test suite (`cargo test -p valerie-dashboard`) covering model helpers,
    formatters, auth/RBAC, runs, live SSE run detail, and usage ViewModels.

### Changed

- `valerie-dashboard`: refactored to a feature-first MVVM architecture (`src/features/{auth,runs,run,usage}/`
  plus shared `src/model/` and `src/ui/`), with stale-response request guards (`RequestGate`),
  double-submit guards, immediate `EventSource` shutdown on unmount/reconnect, and mandatory
  `/login` redirect (anonymous auto-login disabled).

## [0.2.0] - 2026-11-30

### Added

- `valerie` CLI: interactive slash-command autocomplete at both the `setup>` and `>` prompts.
  Typing `/` opens a live filterable menu below the prompt (`Up`/`Down` or `Shift-Tab` to select,
  `Tab`/`Right`/`Enter` to accept, `Esc` to dismiss), completes `/model <id>` against known
  gateway models, and shows inline usage hints for `/backend` and `/token`.
- `valerie-core`: `pricing::known_models()` exposing the gateway's known first-party model IDs
  from a unified pricing table.
- `valerie-storage`: `ObjectStore::open_dir` is now public so subsystems can store objects under
  `<warehouse>/<dir>/`.

### Changed

- `valerie-backend` (breaking): built-in accounts, CLI tokens and single-use PKCE login codes now
  live on S3/RustFS under `<warehouse>/auth/` (or in memory when `[storage] catalog = "memory"`),
  using `If-None-Match: *` for unique emails and `If-Match` compare-and-swap for updates and
  single-use code redemption. `rusqlite` and all SQLite usage have been removed. Older configs
  with `[auth] db = ...` still load with a warning, but existing `auth.db` files are no longer
  used (accounts must be recreated on RustFS), and `valerie-backend users`/`tokens` require
  `catalog = "s3"`.

### Fixed

- `valerie-backend`: update live run token and cost totals in `RunSink::emit` in lockstep with
  publishing events to the hub, so live readers never see a `Usage` event ahead of the run's
  summary totals.
- `valerie-storage`: treat empty `VALERIE_S3_ACCESS_KEY_ID` / `VALERIE_S3_SECRET_ACCESS_KEY`
  environment variables as missing instead of passing empty credentials to OpenDAL.

## [0.1.0] - 2026-11-27

### Added

- `valerie`, the CLI: an interactive agent session in a project folder (a trust prompt once per
  folder, browser sign-in, Ctrl-C cancels the running request). It runs on its own screen like vi
  and leaves a session summary in the shell. When it can't reach the backend, sign in or open the
  session, it stays up at a `setup>` prompt (`/backend`, `/token`, `/login`, `/model`, `/doctor`)
  and tries again instead of exiting. Model calls go through the backend, so the CLI holds
  no provider key.
- `valerie-backend`: the API, a model gateway for Anthropic (`claude-*`) and Gemini (`gemini-*`)
  that compresses tool output in every call (`valerie-compression`, with a `retrieve` tool for the
  originals), built-in accounts, server-side runs, per-project long-term memory (memvid), runs and
  sessions in Apache Iceberg tables (in memory or on RustFS), and the dashboard at `/`.
- `valerie-bench`: the LoCoMo long-term memory QA benchmark, scored exactly like the reference
  implementation.
- Release artifacts: the `valerie-backend` and `valerie-bench` images (linux/amd64, linux/arm64)
  and `valerie` CLI binaries for Linux x86_64, Windows x86_64 and macOS arm64.
