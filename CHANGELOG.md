# Changelog

All notable changes to valerie are documented in this file. Every crate shares one version, `version`
under `[workspace.package]` in `Cargo.toml`. A pull request that changes what valerie ships bumps it
and adds its section here (the Changelog check). Pushes to `main` draft the next `vX.Y.Z` release
(`.github/workflows/draft-release.yaml`), and publishing that draft builds and attaches the release
images and CLI archives (`.github/workflows/publish.yaml`).

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and valerie adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html)
(pre-1.0: MINOR bumps may include breaking changes).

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
