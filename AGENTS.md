# AGENTS.md

This file provides repository guidance for AI coding agents working in this codebase.

valerie is an agentic coding platform: a rig-based agent (`valerie-core`) that runs either in the user's terminal (`valerie`, an interactive session; there is no `valerie run`) or on the axum backend (server-side runs). The backend holds the provider keys (model gateway, which compresses tool output in every call with `valerie-compression`), the built-in accounts, per-project long-term memory (memvid) and every run and session (Apache Iceberg via `valerie-storage`). See `README.md` for the session flow, setup, the storage layout and security notes.

Licensed Apache-2.0 (`LICENSE`, `NOTICE`; workspace `license = "Apache-2.0"`). Never copy code from rtk's BUSL-1.1 engine or proxy, and never ship a default (engine) rtk build in the backend image.

## Commit messages and pull requests

Do NOT add AI/agent attribution trailers or generator footers to commit messages or pull requests, including:

- Any `Co-Authored-By:` line for an AI model or coding agent (Claude, Codex, Copilot, Cursor, Gemini, etc.)
- Any `Generated with …` / `🤖 Generated with …` footer
- Any line containing `noreply@anthropic.com` or similar AI bot/noreply addresses
- Unrelated mentions of `CLAUDE.md` or local agent tooling

These trailers are unwanted in this repo's history (and may be stripped by a local `commit-msg` hook). Omit them entirely; do not add them expecting a hook to clean up.

## Commands

Toolchain is pinned to Rust 1.100 (`rust-toolchain.toml`, includes the `wasm32-unknown-unknown` target). `rtk` must be on PATH for shell-output compaction in server-side runs (`just install-rtk`); tests that need it skip themselves when it's missing.

Tasks live in the `justfile` (`just` lists them). Recipes run from the repo root and load `.env` when it exists.

```sh
just check                    # fmt-check + clippy (host and wasm dashboard, -D warnings) + tests
just ci                       # every pull request check (check + deny, audit, license, changelog; RustFS when it is up), then a summary
just install-hooks            # pre-push hook that runs `just ci`
just test-linux               # tests on Linux in Docker like CI (`just ci` uses it off Linux when Docker is up)
just fmt
just test                     # cargo test --workspace
just test confines_paths      # filter across the workspace
just test -p valerie-backend --test api run_lifecycle_end_to_end   # -p drops --workspace
just test-rustfs              # ignored RustFS round trips (catalog, Iceberg, objects, conditional writes); needs `just docker-rustfs-up` or `just native-rustfs` + VALERIE_S3_* env
just test-memvid              # ignored memvid tests (memory crate + backend project memory); 134 MB model once
just native-<crate> [args]    # one crate on the host: backend/cli/bench run with args, dashboard is `trunk serve`, libraries run their tests
just native-rustfs            # RustFS without Docker (brew `rustfs` + `rc`), data in data/rustfs, foreground; same ports as `docker-rustfs-up`

just setup                    # .env + config/valerie.toml from the examples (never overwrites)
just backend                  # in-memory storage, :8787
just docker-backend-persist   # starts RustFS in Docker, then the backend (on the host) with config/valerie.toml
just install-rtk              # rtk (Apache-2.0 edition, pinned commit) for server-side runs
just users add you@example.com --name You    # an account for `valerie login` (also list/disable/reset-password)
just cli                      # `valerie` from source: interactive session in the repo root
just cli --model gemini-3.5-flash-lite       # any allowed claude-* / gemini-* model
just dashboard-build          # crates/dashboard/dist, served by the backend at /
just dashboard-serve          # trunk on :8788, proxies /api to :8787
just docker-rustfs-up | docker-rustfs-down | docker-rustfs-logs   # -up starts only storage; -down stops the whole stack
just docker-up                # everything in Docker: RustFS, backend + dashboard on :8787
just docker-users add you@example.com --name You   # accounts on the Docker backend

just locomo-data              # pinned LoCoMo locomo10.json -> data/locomo/, SHA-256 checked
just locomo --retrieval-only  # memvid recall@5 over dialogs, no LLM (~10 min, builds memory once)
just locomo --model anthropic/claude-haiku-5-5 --samples conv-26 --limit 10   # small paid run
VALERIE_LOCOMO_GOLDEN=<out.json> just test matches_python_reference   # scoring vs Python; see crates/bench/scripts/locomo_golden.py
```

