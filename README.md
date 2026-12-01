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
  backend/    valerie-backend    axum API, model gateway, accounts, project memory, its Iceberg tables
  cli/        valerie-cli        `valerie` binary: interactive sessions, login, run history
  dashboard/  valerie-dashboard  Leptos CSR web UI (trunk), served by the backend
  memory/     valerie-memory     long-term memory trait + memvid backend
  bench/      valerie-bench      `valerie-bench` binary: LoCoMo long-term memory benchmark
deploy/       docker-compose (RustFS, backend with the dashboard, bench) and its backend config
config/       example backend config
docs/         test reports
justfile      dev tasks (`just` lists them)
```

## A session, step by step

```
$ cd my-project && valerie
  1. signed in?  no → browser sign-in (built-in accounts) → token stored in ~/.config/valerie
  2. trust this folder? [y/N]   (asked once per folder; nothing is read before a yes)
  3. > a request in plain English
       recall: notes from earlier sessions on this project → a <memory> block before it
       agent loop, in this terminal: tools act on this folder
       model calls → backend gateway (compresses tool output) → Anthropic (claude-*)
                                                               → Google    (gemini-*)
       events → the dashboard and `valerie runs follow`, live; the turn → project memory
  4. /exit (or Ctrl-D): the session is recorded with its status, usage, cost and savings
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
- **Accounts**: built-in accounts on the backend (`just users add`).
  - `valerie` signs in through the browser: a PKCE-bound one-time code is redirected to the CLI
    on loopback, and the CLI trades it for a 90-day token.
  - `valerie logout` revokes the token.
- **Project memory**: one memory per git project (the normalized `origin`, so every clone
  shares it), shared by everyone who works on it through this backend.
  - A folder without a git origin gets a memory private to its user.
  - Before each turn, notes recalled from earlier sessions go in front of the user's message.
    After it, the turn is stored verbatim: what the user typed and the final reply, with
    recognizable secrets masked.
  - It's memvid, hybrid retrieval, top 5: the configuration the LoCoMo benchmark below measures.
- **Live sessions**: the CLI uploads its agent events in batches.
  - The dashboard and `valerie runs follow` show a session as it happens, and the run history
    keeps it.
  - CLI sessions survive a backend restart: open sessions resume with their history.
