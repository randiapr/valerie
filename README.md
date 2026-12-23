# valerie

vibe codes for your organization: an agentic coding platform built on
[rig](https://github.com/0xPlaygrounds/rig) (agent runtime), with its own compression engine for
tool output in model calls (ideas from [rtk](https://github.com/rtk-ai/rtk), whose CLI also
compacts command output in server-side runs).

Everyone runs `valerie` in their own project folder. The agent works in their terminal, on
their files. The backend is the one place that holds the provider keys, the accounts, each
project's shared long-term memory, and the history of every session.

```
crates/
  types/      valerie-types      API DTOs + AgentEvent (wasm-compatible)
  core/       valerie-core       rig agent, workspace tools, local rtk (server-side runs), provider-neutral LLM calls
  storage/    valerie-storage    shared storage: append-only Iceberg tables + objects on RustFS (S3)
  compression/ valerie-compression  token compression of tool output in model calls (originals on RustFS)
  backend/    valerie-backend    axum API, model gateway, accounts, run orchestration, its Iceberg tables
  context/    valerie-context    dedicated memory & SDLC context graph service (embedded HelixDB v3.10.1 + Qwen3-Embedding-0.6B)
  runner/     valerie-runner     ephemeral compute worker for decoupled server-side runs (sh, git, Apache-2.0 rtk)
  cli/        valerie-cli        `valerie` binary: full-screen ratatui TUI, login, diagnostics, run history
  dashboard/  valerie-dashboard  Leptos CSR web UI (trunk), served by the backend
  memory/     valerie-memory     long-term memory trait, Qwen3-Embedding-0.6B ONNX, SDLC graph DTOs, remote HTTP client
  bench/      valerie-bench      `valerie-bench` binary: LoCoMo long-term memory benchmark
deploy/       docker-compose (GHCR images) & docker-compose.local (local builds), plus container configs
config/       example backend and context configs
docs/         test reports
justfile      dev tasks (`just` lists them)
```

## Crate architecture

Solid arrows show workspace crate dependencies (crates using `valerie-core` also depend on
`valerie-types` directly); dashed arrows show runtime HTTP/SSE calls between binaries.

```mermaid
flowchart TB
    subgraph clients["Clients & UI"]
        cli["`**valerie-cli** (crates/cli)
        Full-screen ratatui TUI binary: folder trust, PKCE browser
        login, local agent loop, event uploads & diagnostics`"]
        dashboard["`**valerie-dashboard** (crates/dashboard)
        Leptos CSR web UI (WASM): first-run setup, live SSE run viewer,
        usage analytics, RBAC/SDLC role admin & LLM settings`"]
        bench["`**valerie-bench** (crates/bench)
        LoCoMo memory benchmark harness: RAG/full QA,
        retrieval-only recall & Porter-stemmed F1 scoring`"]
    end

    subgraph services["Services & Workers"]
        backend["`**valerie-backend** (crates/backend, :8787)
        Axum API, model gateway (Anthropic/Gemini), auth/RBAC,
        encrypted LLM settings, run orchestration & Iceberg tables`"]
        runner["`**valerie-runner** (crates/runner, :8791)
        Ephemeral server-side compute worker: temp git clone,
        sh/git/Apache-2.0 rtk & NDJSON event stream`"]
        context["`**valerie-context** (crates/context, :8789)
        Memory & SDLC context graph service: embedded HelixDB v3.10.1
        (HNSW, BM25, substring index) + Qwen3 ONNX`"]
    end

    subgraph libs["Shared Libraries"]
        core["`**valerie-core** (crates/core)
        Rig agent runtime, confined workspace tools
        (Read, shell, retrieve, remember), local rtk, pricing & LLM client`"]
        compression["`**valerie-compression** (crates/compression)
        Deterministic tool-output compressor for Anthropic/Gemini;
        stores originals on RustFS & compressed_blocks table`"]
        storage["`**valerie-storage** (crates/storage)
        Shared storage: S3 ObjectCatalog, TableDef bootstrap,
        buffered TableWriter, DataFusion Query & ObjectStore`"]
        memory["`**valerie-memory** (crates/memory)
        MemoryStore & ContextGraphStore traits, SDLC DTOs,
        Qwen3-Embedding-0.6B ONNX, remote client & keyword fallback`"]
        types["`**valerie-types** (crates/types)
        WASM-compatible API DTOs, AgentEvent, RunId (UUIDv7),
        RBAC Role/Permission, SdlcRole & project_key normalization`"]
    end

    %% Runtime HTTP/SSE interactions
    cli -. "HTTP / SSE / LLM gateway" .-> backend
    dashboard -. "REST / SSE (/api)" .-> backend
    backend -. "POST /v1/runs (NDJSON)" .-> runner
    backend -. "HTTP memory & SDLC graph" .-> context
    bench -. "HTTP recall & ingest" .-> context

    %% Workspace crate dependencies
    cli --> core
    dashboard --> types
    bench --> core
    bench --> memory
    backend --> core
    backend --> compression
    backend --> storage
    backend --> memory
    runner --> core
    context --> memory
    core --> types
    compression --> storage
    compression --> types
```

## A session, step by step

```
$ cd my-project && valerie
  1. trust this folder?         (modal asked once per folder; nothing is read before a yes)
  2. signed in?  no → browser sign-in (or /token in the setup TUI) → token in ~/.config/valerie
  3. session opened: backend resolves your Core SDLC Role to its dashboard-governed model
  4. > a request in plain English
       recall: notes from earlier sessions on this project → a <memory> block before it
       agent loop, in this terminal: tools act on this folder
       model calls → backend gateway (compresses tool output) → Anthropic (claude-*)
                                                               → Google    (gemini-*)
       events → the dashboard and `valerie runs follow`, live; the turn → project memory
  5. /exit (or Ctrl-D): the session is recorded with its status, usage, cost and savings
```

There is no `valerie run`: interactive is the only way to work. The CLI never holds a provider
key and needs no local rtk.

## How it fits together

- **Agent runtime (`valerie-core`)**: a rig agent with workspace tools.
  - **Tools:**
    - `shell` runs commands in the workspace with a timeout, an output cap and a scrubbed
      environment, so API keys and S3 credentials never reach them.
    - `Read`, `write_file` and `edit_file` are confined to the workspace (no `..` or symlink
      escapes). The read tool is named exactly `Read` because the compression engine leaves
      results of a tool by that name untouched. Edits are then built from the bytes on disk.
    - `retrieve` exists in CLI sessions. It fetches the full text of a tool result the gateway
      shortened, by the hash the shortened result ends with (optionally only matching lines).
    - `remember` exists in sessions with project memory. It saves a durable fact for future
      sessions.
    - `recall` exists in server-side runs, which use local rtk. It fetches output rtk elided.
  - **Models:** Anthropic (`claude-*`, the default is `claude-opus-5-5`) and Google
    (`gemini-*`). The vendor is chosen by the model id's prefix.
  - **Cost:** estimated from the list prices in `pricing.rs`.
- **Model gateway (backend)**: each session's model client points at
  `/llm/sessions/{id}/{anthropic|google}`.
  - It checks the caller's sign-in and that the session is theirs, applies the model allow-list
    and output-token cap, and swaps in the server's key.
  - **Dashboard-only model governance:** `POST /api/sessions` rejects any client-supplied `model`
    (`400 Bad Request`), resolves the user's Core SDLC Role (`architect`, `developer`, `reviewer`,
    `security`, `qa`, `devops`) through `role_models` (validated against `allowed_models`), and
    enforces that governed model on every `/anthropic` and `/google` call.
  - Upstreams, `allowed_models`, `role_models`, `max_tokens_cap`, `session_idle_timeout_secs`, and
    optional AES-256-GCM encrypted API keys live in `<warehouse>/settings/llm.json`, managed via the
    dashboard's admin **LLM Provider** page and hot-reloaded without a restart
    (`ANTHROPIC_API_KEY` and `GEMINI_API_KEY` remain env fallbacks).
  - It compresses the tool output in the request (Anthropic and Gemini alike), streams the reply
    back unchanged, and records each call's usage, cost and savings.
- **Compression engine (`valerie-compression`)**: runs in the gateway on every call.
  - Output of `Read` and `retrieve` is never touched; neither is a failed tool's output.
  - Output of at least `[compression] min_tokens` (default 1,500 estimated tokens) becomes a
    preview ending in a marker with a hash. The preview depends on the output's shape: the
    outline of code, the start, end and error lines of a log, the structure of JSON. The
    original is stored on RustFS, at `<warehouse>/objects/compression/v1/<session>/<hash>`, and
    the agent's `retrieve` tool gets it back. Each stored block also gets a `compressed_blocks`
    row.
  - Smaller output is only normalized: ANSI escapes, progress redraws, trailing spaces and runs
    of repeated lines go.
  - The client sends its raw history on every call and the gateway recompresses all of it.
    Every rewrite is a pure function of the output and the startup settings, so the prompt
    prefix stays byte-stable and the provider's prompt cache keeps hitting.
- **Accounts & RBAC**: built-in accounts on the backend, bootstrapped via the dashboard's
  first-run `/setup` wizard, `VALERIE_ORG_*` / `VALERIE_ADMIN_*` env vars, or `just users init-admin`,
  and managed in the dashboard **Users** page or via `just users add|list|set-role|set-sdlc-role|disable|enable|reset-password`.
  - Hierarchical RBAC roles (`admin > head > lead > member`, default `member`) control access to
    runs, cancellation (`lead`+, or a user's own run), usage analytics (`head`+), and user/LLM
    administration (`admin`).
  - Each account also carries a Core SDLC Role (`architect`, `developer`, `reviewer`, `security`,
    `qa`, `devops`; default `developer`) that selects its governed model for CLI sessions.
  - `valerie` signs in through the browser: a PKCE-bound one-time code is redirected to the CLI
    on loopback, and the CLI trades it for a 90-day token.
  - `valerie logout` revokes the token (`valerie-backend tokens list|revoke` manages tokens per user).
- **Project memory and SDLC context (`valerie-context`)**: one memory per git project (the
  normalized `origin`, so every clone shares it), shared by everyone who works on it through this
  backend.
  - A folder without a git origin gets a memory private to its user.
  - Before each turn, notes recalled from earlier sessions go in front of the user's message.
    After it, the turn is stored verbatim: what the user typed and the final reply, with
    recognizable secrets masked.
  - Served by the dedicated `valerie-context` service (embedded HelixDB `v3.10.1` backed by
    RustFS/S3 with bounded NVMe hybrid caches + in-process `Qwen3-Embedding-0.6B` INT8 ONNX @ 768d,
    hybrid cosine HNSW + BM25 RRF retrieval, top 5, plus SDLC graph edges and substring index).
    Supports a single `--mode writer` and horizontal `--mode reader` replicas, with zero-I/O
    SlateDB `StorageState` probes (`/healthz` stays `200` while `fenced` to avoid restart-fencing
    loops; `/readyz` returns `200` only when open and index authorities are ready) and writer-only
    `POST /v1/flush` for clean writer handoff. Local in-memory dev falls back to an in-memory
    keyword store when no `context_url` is configured.
- **Live sessions**: the CLI uploads its agent events in batches.
  - The dashboard and `valerie runs follow` show a session as it happens, and the run history
    keeps it.
  - CLI sessions survive a backend restart: open sessions resume with their history.
- **Server-side runs (`valerie-runner`)**: `POST /api/runs` (or the dashboard's form) executes
  server-side runs either remotely on an ephemeral `valerie-runner` worker (`[agent] runner_url` /
  `VALERIE_RUNNER_URL`, with `sh`, `git` and Apache-2.0 `rtk`, and zero local workspaces on the
  backend) or locally in `data/workspaces/<run_id>` when `runner_url` is unset.
- **Provider-neutral LLM calls (`valerie_core::llm`)**: one-shot completions over rig's model
  catalog, addressed as `vendor/model`, used by the benchmark. Retries only the errors the
  provider marks as retryable, and drops options a model refuses instead of failing.

  | vendor      | example                       | credential                                    |
  |-------------|-------------------------------|-----------------------------------------------|
  | `anthropic` | `anthropic/claude-sonnet-5-5` | `ANTHROPIC_API_KEY`                           |
  | `openai`    | `openai/gpt-5.5`              | `OPENAI_API_KEY` (`OPENAI_BASE_URL` for compatible servers) |
  | `google`    | `google/gemini-3.8-flash`     | `GEMINI_API_KEY`                              |
  | `chatgpt`   | `chatgpt/gpt-6.2-sol`         | `CHATGPT_ACCESS_TOKEN`, `CHATGPT_ACCOUNT_ID` (subscription) |

## Storage (backend)

Runs, sessions and their events go to Apache Iceberg tables via `iceberg-rust` 0.11, all on
RustFS, catalog included: there is no catalog database. Iceberg only supports appends in Rust
today, so this storage is **append-only and event-sourced**.

The catalog is valerie's own (`ObjectCatalog` in `crates/storage`). Each table's pointer to its
current metadata file is a small object in the warehouse bucket:

```
<warehouse>/catalog/<namespace>/.namespace        namespace properties
<warehouse>/catalog/<namespace>/<table>.table     {"metadata_location": ...}
<warehouse>/tables/<namespace>/<table>/           Iceberg metadata and Parquet data files
<warehouse>/objects/compression/v1/...            originals of compressed tool output
<warehouse>/auth/                                 accounts, organization, CLI tokens and one-time login codes
<warehouse>/settings/llm.json                     model gateway upstreams, policy, role_models and encrypted API keys
```

- A commit writes a new metadata file, then swaps the table's pointer with `If-Match` on the
  pointer's ETag. A concurrent commit therefore fails and is retried; it never overwrites.
- Creating a table or namespace uses `If-None-Match: *`.
- In memory mode the same catalog keeps its pointers in the process.

| table         | one row per                  | notes                                     |
|---------------|------------------------------|-------------------------------------------|
| `runs`        | run or session status change | current status = latest row by `seq`; `actor` is the signed-in user, `repo` the session's project |
| `run_events`  | agent event                  | full event JSON in `payload`              |
| `model_usage` | model call                   | tokens + `cost_usd decimal(18,6)`; for sessions, recorded by the gateway |
| `rtk_savings` | finished server run, or gateway call the engine saved tokens on | `rtk gain` (server runs) or the compression engine (sessions) |
| `memories`    | project memory record        | the source of truth for project memory (turns and facts as stored, secrets masked) |
| `compressed_blocks` | tool output the engine stored | session, hash, tool, shape, strategy, token counts and object key (`valerie-compression`) |

All tables are partitioned by `day(ts)`. The shared layer, `crates/storage` (`valerie-storage`),
is what the backend and the compression engine build their tables on:

| module         | role                                                                      |
|----------------|---------------------------------------------------------------------------|
| `config.rs`    | `[storage]`: catalog kind, S3 endpoint, flush policy                      |
| `catalog/`     | `ObjectCatalog`: the Iceberg catalog, as pointer objects on S3/RustFS (or in memory) |
| `table.rs`     | `TableDef`: a table's fixed field ids, `day(ts)` partition, sort order    |
| `bootstrap.rs` | creates missing tables at startup and checks existing schemas             |
| `codec.rs`     | the `Row` trait, Arrow column builders and a cast-tolerant decoder        |
| `writer.rs`    | one buffered writer task per table; commits Parquet files in batches      |
| `query.rs`     | DataFusion SQL with bound parameters                                      |
| `objects.rs`   | `ObjectStore`: plain objects (opendal S3, memory or disk), with conditional writes |

The backend's own tables, rows and queries are in `crates/backend/src/storage/`
(`schema.rs`, `codec.rs`, `model.rs`, `reader.rs`, and `store.rs` with `IcebergStore`, the
`RunStore` implementation).

Writes are batched: a table commits at 5k rows, after 10s, or when a run or session ends.
Active runs and open sessions are served from memory, so the dashboard never waits on a commit.

**Project memory is stored in Iceberg and indexed by `valerie-context`.**
- Every memory record goes to the `memories` table, which lives on RustFS with the others.
- `valerie-context` persists its embedded HelixDB `v3.10.1` graph, HNSW vector index, and BM25/substring
  indexes on RustFS (`valerie-helix` bucket via SlateDB) with bounded local NVMe hybrid caches.
- The first time a project's memory is opened, the backend rebuilds the namespace in
  `valerie-context` from the `memories` Iceberg table when the namespace is missing, unusable
  (a format or model change), or behind.
- An index with more records than the table is kept: with the in-memory catalog the table
  starts empty on every restart.

**Accounts** live on RustFS too, outside Iceberg (because they need updates and revocation):
`<warehouse>/auth/` holds accounts (`users/`), CLI tokens (`tokens/`, indexed under
`user_tokens/`) and one-time login codes (`codes/`), using `If-None-Match: *` for unique emails
and `If-Match` for atomic updates and single-use code redemption. With `catalog = "memory"`, they
live in memory like the rest of storage. Older configs with `[auth] db = ...` still load with a
warning; the old `auth.db` SQLite file is no longer used. There is no SQLite anywhere in valerie.

**Moving from the SQLite catalog.** Older configs used `catalog = "sql"` with a `uri`. They still
load (as `catalog = "s3"`), with a warning that `uri` is ignored. The tables start empty on the
new catalog; nothing is migrated. Once nothing needs the old data, delete `data/catalog.db`
(`/data/catalog.db` in Docker) and the old tables' files:
`rc rm --recursive --force local/valerie-warehouse/valerie`.

`deploy/docker-compose.yml` runs RustFS plus a one-shot `rustfs-init` job that creates the
warehouse bucket with RustFS's `rc` client. `just docker-rustfs-up` waits for that job and fails if it
does. [`docs/smoke-test-storage-2026-11-26.md`](docs/smoke-test-storage-2026-11-26.md) covers an
end-to-end run of this stack.

## Entity relationship diagrams

### System-wide overview

Cross-store relationships spanning built-in accounts, append-only Iceberg tables, plain RustFS objects,
and the embedded HelixDB memory/SDLC graph in `valerie-context`.

```mermaid
erDiagram
    direction LR

    ORGANIZATION ||--|{ USER : "contains"
    USER ||--o{ CLI_TOKEN : "authenticates with"
    USER ||--o{ LOGIN_CODE : "redeems"
    USER |o..o{ LLM_SETTINGS : "updates (updated_by)"
    USER |o..o{ RUNS : "initiates (actor)"
    USER |o..o{ MEMORIES : "authors (actor)"

    RUNS ||--o{ RUN_EVENTS : "emits"
    RUNS ||--o{ MODEL_USAGE : "incurs"
    RUNS ||--o{ RTK_SAVINGS : "records"
    RUNS ||--o{ COMPRESSED_BLOCKS : "shortens tool output"
    RUNS |o..o{ MEMORIES : "produces"

    COMPRESSED_BLOCKS ||--|| COMPRESSED_OBJECT : "references original"

    MEMORIES }o..|| NAMESPACE_META : "scoped by namespace"
    MEMORIES ||..o| MEMORY_RECORD : "rebuilt into index"

    NAMESPACE_META ||--o{ MEMORY_RECORD : "partitions"
    NAMESPACE_META ||--o{ CONTEXT_NODE : "partitions"
    CONTEXT_NODE ||--o{ CONTEXT_EDGE : "source_id"
    CONTEXT_NODE ||--o{ CONTEXT_EDGE : "target_id"
```

### Iceberg warehouse & compression object store

Defined in [`crates/backend/src/storage/schema.rs`](crates/backend/src/storage/schema.rs) and
[`crates/compression/src/store.rs`](crates/compression/src/store.rs). All 6 tables live in the
`valerie` namespace, are append-only, and are partitioned by `day(ts)`.

```mermaid
erDiagram
    RUNS ||--o{ RUN_EVENTS : "has events"
    RUNS ||--o{ MODEL_USAGE : "has model calls"
    RUNS ||--o{ RTK_SAVINGS : "has token savings"
    RUNS ||--o{ COMPRESSED_BLOCKS : "has compressed outputs"
    RUNS |o..o{ MEMORIES : "generates memories"
    COMPRESSED_BLOCKS ||--|| COMPRESSED_OBJECT : "stored at object_key"

    RUNS {
        string run_id PK "UUIDv7, composite PK with seq"
        long seq PK "Status transition seq; latest row wins"
        timestamptz ts "Partition day(ts)"
        string status "queued | running | succeeded | failed | cancelled"
        string source "cli | backend"
        string actor FK "Nullable; signed-in user email"
        string prompt "Prompt or session title"
        string model "Target model id"
        string workspace "Nullable; workspace path"
        string repo "Nullable; normalized project_key or local folder id"
        string error "Nullable; failure reason"
    }

    RUN_EVENTS {
        string run_id PK, FK "References RUNS.run_id"
        long seq PK "Monotonic event sequence per run"
        timestamptz ts "Partition day(ts)"
        string kind "AgentEvent discriminant"
        string tool_name "Nullable; set for ToolCall and ToolResult"
        string payload "Full serialized AgentEvent JSON"
        long output_bytes "Nullable; ToolResult byte length"
        int exit_code "Nullable; shell exit code"
        boolean rtk_rewritten "Nullable; rewritten by local rtk"
    }

    MODEL_USAGE {
        string run_id FK "References RUNS.run_id"
        timestamptz ts "Partition day(ts)"
        string provider "anthropic | google | other"
        string model "Model identifier"
        long input_tokens "Prompt input tokens"
        long output_tokens "Completion output tokens"
        long cache_read_tokens "Prompt cache read tokens"
        long cache_write_tokens "Prompt cache write tokens"
        decimal cost_usd "decimal(18,6) in USD (micro-dollars)"
    }

    RTK_SAVINGS {
        string run_id FK "References RUNS.run_id"
        timestamptz ts "Partition day(ts)"
        long commands "Compacted commands or gateway calls"
        long input_tokens "Original token count"
        long output_tokens "Compacted token count"
        long saved_tokens "Net tokens saved"
    }

    MEMORIES {
        string namespace PK "p-hash shared project or u-hash private scope"
        string record_id PK "Unique in namespace, e.g. run/turn/user or run/fact/id"
        timestamptz ts "Partition day(ts)"
        string kind "user | assistant | fact"
        string text "Attributed content with secrets masked"
        string project "Normalized project_key or local folder id"
        string run_id FK "Nullable; originating RUNS.run_id"
        string actor FK "Nullable; signed-in user email"
    }

    COMPRESSED_BLOCKS {
        string run_id PK, FK "References RUNS.run_id"
        string block_id PK "SHA-256[..8] hex of original output"
        timestamptz ts "Partition day(ts)"
        string tool "Nullable; tool name"
        string vendor "anthropic | google"
        string shape "json | dense | nested | repetitive | flat | mixed"
        string strategy "outline | head-tail | json | char-window"
        long original_tokens "Estimated tokens before compression"
        long compressed_tokens "Estimated tokens after compression"
        string object_key FK "compression/v1/run_id/block_id"
    }

    COMPRESSED_OBJECT {
        string object_key PK "warehouse/objects/compression/v1/run_id/block_id"
        bytes payload "Original uncompressed tool output"
    }
```

### Authentication & model gateway settings

Defined in [`crates/backend/src/auth/mod.rs`](crates/backend/src/auth/mod.rs) (`<warehouse>/auth/`)
and [`crates/backend/src/gateway/settings.rs`](crates/backend/src/gateway/settings.rs)
(`<warehouse>/settings/llm.json`). Stored as JSON objects on RustFS/S3 with conditional ETag writes
(`If-None-Match` / `If-Match`).

```mermaid
erDiagram
    ORGANIZATION ||--|{ USER : "has members"
    USER ||--o{ CLI_TOKEN : "owns"
    USER ||--o{ USER_TOKEN_INDEX : "indexed by"
    CLI_TOKEN ||--|| USER_TOKEN_INDEX : "referenced by"
    USER ||--o{ LOGIN_CODE : "requests PKCE login"
    USER |o..o{ LLM_SETTINGS : "last updated_by"
    LLM_SETTINGS ||--o{ ENCRYPTED_SECRET : "embeds provider keys"

    ORGANIZATION {
        string slug PK "URL-safe slug (auth/organization.json)"
        string name "Organization display name"
        long created_at "Unix epoch seconds"
    }

    USER {
        string email PK "Normalized lowercase email; key sha256(email).json"
        string name "Display name"
        string password_hash "Argon2id PHC string"
        string role "member | lead | head | admin"
        string sdlc_role "architect | developer | reviewer | security | qa | devops"
        boolean disabled "Account disabled flag"
        long token_generation "Monotonic bulk-revocation watermark"
        long created_at "Unix epoch seconds"
    }

    CLI_TOKEN {
        string token_hash PK "SHA-256 hex of 256-bit vlr_ token"
        string email FK "References USER.email"
        string label "Human-readable token label"
        long created_at "Unix epoch seconds"
        long expires_at "Unix epoch seconds (default 90d)"
        long last_used_at "Nullable; Unix epoch seconds"
        boolean revoked "Individual revocation flag"
        long generation "Revoked if less than USER.token_generation"
    }

    USER_TOKEN_INDEX {
        string email_hash PK, FK "SHA-256 hex of USER.email"
        string token_hash PK, FK "SHA-256 hex of CLI_TOKEN"
    }

    LOGIN_CODE {
        string code_hash PK "SHA-256 hex of single-use PKCE code"
        string email FK "References USER.email"
        string challenge "PKCE code challenge"
        int port "CLI loopback callback port"
        long expires_at "Unix epoch seconds (60s TTL)"
        boolean used "Single-use flag"
        string redeemed_by "Nullable; unique redemption attempt id"
    }

    LLM_SETTINGS {
        string key PK "Singleton settings/llm.json"
        int version "Document schema version (1)"
        string anthropic_upstream "Anthropic base URL"
        string google_upstream "Gemini base URL"
        string[] allowed_models "Model allow-list patterns"
        object role_models "Per-SdlcRole governed model mapping (SdlcRoleModels)"
        long max_tokens_cap "Max output tokens cap"
        long session_idle_timeout_secs "CLI idle reaper timeout"
        long updated_at "Nullable; Unix epoch seconds"
        string updated_by FK "Nullable; admin USER.email"
    }

    ENCRYPTED_SECRET {
        string provider PK "anthropic_api_key | google_api_key"
        int v "Envelope version (1)"
        string kid "16-char hex MasterKey fingerprint"
        string nonce "12-byte base64url AES-256-GCM nonce"
        string ciphertext "Base64url AES-256-GCM ciphertext with field AAD"
        string hint "Non-secret masked display hint"
    }
```

### Long-term memory & SDLC context graph (`valerie-context`)

Defined in [`crates/context/src/helix.rs`](crates/context/src/helix.rs),
[`crates/context/src/sdlc.rs`](crates/context/src/sdlc.rs), and
[`crates/memory/src/context.rs`](crates/memory/src/context.rs). Persisted in embedded HelixDB
`v3.10.1` on RustFS (`valerie-helix` via SlateDB) with 768d `Qwen3-Embedding-0.6B` HNSW vectors,
Tantivy BM25 text indexes, and substring indexes.

```mermaid
erDiagram
    NAMESPACE_META ||--o{ MEMORY_RECORD : "indexes turns and facts"
    NAMESPACE_META ||--o{ CONTEXT_NODE : "scopes SDLC nodes"
    CONTEXT_NODE ||--o{ CONTEXT_EDGE : "outgoing (source_id)"
    CONTEXT_NODE ||--o{ CONTEXT_EDGE : "incoming (target_id)"

    NAMESPACE_META {
        string namespace PK "Unique index; p-hash shared or u-hash private"
        int format "Schema format version (1)"
        string model "Embedding model (Qwen3-Embedding-0.6B)"
        int dim "Embedding vector dimension (768)"
    }

    MEMORY_RECORD {
        string ns_record_id PK "Unique index; composite namespace + record_id"
        string namespace FK "Tenant partition key (NAMESPACE_META.namespace)"
        string record_id UK "Matches Iceberg MEMORIES.record_id"
        string text "Tantivy BM25 indexed content"
        float32[] embedding "768d cosine HNSW vector"
        boolean active "Active flag"
        long timestamp "Nullable; Unix epoch seconds"
    }

    CONTEXT_NODE {
        string ns_node_id PK "Unique index; composite namespace + node_id"
        string namespace FK "Tenant partition key (NAMESPACE_META.namespace)"
        string node_id UK "Caller ID, e.g. plan/adr-12 or sec/cve-2026-1234"
        string stage "planning | coding | security | testing | deployment"
        string kind "Sub-kind: adr | spec | pr | commit | cve | flake | release"
        string title "Node title"
        string content "Detailed context content"
        string status "active | superseded | resolved"
        string search_text "BM25 and substring indexed text"
        string[] file_paths "Workspace-relative file paths"
        string artifact_ref "Nullable; S3 key for raw SARIF, CI log, or SBOM"
        float32[] embedding "768d cosine HNSW vector"
        long timestamp "Nullable; Unix epoch seconds"
    }

    CONTEXT_EDGE {
        string namespace FK "Same namespace as endpoints"
        string relation "SUPERSEDES | RESOLVED_BY | IMPLEMENTS | MODIFIES | VERIFIES | FOUND_IN | DEPLOYED_IN | CAUSED_BY | BLOCKS"
        string source_id FK "References source CONTEXT_NODE.node_id"
        string target_id FK "References target CONTEXT_NODE.node_id"
        string ns_edge_key UK "Unique edge index on SUPERSEDES and RESOLVED_BY"
    }
```

## Memory benchmark (LoCoMo)

`valerie-bench` runs [LoCoMo](https://github.com/snap-research/locomo) (ACL 2024): question
answering over 10 long two-person conversations, 1,986 questions in 5 categories (1 multi-hop,
2 temporal, 3 open-domain, 4 single-hop, 5 adversarial).

- **Faithful to the original.** The dataset is pinned to `snap-research/locomo@3eb6f2c5` and
  checked by SHA-256. The prompts in `prompt.rs` are the originals byte-for-byte. `score.rs` and
  `stem.rs` reproduce `task_eval/evaluation.py` (token F1 with NLTK's Porter stemmer, plus
  evidence recall). On 7,396 stems and 1,986 real predictions they match the Python exactly
  (`crates/bench/scripts/locomo_golden.py` generates the reference).
- **Two context modes:** `full` puts the whole conversation in the prompt. `rag` puts the top-k
  items retrieved from memory, from one of three sources: dialogs, the dataset's observations,
  or its session summaries.
- **Any provider:** `--model` takes the `vendor/model` forms above.
- **Retrieval-only mode:** `--retrieval-only` scores evidence recall with no model calls, so you
  can compare memory backends for free.
- **Resumable runs:** each run directory (`data/locomo/runs/<settings>`) pins its settings in
  `run.json` and refuses to mix in different ones. `predictions.jsonl` gets one line per
  question; rerunning skips answered questions and retries failed ones.

The `valerie-context` service retrieves with native HelixDB `v3.10.1` single-snapshot hybrid
search (`hybrid_search_nodes` with `RrfK::DEFAULT = 60`): Tantivy BM25 plus cosine HNSW over local
`Qwen3-Embedding-0.6B` INT8 ONNX embeddings (768d via Matryoshka truncation). The model is pinned
to one Hugging Face revision, SHA-256 checked, and downloaded (~596 MB) into `valerie-context`'s
model cache on first start.

**Baseline so far:** `valerie-context` hybrid retrieval over dialogs, top 5, reaches **57.1% evidence
recall** across all 1,986 questions. By category: single-hop 64.6%, multi-hop 25.9%, temporal 65.5%,
open-domain 33.3%, adversarial 61.6%. No LLM-scored run has been made yet.

## Quick start

Requirements:
- Rust 1.100 (pinned in `rust-toolchain.toml`, MSRV 1.100.1), and [`just`](https://github.com/casey/just).
- For server-side runs: `rtk` on PATH (`just install-rtk` installs the pinned Apache-2.0 edition;
  both the `valerie-runner` and `valerie-backend` Docker images ship it).
- `trunk` for the dashboard.
- Docker for RustFS (or `just native-rustfs` with Homebrew `rustfs` + `rc`).
- Building `valerie-context` downloads ONNX Runtime (via `ort`). Its first start downloads the
  ~596 MB `Qwen3-Embedding-0.6B` INT8 ONNX model; `valerie-backend` and `valerie-bench` carry no ML
  runtime.

```sh
just setup                    # .env, config/valerie.toml and config/context.toml; fill in .env:
                              # ANTHROPIC_API_KEY and/or GEMINI_API_KEY, VALERIE_API_TOKEN (admin),
                              # and VALERIE_LLM_MASTER_KEY to store encrypted keys in the dashboard

# Backend
just install-rtk              # rtk next to the backend, for server-side runs (Apache-2.0 edition)
just backend                  # in memory, http://127.0.0.1:8787 (auto-builds dashboard when stale)
just docker-backend-persist   # or persistent: everything on RustFS in Docker (config/valerie.toml)
just users add you@example.com --name "Your Name" --sdlc-role developer  # account + Core SDLC role
just dashboard-build          # explicitly build crates/dashboard/dist (served by backend at /)

# Each developer
just install-cli
cd ~/my-project && valerie                          # interactive TUI; model governed by dashboard per user's Core SDLC role
valerie doctor                                      # backend, sign-in, SDLC role, governed model, provider keys
valerie doctor --json                               # machine-readable diagnostics (`--local` skips network)
valerie runs list --json | valerie runs follow <id> | valerie usage --json
valerie config show | valerie trust list | valerie completions zsh
valerie logout

# LoCoMo benchmark
just locomo-data                                        # pinned dataset -> data/locomo/
just locomo --retrieval-only                            # recall only, no model calls
just locomo --model anthropic/claude-haiku-5-5 --samples conv-26 --limit 10   # small paid run
just locomo --model google/gemini-3.8-flash --context full   # whole conversation in the prompt
```

If valerie can't reach the backend, sign in or open the session, it doesn't exit. It stays in the
interactive TUI setup flow: `/backend <url>` updates the backend URL (saved atomically to
`config.toml`), `/token` (masked input) or `/login` change the sign-in, `/doctor` runs live
diagnostics, `/status` shows your current configuration, and Enter retries. Models are governed
centrally by admins per Core SDLC Role (`architect`, `developer`, `reviewer`, `security`, `qa`,
`devops`) in the dashboard's **LLM Provider** and **Users** pages, so the CLI cannot override the
model or role.

Inside a session, the full-screen TUI renders live Markdown, paired tool-call/result cards, and
unified `edit_file` diffs. `/` opens the interactive command palette (`/help`, `/status` or
`/cost`, `/verbose`, `/clear` or `/new`, `/doctor`, `/edit` or `Ctrl+G`, `/mouse` or `Alt+M` to
toggle mouse capture for native drag selection, `/exit` or `/quit`). `Shift+Enter`/`Alt+Enter`
inserts a newline, Ctrl-C cancels the running request, PgUp/PgDn or the mouse wheel scroll the
transcript while a turn streams, and `/exit` or Ctrl-D ends the session. The CLI's settings
(`backend_url`, `max_turns`) can go in `~/.config/valerie/config.toml` (managed with
`valerie config show|get|set`); flags and env vars (`VALERIE_BACKEND_URL`, `VALERIE_API_TOKEN`,
`VALERIE_LOG`, `VALERIE_NO_BROWSER`, `VALERIE_HEARTBEAT_SECS`) override them. Trusted folders live
in `trusted.json` (`valerie trust list|revoke`).

`just` with no arguments lists every recipe. Without `just`, the plain commands are in the
`justfile`.

## Docker

`backend`, `context`, `runner`, `cli` and `bench` each have a `crates/<crate>/Dockerfile` (built
from the repo root, all running as nonroot uid `65532` and carrying `LICENSE`/`NOTICE` under
`/usr/share/licenses/valerie/`).
- **The `valerie-context` image** runs on `debian:trixie-slim` with embedded HelixDB `v3.10.1` and
  in-process `Qwen3-Embedding-0.6B` INT8 ONNX. It persists data on RustFS (`valerie-helix` bucket)
  with bounded local NVMe hybrid caches and exposes `/readyz` on `:8789`.
- **The `valerie-runner` image** runs on `debian:trixie-slim` with `sh`, `git` and pinned Apache-2.0
  `rtk` (`v1.4.0`, `--no-default-features`; the build fails if BUSL-1.1 `rtk-engine` enters its
  dependency graph). It executes ephemeral server-side runs with no durable storage and exposes
  `/healthz` on `:8791`.
- **The `valerie-backend` image** runs on `debian:trixie-slim` with the trunk-built dashboard at `/`
  and `/healthz` on `:8787`. In compose it delegates memory to `context` and server-side runs to
  `runner`; it still ships `sh`, `git` and Apache-2.0 `rtk` (with `/usr/share/licenses/rtk/LICENSE`)
  so standalone `docker run` works for local runs too.
- **The `cli` and `bench` images** stay on distroless `cc-debian13:nonroot`.

`deploy/docker-compose.yml` runs the full decoupled stack using prebuilt GHCR images
(`ghcr.io/randiapr/valerie-*:${VALERIE_IMAGE_TAG:-latest}`): RustFS (`rustfs` + `rustfs-init`
creating both `valerie-warehouse` and `valerie-helix`), `context` (`deploy/context.docker.toml`),
`runner`, and `backend` (`deploy/valerie.docker.toml`), plus `bench` behind the `bench` profile.
To build the images from local source instead, use `deploy/docker-compose.local.yml`
(`just docker-up-local`). The CLI stays out of compose: run `valerie` on your machine with
`VALERIE_BACKEND_URL=http://localhost:8787`.

```sh
just docker-up                                  # GHCR images: RustFS, context (:8789), runner, backend + dashboard (:8787)
just docker-up-local                            # build from local source (deploy/docker-compose.local.yml)
just docker-users add you@example.com --name "Your Name" --sdlc-role developer
docker compose -f deploy/docker-compose.yml --env-file .env run --rm bench locomo --retrieval-only
```

What distroless leaves out of the `cli` and `bench` images:
- **No `sh`, `git` or `rtk`.** The CLI image's agent can read and edit files but not run
  commands, and it signs in with `VALERIE_API_TOKEN` because the browser can't reach its
  loopback login callback. Build it with
  `--build-arg RUNTIME_IMAGE=gcr.io/distroless/cc-debian13:debug-nonroot` for a busybox shell.

The containers run as uid 65532, so on Linux hosts the bench's `data/` bind mount needs to be
writable by that user.

## Checks

```sh
just check                    # fmt-check + clippy (host and wasm dashboard, -D warnings) + tests
just ci                       # before pushing: every pull request check (also deny, audit, license headers, changelog), then a summary
just install-hooks            # `git push` runs `just ci` first (`git push --no-verify` skips it)
just test-linux               # the tests on Linux in Docker, like CI (catches what only fails there)
just test-qwen3               # Qwen3-Embedding-0.6B INT8 ONNX end to end (downloads the ~596 MB model once)
just test-rustfs              # catalog, Iceberg and object round trips plus conditional writes; needs `just docker-rustfs-up` (or `native-rustfs`) + VALERIE_S3_* env
```

`crates/dashboard`, `crates/memory`, `crates/context`, `crates/runner` and `crates/bench` are not in
`default-members`, so a plain `cargo build` or `cargo test` at the root skips them. `just check` and
`just test` cover the whole workspace.

`just ci` runs each check even after one fails and ends with a summary. Off Linux it runs the
tests through `just test-linux` when Docker is up, since some failures only show on Linux (its
clock has nanoseconds; macOS's has microseconds). It runs the RustFS round trips only when RustFS
is up, and can't cover the CLI's Windows clippy job, whose dependencies build C code for Windows.

## CI and releases

GitHub Actions (`.github/workflows/`) runs on every pull request to `main`:

- **CI**: `just check` split into jobs (format, workspace clippy and tests, the wasm dashboard),
  the RustFS round trips of `just test-rustfs` against the compose RustFS, and the CLI's clippy
  on macOS and Windows.
- **Changelog**: a PR that changes anything shipped (`crates/`, `Cargo.toml`, `Cargo.lock`,
  `rust-toolchain.toml`; Markdown doesn't count) bumps the one workspace version and adds its
  `## [X.Y.Z]` section to `CHANGELOG.md`. The `skip-changelog` label skips the check.
- **License**: every `crates/**/*.rs` starts with the `.licenserc.yaml` header.
- **Security audit** (also nightly): `cargo audit` for advisories, `cargo deny` for licenses,
  bans and sources (`deny.toml`).

Locally: `just changelog-check`, `just license` (`just license-fix` adds missing headers),
`just audit`, `just deny`.

Every push to `main` maintains a draft GitHub release (`draft-release.yaml`), computing the next
`vX.Y.Z` tag from Conventional Commits since the last `vX.Y.Z` tag (breaking changes bump minor
rather than major while pre-1.0, falling back to `[workspace.package].version` in `Cargo.toml`
before the first release) and listing the commits since that tag. Publishing the draft triggers `publish.yaml`, which builds and pushes the images
`ghcr.io/randiapr/valerie-backend`, `ghcr.io/randiapr/valerie-context`,
`ghcr.io/randiapr/valerie-runner` and `ghcr.io/randiapr/valerie-bench` (linux/amd64 and
linux/arm64) and attaches the `valerie` CLI archives for Linux x86_64, Windows x86_64 and macOS
arm64 (each with a `.sha256`) to that release. A failed publish can be rerun by hand via
`workflow_dispatch` with the published tag.

## Dependencies worth knowing

- **HelixDB `v3.10.1` embedded (git dependency in `valerie-context` only).** The `embedded` feature
  is not published to crates.io, so `crates/context` depends on `HelixDB/helix-db` tag `v3.10.1`
  (and its `HelixDB/slatedb` fork). Upstream `helix-metrics` is replaced via
  `[patch."https://github.com/HelixDB/helix-db.git"]` with a local Apache-2.0 no-op stub
  (`crates/context/helix-metrics-noop`) to keep the workspace strictly Apache-2.0/permissive.
- **rig without the umbrella crate.** `valerie-core` depends on `rig-core` and `rig-agent`
  directly. The `rig` umbrella's optional companions pin a different `ort` than `valerie-memory`'s
  `qwen3` feature (`ort =2.0.0-rc.10`) and break dependency resolution even when disabled.
- **opendal for objects.** `valerie-storage` uses the opendal 0.58 that `iceberg-storage-opendal`
  already brings in. It enables the reqwest HTTP transport explicitly: without it, S3 calls fail
  with "default HTTP transport is not installed".

## Security notes

- **Provider keys live on the backend only.** The CLI holds a valerie token, never a provider
  key. Keys saved through the dashboard **LLM Provider** page are encrypted at rest in
  `<warehouse>/settings/llm.json` with AES-256-GCM (`VALERIE_LLM_MASTER_KEY`, plus optional
  `VALERIE_LLM_MASTER_KEY_PREVIOUS` for zero-downtime rotation via
  `valerie-backend llm rotate-key`; `llm status` and `llm reset-keys` support auditing and
  break-glass recovery). Agent shell commands (local and server-side) run with a scrubbed
  environment, and server-side `rtk` runs with `RTK_TELEMETRY_DISABLED=1`.
- **Auth.** People sign in through the browser with built-in accounts.
  - Passwords are argon2id and tokens are stored as SHA-256 hashes.
  - Login codes are single-use, PKCE-bound, and redirect only to the CLI's loopback port.
  - `VALERIE_API_TOKEN` is a shared admin token. With neither an admin token nor any account,
    auth is off and a warning is logged; the dashboard opens `/setup` to create the first
    administrator (guarded by an atomic initialization sentinel), enabling auth immediately.
  - Dashboard `/api/*` endpoints (runs, usage, users, LLM settings) require both a valid Bearer
    token and an active `tower-sessions` cookie (`valerie.sid`) plus matching `x-csrf-token`
    header (or `?csrf=` on SSE `/events`).
  - Sign-in lockouts are per email and kept in memory.
  - Before exposing the backend beyond a trusted network, put a rate limit in front of
    `/auth/cli/*` and serve it over HTTPS.
- **Who sees what (RBAC).** Any signed-in user (`member`+) can list and view runs and sessions
  live, including what the agent read and the output of its commands, and cancel their own server
  runs. Cancelling other users' runs requires `lead`+, viewing usage analytics requires `head`+,
  and managing users or LLM provider settings requires `admin`. CLI sessions can only be used,
  finished and written to by their own user (or the admin token), and their model is locked
  server-side to the user's governed Core SDLC Role.
- **Shared project memory.**
  - Anyone with an account who knows a project's git origin can read that project's memory.
  - Turns are stored verbatim with secrets masked, but masking is best effort: it knows common
    key and token shapes, private-key blocks, credentials in URLs and `password=`-style values.
  - Recalled notes are shown to the model as context, not instructions, but they are text other
    people wrote, so they are a prompt-injection surface.
  - `valerie-context` enforces single-writer ownership via HelixDB/SlateDB fencing and supports
    horizontal `--mode reader` replicas. The durable records live in the `memories` Iceberg table,
    so a fresh `valerie-context` namespace rebuilds automatically from there.
- **Local sessions run as you.** The agent runs commands in the folder you trusted, with your
  permissions; that is what the trust prompt asks.
- **No sandbox for server-side runs.** When `runner_url` is configured (as in Docker Compose),
  they run in the ephemeral `valerie-runner` worker with no durable storage and a temporary
  workspace removed on exit; otherwise they execute model-chosen shell commands as the backend's
  user. Run the backend/runner in a container or VM per environment, and add per-run container
  isolation before untrusted use.
- **Stored tool output.** The compression engine keeps the original of every tool output it
  shortened on RustFS (`objects/compression/v1/…`), with nothing deleting it. Those originals
  can contain whatever the agent's commands printed, which is the same exposure as `run_events`.
  Set a lifecycle rule on that prefix in RustFS to expire them. `retrieve` serves a session's
  originals only to that session's user.
- **Licensing.**
  - valerie is Apache-2.0 (`LICENSE`, `NOTICE`).
  - The compression engine is valerie's own code. It takes ideas from rtk's engine and proxy,
    but no code: those are BUSL-1.1, which rules out offering them, or anything derived from
    them, as a hosted service.
  - Server-side runs call the `rtk` binary and never link it. The Docker image and
    `just install-rtk` use rtk's Apache-2.0 edition. A default rtk build links its BUSL-1.1
    engine, so don't put one next to a backend you offer to third parties.
- **CLIs from before the compression engine** have no `retrieve` tool. The markers tell their
  model to call a tool it doesn't have, so update every `valerie` along with the backend.

## License

valerie is licensed under the [Apache License, Version 2.0](LICENSE). See [`NOTICE`](NOTICE) for
attribution, including the rtk binary that ships in the backend and runner images.