`crates/dashboard`, `crates/memory` and `crates/bench` are not in `default-members`, so a plain `cargo build`/`cargo test` at the root skips them. Pass `--workspace` or `-p <crate>`. When both are given, cargo silently ignores `-p` in favour of `--workspace`.

## CI, versions and releases (`.github/`)

- **One version for everything**: `version` under `[workspace.package]` in `Cargo.toml` (every crate inherits it) and one root `CHANGELOG.md` (Keep a Changelog). A PR that changes anything shipped (`crates/` except `*.md`, `Cargo.toml`, `Cargo.lock`, `rust-toolchain.toml`) must bump that version and add a matching `## [X.Y.Z]` section; `.github/scripts/check-changelog.sh` (the Changelog workflow, `just changelog-check`) enforces it, and the `skip-changelog` label opts out.
- **Every `crates/**/*.rs` starts with the license header** (`// Copyright 2026 Randi Apriansyah` + `// SPDX-License-Identifier: Apache-2.0`, from `.licenserc.yaml`). Give new files the header (`just license-fix` adds it), or the License workflow fails.
- `ci.yaml` mirrors `just check` plus `just test-rustfs` (RustFS from `deploy/docker-compose.yml`) and the CLI's clippy on macOS and Windows. Jobs install the toolchain with `rustup toolchain install` (no name), so `rust-toolchain.toml` stays the only pin. Keep the CLI building on Windows: unix-only code goes behind `#[cfg(unix)]` with a fallback, as in `session.rs`, `screen.rs` and `login.rs`.
- `audit.yaml`: `cargo audit` (advisories; ignored advisories live in `.cargo/audit.toml`, each entry with a reason) and `cargo deny check licenses bans sources` (`deny.toml`: permissive licenses only, no wildcards, crates.io plus the memvid fork). Crates set `publish = false`, since cargo-deny treats path dependencies of publishable crates as wildcards. Remove the fork from `deny.toml` together with the `[patch.crates-io]` entry.
- `publish.yaml` runs on every push to `main` and publishes only when the tag `vX.Y.Z` for the workspace version doesn't exist yet: `valerie-backend` and `valerie-bench` images to GHCR (amd64 + arm64, each built natively, merged by digest), the CLI as release archives (x86_64 Linux and Windows, arm64 macOS), then the GitHub release with the version's `CHANGELOG.md` section. The release (and tag) comes last so a failed run can be rerun.

## Architecture

### Event flow (one run or session)

`valerie_core::Session` builds the rig agent (multi-turn, history in a rig memory store), maps rig's stream to `AgentEvent`s (`valerie-types`) and emits them to an `EventSink`; `run_agent` is one turn of it. Neither emits `Status` events: the caller owns status.

- **CLI session sink** (`cli/src/upload.rs` `Tee`): prints via `render::Printer` and queues the event for upload. What the user typed is emitted as `UserMessage` (without the `<memory>` block), and a turn that fails or is cancelled adds an `Error` event.
- **Backend run** (`runner/manager.rs`): `RunManager::create` appends a `Queued` `runs` row, registers an `ActiveRun` and spawns `drive`. `drive` waits on a semaphore (`max_concurrent_runs`), prepares `data/workspaces/<run_id>` (optional shallow `git clone`), then calls the `Executor`. The `RunSink` sends each event two ways:
  1. `Hub` (`runner/hub.rs`): assigns `seq`, appends to an in-memory log and broadcasts to live subscribers.
  2. An mpsc channel to the `persist` task, which batches events into `run_events`, `model_usage` and `rtk_savings`.

  Status changes go through `RunManager::transition`, which appends a new `runs` row and emits a `Status` event.