- **Server-side runs**: `POST /api/runs` (or the dashboard's form) runs the agent on the backend
  in `data/workspaces/<run_id>`, optionally cloning a repo first, with local rtk.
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
<warehouse>/auth/                                 accounts, CLI tokens and one-time login codes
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
(`schema.rs`, `codec.rs`, `reader.rs`, and `store.rs` with `IcebergStore`, the `RunStore`
implementation).

Writes are batched: a table commits at 5k rows, after 10s, or when a run or session ends.
Active runs and open sessions are served from memory, so the dashboard never waits on a commit.

**Project memory is stored in Iceberg and indexed locally.**
- Every memory record goes to the `memories` table, which lives on RustFS with the others.
- The memvid search index (`<data_dir>/memory`, mode 0700, one `.mv2` file per project) can
  be rebuilt from that table.
- The first time a project's memory is opened, the backend rebuilds the index when it is
  missing (a lost disk, a new machine), unusable (a memvid format or model change) or behind
  (a crash between commits).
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

The memvid backend retrieves with memvid's hybrid search: tantivy BM25 plus HNSW over local
`bge-small-en-v1.5` embeddings, fused by reciprocal rank. The model is pinned to one Hugging
Face revision, SHA-256 checked, and downloaded (134 MB) into memvid's model cache on first use.

**Baseline so far:** memvid hybrid retrieval over dialogs, top 5, reaches **50.8% evidence
recall**. By category: single-hop 60.6%, multi-hop 31.3%, temporal 65.6%, open-domain 34.6%,
adversarial 37.2%. No LLM-scored run has been made yet.

## Quick start

Requirements:
- Rust 1.100 (pinned in `rust-toolchain.toml`), and [`just`](https://github.com/casey/just).
- On the backend: `rtk` on PATH, for server-side runs only (the gateway's compression is built
  in). `just install-rtk` installs the pinned Apache-2.0 edition; the Docker image ships it.
- `trunk` for the dashboard.
- Docker for RustFS.
- The build downloads ONNX Runtime (via `ort`, for memvid). The backend's first start downloads
  the 134 MB embedding model.

```sh
just setup                    # .env and config/valerie.toml; then fill in .env:
                              # ANTHROPIC_API_KEY and/or GEMINI_API_KEY, VALERIE_API_TOKEN (admin)

# Backend
just install-rtk              # rtk next to the backend, for server-side runs (Apache-2.0 edition)
just backend                  # in memory, http://127.0.0.1:8787
just docker-backend-persist   # or persistent: everything on RustFS in Docker (config/valerie.toml)
just users add you@example.com --name "Your Name"     # an account to sign in with
just dashboard-build          # the backend serves it at /

# Each developer
just install-cli
cd ~/my-project && valerie                          # signs in through the browser the first time
valerie --model gemini-3.5-flash-lite               # any allowed claude-* or gemini-* model
valerie doctor                                      # backend, sign-in, provider keys
valerie runs list | valerie runs follow <id> | valerie usage
valerie logout

# LoCoMo benchmark
just locomo-data                                        # pinned dataset -> data/locomo/
just locomo --retrieval-only                            # recall only, no model calls
just locomo --model anthropic/claude-haiku-5-5 --samples conv-26 --limit 10   # small paid run
just locomo --model google/gemini-3.8-flash --context full   # whole conversation in the prompt
```

If valerie can't reach the backend, sign in or open the session, it doesn't exit. It shows why at a
`setup>` prompt: `/backend <url>` and `/model <id>` change those settings (and save them to
`config.toml`), `/token <token>` or `/login` change the sign-in, `/doctor` checks the backend,
`/status` shows what it's using, and Enter tries again.

Inside a session, `/help` lists the commands, Ctrl-C cancels the running request, and `/exit` or
Ctrl-D ends the session. The CLI's settings (`backend_url`, `model`, `max_turns`) can go in
`~/.config/valerie/config.toml`; flags and `VALERIE_BACKEND_URL` override them.

`just` with no arguments lists every recipe. Without `just`, the plain commands are in the
`justfile`.

## Docker

`backend`, `cli` and `bench` each have a `crates/<crate>/Dockerfile` (built from the repo root).
- **The backend image** runs on `debian:trixie-slim` with `sh`, `git` and `rtk`, which is what
  server-side runs need next to the backend. rtk is built from a pinned commit (`v1.3.0`) as its
  Apache-2.0 edition (`--no-default-features`); the build fails if rtk's BUSL-1.1 engine comes
  back into its dependency graph. rtk's license is at `/usr/share/licenses/rtk/LICENSE` in the
  image, and valerie's `LICENSE` and `NOTICE` are next to it.
- **The backend image also builds the dashboard** with trunk and serves it at `/`, since the
  dashboard calls relative `/api` URLs.
- **The `cli` and `bench` images** stay on distroless `cc-debian13:nonroot`.

 `deploy/docker-compose.yml`
runs the backend (configured by `deploy/valerie.docker.toml`) next to RustFS, plus the bench as
an on-demand `run`. The backend calls Anthropic and Google directly and keeps the originals of
compressed tool output on RustFS. The CLI stays out of compose: run `valerie` on your machine
with `VALERIE_BACKEND_URL=http://localhost:8787`.

```sh
just docker-up                                  # RustFS, backend + dashboard on :8787
just docker-users add you@example.com --name "Your Name"
docker compose -f deploy/docker-compose.yml --env-file .env run --rm bench locomo --retrieval-only
```

What distroless leaves out of the `cli` and `bench` images:
- **No `sh`, `git` or `rtk`.** The CLI image's agent can read and edit files but not run
  commands, and it signs in with `VALERIE_API_TOKEN` because the browser can't reach its
  loopback login callback. Build it with
  `--build-arg RUNTIME_IMAGE=gcr.io/distroless/cc-debian13:debug-nonroot` for a busybox shell.
- **No healthcheck** on the backend either: its image has a shell but no curl.

The containers run as uid 65532, so on Linux hosts the bench's `data/` bind mount needs to be
writable by that user.

## Checks

```sh
just check                    # fmt-check + clippy (host and wasm dashboard, -D warnings) + tests
just ci                       # before pushing: every pull request check (also deny, audit, license headers, changelog), then a summary
just install-hooks            # `git push` runs `just ci` first (`git push --no-verify` skips it)
just test-linux               # the tests on Linux in Docker, like CI (catches what only fails there)
just test-memvid              # memvid end to end (downloads the embedding model once)
just test-rustfs              # catalog, Iceberg and object round trips plus conditional writes; needs `just docker-rustfs-up` (or `native-rustfs`) + VALERIE_S3_* env
```

`crates/dashboard`, `crates/memory` and `crates/bench` are not in `default-members`, so a plain
`cargo build` or `cargo test` at the root skips them. `just check` and `just test` cover the
whole workspace.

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
`vX.Y.Z` tag from Conventional Commits since the last `vX.Y.Z` tag (falling back to
`[workspace.package].version` in `Cargo.toml` before the first release) and listing the commits
since that tag. Publishing the draft triggers `publish.yaml`, which builds and pushes the images
`ghcr.io/randiapr/valerie-backend` and `ghcr.io/randiapr/valerie-bench` (linux/amd64 and
linux/arm64) and attaches the `valerie` CLI archives for Linux x86_64, Windows x86_64 and macOS
arm64 (each with a `.sha256`) to that release. A failed publish can be rerun by hand via
`workflow_dispatch` with the published tag.

## Dependencies worth knowing

- **memvid-core is patched.** `[patch.crates-io]` in `Cargo.toml` points it at
  [`randiapr/memvid@ff9e6c47`](https://github.com/randiapr/memvid/tree/fix/tantivy-lex-fallback-guard):
  release 2.0.140 plus a fix for `LexNotEnabled` errors from unguarded fallbacks in its Tantivy
  search. Stock 2.0.140 hit that error on 2.4% of LoCoMo questions. Drop the patch once upstream
  ships a fix.
- **rig without the umbrella crate.** `valerie-core` depends on `rig-core` and `rig-agent`
  directly. The `rig` umbrella's optional companions pin a different `ort` than memvid-core and
  break dependency resolution even when disabled.
- **opendal for objects.** `valerie-storage` uses the opendal 0.58 that `iceberg-storage-opendal`
  already brings in. It enables the reqwest HTTP transport explicitly: without it, S3 calls fail
  with "default HTTP transport is not installed".

## Security notes

- **Provider keys live on the backend only.** The CLI holds a valerie token, never a provider
  key. Agent shell commands (local and server-side) run with a scrubbed environment.
- **Auth.** People sign in through the browser with built-in accounts.
  - Passwords are argon2id and tokens are stored as SHA-256 hashes.
  - Login codes are single-use, PKCE-bound, and redirect only to the CLI's loopback port.
  - `VALERIE_API_TOKEN` is a shared admin token. With neither an admin token nor any account,
    auth is off and a warning is logged.
  - Sign-in lockouts are per email and kept in memory.
  - Before exposing the backend beyond a trusted network, put a rate limit in front of
    `/auth/cli/*` and serve it over HTTPS.
- **Who sees what.** Any signed-in user can list every run and session and watch any of them
  live, including what the agent read and the output of its commands. Sessions can only be used,
  finished and written to by their own user (or the admin token).
- **Shared project memory.**
  - Anyone with an account who knows a project's git origin can read that project's memory.
  - Turns are stored verbatim with secrets masked, but masking is best effort: it knows common
    key and token shapes, private-key blocks, credentials in URLs and `password=`-style values.
  - Recalled notes are shown to the model as context, not instructions, but they are text other
    people wrote, so they are a prompt-injection surface.
  - memvid locks its files, so one backend process serves a memory directory. The records
    themselves are in the `memories` table, so a replacement backend rebuilds the index from
    there.
- **Local sessions run as you.** The agent runs commands in the folder you trusted, with your
  permissions; that is what the trust prompt asks.
- **No sandbox for server-side runs.** They execute model-chosen shell commands as the backend's
  user. Run the backend in a container or VM per environment, and add per-run container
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
attribution, including the rtk binary that ships in the backend image.