- **CLI session** (`valerie` in a project folder): the agent runs on the user's machine and the gateway (`gateway/mod.rs`) owns the session's lifecycle (open, heartbeat, resume after restart, finish, reap). It attaches each open session to `RunManager` (`attach_session`), so the CLI's uploads to `POST /api/sessions/{id}/events` go through the same hub, SSE stream and `run_events` as a server run's. The backend owns `Status` (published on open and on close) and `RtkSavings`, so uploads of those are refused. The session's persist task never writes `model_usage`/`rtk_savings`: the gateway records usage per model call, and `Usage` events only feed live totals. Uploads carry the CLI's event count (`first`) so retries don't duplicate, and tool output is clipped to 64 KiB. On close the gateway appends the status row, `close_session` publishes the final status and drains the persist task, then it flushes and calls `forget_session`. A resumed session's hub is rebuilt from its stored events, so seq numbers continue. Graceful shutdown calls `suspend_sessions` to keep uploaded events.
- After a run finishes, `drive` calls `store.flush()`. The run is removed from the active map only once the flush succeeds, so it stays readable from memory until Iceberg has it.

### Read path: memory first, then Iceberg

API handlers (`api/runs.rs`, `api/events.rs`) check `RunManager` (active runs) before `RunStore`. `list` merges both and dedups by `run_id`. The SSE endpoint replays from the hub, then streams live events until a terminal status. Each event's `id` is its `seq`, so clients resume with `Last-Event-ID`/`?after=`. The stream ends with an `end` event. When changing read behaviour, handle both the active and the stored branch.

### Storage invariants (`crates/storage/`, `crates/backend/src/storage/`)

- `valerie-storage` is the shared layer: `Storage { catalog, objects, writer }` built once per process (`Storage::open`, or `backend::storage::open_parts`, which also starts the backend's `IcebergStore`), plus `TableDef`, `bootstrap`, the `Row` trait and column builders, `TableWriter`, `Query` and `ObjectStore`. It knows no valerie domain types. Each consumer defines its own tables (`TableDef` + `Row`) and bootstraps them on the shared catalog: the backend's five in `backend/src/storage/schema.rs` (`IcebergStore::start`), `compressed_blocks` in `valerie-compression` (`Compressor::start`). In memory mode, every consumer must share the one `Storage`, or they won't see each other's data.
- The Iceberg catalog is `valerie_storage::catalog::ObjectCatalog`. There is no catalog database (the SQLite SQL catalog is gone; `catalog = "sql"` + `uri` still parse as `catalog = "s3"`, with a warning).
  - Its only state is objects: `<warehouse>/catalog/<ns>/.namespace` and `<warehouse>/catalog/<ns>/<table>.table` (`{"metadata_location"}`). New tables go to `<warehouse>/tables/<ns>/<table>`.
  - `update_table` writes the new metadata file, then swaps the pointer with `If-Match` on its ETag where the store supports it (S3/RustFS). A lost race is a retryable `CatalogCommitConflicts`, which `Transaction::commit` retries. Creates use `If-None-Match: *`.
  - Memory and local disk (`ObjectCatalog::on_disk`, used by restart tests) have no `If-Match`, so they rely on the catalog's in-process lock: one process per such catalog.
  - `rustfs_enforces_conditional_writes` (in `just test-rustfs`) checks RustFS really refuses stale and duplicate writes.
  - The backend's only SQLite left is `auth.db`.
- **Append-only.** iceberg-rust only supports appends. A run's current status is its latest `runs` row by `seq` (built with `RunRecord::transition`). Never design for updates or deletes.
- **Field ids in a `TableDef` are fixed forever.** Add a column with a new id and never reuse or renumber one. `bootstrap` checks existing tables at startup and fails with `SchemaDrift` on a mismatch. A new column also needs its `Row` impl updated (the `every_row_type_matches_its_schema` tests catch gaps).
- DataFusion stays behind `valerie_storage::Query` (the backend's SQL is in `reader.rs`). Caller values are always bound parameters (`$1`…), never spliced into SQL. A `Query` lists tables when it is created, so build one after the bootstrap of every table it reads.
- Each table has exactly one writer task (`TableWriter`), so commits never race. Tests with several backend "processes" share one `Compressor` for the same reason.
- `ObjectStore` puts plain objects in the warehouse bucket under `<warehouse path>/objects/` (opendal S3, path style for RustFS; opendal memory in memory mode). opendal comes from `iceberg-storage-opendal`, but `valerie-storage` must enable `http-transport-reqwest` itself, or S3 calls fail with "default HTTP transport is not installed".
- iceberg 0.11 pins arrow/parquet 58 and datafusion 54 (versions in `[workspace.dependencies]`). Don't bump those independently.

### Core runtime contracts (`crates/core/`)

- `PREAMBLE`, `GATEWAY_PREAMBLE` and `GATEWAY_MEMORY_PREAMBLE` in `runtime.rs` must stay byte-stable (no dates, ids or paths) so the provider prompt cache keeps hitting. `preambles_stay_aligned` checks the memory one is the gateway one plus one bullet.
- Models: `Vendor::of` picks the API by id prefix, `claude-*` (Anthropic) or `gemini-*` (Google). `Provider::Env` uses `ANTHROPIC_API_KEY`/`GEMINI_API_KEY`; `Provider::Gateway { base_url }` is the session's gateway root and the vendor's path (`/anthropic`, `/google`) is appended, with the valerie token sent where the vendor's client sends its key (`x-api-key`, `x-goog-api-key`). Costs come from the exact-id table in `pricing.rs` (Gemini rows from rig's catalog). For an id missing there, the agent's own `Usage` events fall back to rig's reported cost, but the gateway's `model_usage` rows (what sessions are billed by) record 0, so add new models to the table.
- The read tool is named exactly `Read` and the retrieve tool exactly `retrieve` (`valerie_types::tool_names`). The compression engine leaves results of those two tools byte-identical. Rewriting `Read` output would change file contents the model then builds edits from, and shortening `retrieve` output would loop. Don't rename them.
- Gateway sessions always register `retrieve` (`RetrieveTool`, backed by the CLI's `Outputs`, which call `POST /api/sessions/{id}/retrieve`) and the gateway variant of `shell`'s description. Both descriptions are fixed text, because tool definitions are part of the cached prefix.
- `llm.rs` is the provider-neutral path (used by valerie-bench): `Llm::connect("vendor/model")` goes through rig's `Catalog`, so `anthropic/`, `openai/` (or `OPENAI_BASE_URL`), `google/`, `chatgpt/` and any other catalog vendor work, each with its own key env var. Bare ids are mapped by prefix. Retries only errors rig marks retryable.
- Depend on `rig-core` + `rig-agent`, never the `rig` umbrella. The umbrella's optional companions (`rig-fastembed` → `ort =2.0.0-rc.9`) are resolved into `Cargo.lock` even when disabled and clash with memvid-core's `ort =2.0.0-rc.10`.
- The `shell` tool prefixes output with a `ShellHeader` (`exit_code: …`, optional `rtk_command: …`, `---`). The runtime parses it back to fill `ToolResult.exit_code`/`rewritten`, so keep `render` and `parse` in sync.
- rtk is always called as a subprocess (`rtk.rs`) and fails open. `Rewrite::from_exit` encodes rtk's exit-code contract: 0/3 = rewritten, 1 = unchanged, 2 = blocked.
- `exec.rs` clears the environment and passes only `ENV_ALLOWLIST`. That's how API keys and S3 credentials are kept from model-chosen commands, so never add secret-bearing vars to it. File tools resolve every path through `Workspace::resolve`, which rejects `..` and symlink escapes.

### Model gateway and CLI sessions (`backend/src/gateway/`, `api/llm.rs`, `api/sessions.rs`)

- Endpoints speak each vendor's protocol unchanged (`/llm/sessions/{id}/anthropic/v1/messages`, `/llm/sessions/{id}/google/v1beta/models/{model}:{method}`), errors in that vendor's shape, upstream statuses relayed so rig's retries still apply. Only the body and protocol headers are forwarded; the caller's credential never leaves the process.
- **Cache invariant.** `Gateway::compress` runs `Compressor::rewrite` on the parsed body after validation, then forwards the re-serialized body. With compression on, every body is re-serialized, whether or not anything changed. Every rewrite is a pure function of the tool output and the `[compression]` policy read at boot. The client keeps raw history, so the gateway recompresses all of it on every call, and the shared prefix renders identically turn after turn. rig builds bodies as `serde_json::Value` (sorted keys), so a body with nothing to compress re-serializes to the same bytes. Never enable `serde_json/preserve_order` or `arbitrary_precision` (features unify workspace-wide). Never add per-call state (time, counters, randomness) to a rendering. A marker never points at a missing original: a block whose original can't be stored goes unshortened.
- Anthropic calls go to `[llm] upstream` (default `https://api.anthropic.com`) and Gemini calls to `[llm] google_upstream`. Usage is tapped from the reply (`gateway/usage.rs`; SSE parsing must handle CRLF split across chunks) and recorded before the client's stream ends, so a session finished right after its last reply includes it.
- Savings: a call the engine saved tokens on appends one `rtk_savings` row (`commands = 1`) and adds to the open session's in-memory tally. The tally is seeded from the store in `reopen` (`RunStore::rtk_savings`), so it survives restarts. `close` reports the tally (an `RtkSavings` event and `FinishSessionResponse.rtk`, only when it is non-zero) and appends no totals row.
- A session must be opened with an allowed model whose vendor has a key (refused up front otherwise). It is closed by `finish`, or as abandoned by the reaper when no call, heartbeat or event upload arrives within `session_idle_timeout_secs`.
- The interactive CLI runs on the terminal's alternate screen, like vi (`cli/src/screen.rs`). `Screen` switches back exactly once on every way out: drop (normal end or error), the SIGHUP/SIGTERM path (drops it before `process::exit`), a panic hook, and a Ctrl-C/SIGTERM listener that exits until `hand_off_signals` gives Ctrl-C to the session loop. Anything that must stay in the shell (errors, the trust refusal, the session summary) is printed after dropping it. Never build a spare `Screen`: its drop switches back.
- Until a session is open, every failure on the way (backend unreachable, sign-in, `create_session`, building the agent, Ctrl-C) goes to the `setup>` prompt (`cli/src/setup.rs`), never out of the CLI; only `/exit`, Ctrl-D and SIGHUP/SIGTERM leave. The trust prompt comes first, and `hand_off_signals` is called before the first try. `/backend` and `/model` are written to `config.toml` with `toml_edit` so the user's comments survive. A `/token` is never saved, and setup lines never go into the line-editor history.

### Compression engine (`crates/compression`)

- `engine/` is pure and synchronous: `normalize` (CRLF → LF, then the last `\r` redraw, ANSI CSI/OSC, trailing space, then folding 3+ identical lines; idempotent), `shape` (integer statistics → `Json | Dense | Nested | Repetitive | Flat | Mixed`), `render` (fold, then `outline` / `head-tail` keeping error lines / `json` skeleton / `char-window`) and `marker` (`BlockId` = SHA-256[..8] hex of the original; `SIGNATURE` guards against re-processing).
- `dialect/` finds the rewritable strings only: Anthropic `tool_result` text in user messages (tool named via the `tool_use` id map) and Gemini `functionResponse.response.result`. It skips `is_error` and `response.error` results, results whose call isn't in the body, and `policy::EXACT_TOOLS`.
- Originals go to `ObjectStore` at `compression/v1/<run>/<block>` (checked with `exists` first, written concurrently, before the call is forwarded), with one `compressed_blocks` row per newly stored block. `retrieve` serves only the asking session's own blocks.
- It takes ideas from rtk's engine and proxy (BUSL-1.1), never their code. Keep it that way.

### Crate boundaries

- `valerie-types` must stay wasm-compatible because the dashboard depends on it. Id generation (uuid v7 + clock) sits behind the `gen` feature, which core and backend enable and the dashboard doesn't.
- `Executor` (in `runner/manager.rs`) is the seam for tests. `crates/backend/tests/api.rs` runs the real router and an in-memory Iceberg catalog with a `FakeExecutor`. A prompt of `"hang"` blocks until the run is cancelled.
- The dashboard (Leptos CSR) keeps the API token in localStorage. `EventSource` can't set headers, so it sends the token as `?token=`.

### Long-term memory and LoCoMo (`crates/memory`, `crates/bench`)

- `valerie-memory` defines `MemoryBackend` (opens/creates namespaces) and `MemoryStore` (put → commit → recall). `recall` returns `Recall { hits, fallback }`. A backend that cannot run the requested mode answers another way and must say so in `fallback`, which the harness records per question.
- The memvid backend (`memvid.rs`, pinned `memvid-core =2.0.140`) keeps one `.mv2` per namespace plus a `<ns>.complete` marker written after commit (bump `FORMAT` when storage changes so old builds are rebuilt). Records set `search_text`, since memvid's lex rebuild skips frames that lack it. The workspace `[patch.crates-io]` points memvid-core at `randiapr/memvid@ff9e6c47` (2.0.140 plus a fix for `LexNotEnabled` from unguarded legacy-lex fallbacks in `search/tantivy.rs`, with a regression test in `tests/tantivy_lex_fallback.rs` there). Remove the patch once upstream ships the fix, and keep `MEMVID_SOURCE` in `memvid.rs` in sync with it. The backend still catches `LexNotEnabled` and reports it as a fallback. The embedding model is pinned to one Hugging Face revision and checked by SHA-256.
- memvid hits: `SearchHit.text` and a frame's `search_text` both carry memvid's appended `title:`/`uri:`/`tags:`/`metadata:` lines, so `to_hits` returns the frame's canonical payload (the record exactly as put) and its timestamp. `open_or_create` never discards committed records: a marker from another `FORMAT` or model is an error there. Rebuilding is the caller's job: the bench recreates from its dataset, and the backend rebuilds from the `memories` table. memvid's `ask` fails on a never-committed file, so an empty store answers recall itself.
- Project memory on the backend (`backend/src/memory/`, `api/memory.rs`): the namespace always comes from the session (`Scope::of(repo, actor)`: `p-<hash>` of a git project key, shared; `u-<hash>` of user + `local:` folder id, private), never from the request. Turns are stored as `Alice said, "…"` / `Valerie said, "…"` with secrets masked (`mask.rs`, best effort), ids `<run>/<turn>/user|assistant` and `<run>/fact/<id>`; recall drops the asking session's own ids. Commits are batched (session finish, `commit_interval_secs`, shutdown) because memvid rebuilds indexes on commit. One backend process per memory dir (memvid locks files).
- **The `memories` Iceberg table is the source of truth; memvid is an index.**
  - `MemoryService::put` appends a `MemoryRow` per record once the index accepts it. A duplicate id (a retry) appends nothing.
  - `MemoryService::store` compares the distinct record count in the table with the index's committed count, the first time a namespace is opened in a process. It rebuilds the index (`backend.create` + put all + commit) when the index is missing, unusable or behind. An index ahead of the table is kept (the in-memory catalog starts empty).
  - Rows within one second come back ordered by id, so don't rely on insertion order. Project identity is `valerie_types::project_key` (computed by the CLI after the trust prompt; the backend re-normalizes raw URLs so credentials are never stored).
- The CLI puts recalled notes in a `<memory>` block in front of the user's message, never in the system prompt, so `GATEWAY_MEMORY_PREAMBLE` (used when the session has memory and a `remember` tool) stays byte-stable. Tool descriptions are part of the cached prefix too, so keep `remember`'s fixed.
- `valerie-bench` ports LoCoMo's `task_eval` (snap-research/locomo@3eb6f2c5): `prompt.rs` holds the original prompts byte-for-byte, and `score.rs` plus `stem.rs` reproduce `evaluation.py` exactly, including NLTK's Porter stemmer. Changes there must keep `matches_python_reference` passing, and should bump `HARNESS_VERSION` when they change results. Category numbers: 1 multi-hop, 2 temporal, 3 open-domain, 4 single-hop, 5 adversarial.
- A run directory (`data/locomo/runs/<settings>`) is resumable. `run.json` pins every setting that changes a prediction, and a mismatch is refused rather than mixed. `predictions.jsonl` appends one line per question; later lines win, and errored questions are retried on the next run.

### Configuration

- Backend: TOML with `deny_unknown_fields`, where every field is optional (`config.rs`). No config file means in-memory storage. Secrets come only from env vars (`.env.example`), never from TOML. The `example_config_parses` test reads `config/valerie.example.toml` and `docker_config_parses` reads `deploy/valerie.docker.toml`, so update both when config fields change.
- Docker: `backend`, `cli` and `bench` have `crates/<crate>/Dockerfile`, built with the repo root as context (`.dockerignore` keeps `.env`, `data/` and `target/` out). The backend image also trunk-builds the dashboard into `/dashboard` (`dashboard_dir`), because the dashboard calls relative `/api` URLs and the backend has no CORS. In compose the backend reaches Anthropic and Google directly, and RustFS holds both the warehouse and the compression originals.
- The backend runtime is `debian:trixie-slim` with `sh`, `git` and `rtk`, running as uid 65532, so server-side runs work in Docker.
- The backend image's Rust stages are chained (`dashboard` → `build` → `rtk`, each `FROM` the previous one) so they compile one at a time: BuildKit runs independent stages in parallel, and parallel Rust builds run an 8 GiB Docker VM out of memory. Don't make them independent again.
- rtk is built in its own stage from `RTK_VERSION`/`RTK_REV`, with `--no-default-features` (Apache-2.0, no BUSL-1.1 `rtk-engine`; the stage fails if `cargo tree` shows it). The same commit is `rtk_rev` in the `justfile` (`just install-rtk`), and `rtk_pin_is_the_same_everywhere` checks the two match.
- The `cli` and `bench` runtimes are distroless (no `sh`, `git`, `rtk`), so anything that shells out (`exec.rs`'s `sh`, the CLI's `git` project lookup) fails or falls back inside them. The Dockerfiles share BuildKit cache ids (`valerie-target`, `valerie-cargo-*`), and builds use `--locked`, so `Cargo.lock` has to match the manifests.
- Backend env: `ANTHROPIC_API_KEY`, `GEMINI_API_KEY` (model gateway and server runs), `VALERIE_API_TOKEN` (admin), `VALERIE_S3_*`. TOML sections: `[storage]`, `[agent]`, `[llm]`, `[compression]` (`enabled`, `min_tokens`; `valerie_compression::Policy`), `[auth]` (`auth.db` path), `[memory]` (`enabled`, `dir`, `recall_k`, `commit_interval_secs`). `[llm] rtk_proxy_db` is a deprecated, ignored key kept so older config files load. `Config::warnings` reports it, and an upstream still pointing at the old rtk-proxy address, at startup.
- CLI: flags and env (`VALERIE_BACKEND_URL`, `VALERIE_API_TOKEN`, `VALERIE_LOG`, `VALERIE_NO_BROWSER`, `VALERIE_HEARTBEAT_SECS`) override `~/.config/valerie/config.toml`. The browser login stores one token per backend URL in `credentials.json` (mode 0600). An explicit `--token`/`VALERIE_API_TOKEN` wins over it.
- Auth (`api/auth.rs` → `Principal`): a request carries either the admin `VALERIE_API_TOKEN` or a user's `vlr_` token from the browser login (`api/login.rs`, accounts in SQLite `auth.db` via `auth/`, since Iceberg can't update or revoke). Auth is off only while there is no admin token **and** no account. A user's session `actor` is their email (the `x-valerie-actor` header only counts for admin/anonymous), and users can only reach their own sessions. `/healthz` and `/auth/cli/*` need no token.
