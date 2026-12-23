# valerie dev tasks. `just` lists them.
#
# Recipes run from the repo root and load .env (git-ignored) when it exists, so API keys and
# RustFS credentials reach the backend, the CLI and the RustFS test without `set -a; . ./.env`.

set dotenv-load

compose := "docker compose -f deploy/docker-compose.yml --env-file .env"
compose_local := "docker compose -f deploy/docker-compose.local.yml --env-file .env"
backend_config := "config/valerie.toml"
locomo_commit := "3eb6f2c585f5e1699204e3c3bdf7adc5c28cb376"
# rtk for server-side runs: the Apache-2.0 edition of this commit (tag v1.4.0). Keep in sync with
# RTK_VERSION / RTK_REV in crates/backend/Dockerfile and crates/runner/Dockerfile.
rtk_rev := "53db0fe8254ac6589b4c7f8ff8e4d00b880a3a56"
locomo_sha256 := "79fa87e90f04081343b8c8debecb80a9a6842b76a7aa537dc9fdf651ea698ff4"

# List recipes
default:
    @just --list --unsorted

# Size limit of Cargo's incremental cache, in GiB. Every native-* recipe checks it first
incremental_limit_gib := "15"

# Delete target/debug/incremental when it is over the limit; Cargo rebuilds it on the next build
[private]
incremental-guard:
    #!/usr/bin/env bash
    set -euo pipefail
    dir="/Users/randiapriansyah/.cargo-target/debug/incremental"
    [[ -d "$dir" ]] || exit 0
    size_kib=$(du -sk "$dir" | cut -f1)
    if (( size_kib > {{incremental_limit_gib}} * 1024 * 1024 )); then
        echo "$dir is $(( size_kib / 1024 / 1024 )) GiB, over {{incremental_limit_gib}} GiB: deleting it" >&2
        rm -rf "$dir"
    fi

# Create .env, config/valerie.toml and config/context.toml from their examples (never overwrites)
[group('setup')]
setup:
    @test -f .env || { cp .env.example .env && echo "created .env: fill in the values"; }
    @test -f {{ backend_config }} || { cp config/valerie.example.toml {{ backend_config }} && echo "created {{ backend_config }}"; }
    @test -f config/context.toml || { cp config/context.example.toml config/context.toml && echo "created config/context.toml"; }

# Format all crates
[group('check')]
fmt:
    cargo fmt --all

# Fail if anything is unformatted
[group('check')]
fmt-check:
    cargo fmt --all --check

# Lint host crates and the wasm dashboard, warnings as errors
[group('check')]
clippy:
    cargo clippy --workspace --all-targets -- -D warnings
    cargo clippy -p valerie-dashboard --target wasm32-unknown-unknown -- -D warnings

# Run tests (whole workspace unless -p is given); args go to cargo, e.g. `just test confines_paths`
[group('check')]
[positional-arguments]
test *args:
    cargo test {{ if args =~ '(^|\s)(-p|--package)(\s|=|$)' { "" } else { "--workspace" } }} "$@"

# Tests on Linux like CI's runner, in Docker (`rust:1.100-trixie`, as the images build), for what only fails there (e.g. Linux clocks have nanoseconds, macOS microseconds); args as for `just test`. The first run builds everything into Docker volumes, later ones reuse them
[group('check')]
[positional-arguments]
test-linux *args:
    docker run --rm -t -v "$PWD:/src" -w /src \
        -v valerie-linux-target:/src/target \
        -v valerie-linux-rustup:/usr/local/rustup \
        -v valerie-linux-cargo-registry:/usr/local/cargo/registry \
        -v valerie-linux-cargo-git:/usr/local/cargo/git \
        -e CARGO_TERM_COLOR=always -e CARGO_PROFILE_DEV_DEBUG=line-tables-only \
        rust:1.100-trixie sh -c 'rustup toolchain install --profile minimal && exec cargo test "$@"' \
        sh {{ if args =~ '(^|\s)(-p|--package)(\s|=|$)' { "" } else { "--workspace" } }} "$@"

# Storage round trips against RustFS: catalog, Iceberg tables, objects, conditional writes and accounts (start it with `just docker-rustfs-up` or `just native-rustfs`)
[group('check')]
test-rustfs:
    #!/usr/bin/env bash
    set -euo pipefail
    export VALERIE_S3_ACCESS_KEY_ID="${VALERIE_S3_ACCESS_KEY_ID:-${RUSTFS_ACCESS_KEY:-}}"
    export VALERIE_S3_SECRET_ACCESS_KEY="${VALERIE_S3_SECRET_ACCESS_KEY:-${RUSTFS_SECRET_KEY:-}}"
    : "${VALERIE_S3_ACCESS_KEY_ID:?set VALERIE_S3_ACCESS_KEY_ID (or RUSTFS_ACCESS_KEY) in .env}"
    : "${VALERIE_S3_SECRET_ACCESS_KEY:?set VALERIE_S3_SECRET_ACCESS_KEY (or RUSTFS_SECRET_KEY) in .env}"
    endpoint="${VALERIE_S3_ENDPOINT:-http://127.0.0.1:9000}"
    if ! curl -fsS "${endpoint%/}/health" >/dev/null 2>&1; then
        echo "RustFS is not reachable at $endpoint (start it with \`just native-rustfs\` or \`just docker-rustfs-up\`)" >&2
        exit 1
    fi
    export VALERIE_TEST_WAREHOUSE="${VALERIE_TEST_WAREHOUSE:-s3://${VALERIE_WAREHOUSE_BUCKET:-valerie-warehouse}/test}"
    cargo test -p valerie-storage -- --ignored rustfs_
    cargo test -p valerie-backend --lib -- --ignored rustfs_round_trip

# Downloads the ~596 MB Qwen3-Embedding-0.6B INT8 ONNX model once.
# Qwen3-Embedding-0.6B end-to-end test in valerie-memory
[group('check')]
test-qwen3:
    cargo test -p valerie-memory --features qwen3 -- --ignored

# fmt-check, clippy and tests: the full gate
[group('check')]
check: fmt-check clippy test

# Known vulnerabilities in Cargo.lock, like the audit workflow (requires cargo-audit: cargo install cargo-audit --locked)
[group('check')]
[positional-arguments]
audit *args:
    cargo audit "$@"

# Dependency licenses, bans and sources (permissive licenses only, no wildcard versions, crates.io + HelixDB git deps; see deny.toml; requires cargo-deny: cargo install cargo-deny --locked)
[group('check')]
deny:
    cargo deny check licenses bans sources

# Check upgradable direct Cargo dependencies across the workspace without editing manifests (requires cargo-edit: cargo install cargo-edit --locked)
[group('check')]
[positional-arguments]
outdated *args:
    #!/usr/bin/env bash
    set -euo pipefail
    if ! command -v cargo-upgrade >/dev/null 2>&1; then
        echo "cargo-upgrade is not installed (install with \`cargo install cargo-edit --locked\`)" >&2
        exit 1
    fi
    exec cargo upgrade --dry-run --incompatible --recursive=false "$@"

# Every Rust source file has the license header from .licenserc.yaml (installs license-eye with `go install` if missing, needs Go)
[group('check')]
license: (_license-eye "header" "check")

# Add the license header to files missing it (same tool as `just license`)
[group('check')]
license-fix: (_license-eye "header" "fix")

# The pull request Changelog check against a base ref: anything shipped changed needs a workspace version bump and its CHANGELOG.md section
[group('check')]
changelog-check base="origin/main":
    .github/scripts/check-changelog.sh {{ base }}

# Before pushing: every check a pull request runs (CI, Security audit, Changelog, License header), cheapest first, each one even after another fails, then a summary
[group('check')]
ci base="origin/main":
    #!/usr/bin/env bash
    set -uo pipefail
    base="{{ base }}"
    # The Changelog check diffs against the base branch, so compare with its latest commit.
    if [[ "$base" == origin/* ]]; then
        git fetch -q origin "${base#origin/}" ||
            echo "warning: couldn't fetch $base; comparing with the last fetched one" >&2
    fi
    results=()
    failed=0
    run() {
        local name=$1 start=$SECONDS
        shift
        printf '\n==> %s: %s\n' "$name" "$*"
        if "$@"; then
            results+=("ok    $name ($((SECONDS - start))s)")
        else
            results+=("FAIL  $name ($((SECONDS - start))s)")
            failed=1
        fi
    }
    run fmt cargo fmt --all --check
    run license just license
    run changelog just changelog-check "$base"
    run deny just deny
    run audit just audit
    run clippy just clippy
    # CI tests on Linux; on another host, tests that only fail there pass here.
    if [[ "$(uname -s)" == Linux ]]; then
        run test cargo test --workspace
    elif docker info >/dev/null 2>&1; then
        run test-linux just test-linux
    else
        run "test (on $(uname -s); start Docker to test on Linux like CI)" cargo test --workspace
    fi
    # The ignored RustFS round trips (CI's integration job) need RustFS and its credentials.
    s3_key="${VALERIE_S3_ACCESS_KEY_ID:-${RUSTFS_ACCESS_KEY:-}}"
    s3_secret="${VALERIE_S3_SECRET_ACCESS_KEY:-${RUSTFS_SECRET_KEY:-}}"
    if [[ -n "$s3_key" && -n "$s3_secret" ]] && curl -fsS http://127.0.0.1:9000/health >/dev/null 2>&1; then
        run rustfs just test-rustfs
    else
        results+=("skip  rustfs (start RustFS with \`just native-rustfs\` or \`just docker-rustfs-up\`, set VALERIE_S3_* or RUSTFS_* in .env)")
    fi
    # The CLI's Windows lint (CI's windows-latest job) needs a Windows host: its rustls
    # dependency builds C code, so it can't be cross-checked from macOS or Linux.
    printf '\n==> summary (not covered here: clippy for the CLI on Windows)\n'
    printf '  %s\n' "${results[@]}"
    if (( failed )); then
        echo "A check above failed; the pull request would fail it too." >&2
        exit 1
    fi

# Run `just ci` before every `git push` (a pre-push hook in .git/hooks; `git push --no-verify` skips it once)
[group('check')]
install-hooks:
    #!/usr/bin/env bash
    set -euo pipefail
    hook="$(git rev-parse --git-path hooks)/pre-push"
    if [[ -e "$hook" ]] && ! grep -q 'installed by `just install-hooks`' "$hook"; then
        echo "$hook exists and wasn't installed by this recipe; leaving it alone" >&2
        exit 1
    fi
    printf '%s\n' '#!/bin/sh' \
        '# installed by `just install-hooks`: the pull request checks, before anything is pushed' \
        'exec just ci' > "$hook"
    chmod +x "$hook"
    echo "installed $hook: \`git push\` runs \`just ci\` first"

_license-eye *args:
    #!/usr/bin/env bash
    set -euo pipefail
    if ! command -v license-eye >/dev/null 2>&1; then
        command -v go >/dev/null 2>&1 || { echo "license-eye is not installed and Go is needed to install it (https://go.dev/dl/)" >&2; exit 1; }
        echo "license-eye not found, installing it with go install"
        go install github.com/apache/skywalking-eyes/cmd/license-eye@latest
        # go install drops the binary in GOBIN, else GOPATH/bin, which may not be on PATH
        bin=$(go env GOBIN)
        [ -n "$bin" ] || bin=$(go env GOPATH)/bin
        export PATH="$bin:$PATH"
    fi
    license-eye {{ args }}

# Backend with in-memory storage (lost on restart) on :8787
[group('run')]
backend: _ensure-dashboard
    cargo run -p valerie-backend

# Accounts for `valerie login` (stored on RustFS via config/valerie.toml): `just users add you@example.com --name You`
[group('run')]
[positional-arguments]
users *args:
    #!/usr/bin/env bash
    set -euo pipefail
    [[ -n "${VALERIE_S3_ACCESS_KEY_ID:-}" || -z "${RUSTFS_ACCESS_KEY:-}" ]] || export VALERIE_S3_ACCESS_KEY_ID="$RUSTFS_ACCESS_KEY"
    [[ -n "${VALERIE_S3_SECRET_ACCESS_KEY:-}" || -z "${RUSTFS_SECRET_KEY:-}" ]] || export VALERIE_S3_SECRET_ACCESS_KEY="$RUSTFS_SECRET_KEY"
    config=()
    [[ -f {{ backend_config }} ]] && config=(--config {{ backend_config }})
    exec cargo run -q -p valerie-backend -- "${config[@]}" users "$@"

# Run the CLI from source: `just cli` (interactive session in the repo root), `just cli runs list`
[group('run')]
[positional-arguments]
cli *args:
    cargo run -q -p valerie-cli -- "$@"

# Built in the workspace like the Docker image, not with `cargo install --path`: that resolves the
# CLI alone, so it warns that workspace patches are unused and that rust-toolchain.toml
# overrides the toolchain.
# Install the `valerie` binary into ~/.cargo/bin (or $CARGO_INSTALL_ROOT/bin)
[group('run')]
install-cli:
    #!/usr/bin/env bash
    set -euo pipefail
    cargo build --release --locked -p valerie-cli
    bin="${CARGO_INSTALL_ROOT:-${CARGO_HOME:-$HOME/.cargo}}/bin"
    mkdir -p "$bin"
    # `install` writes a new file: overwriting the binary of a running `valerie` in place makes
    # macOS kill it (its code signature no longer matches).
    install -m 0755 "${CARGO_TARGET_DIR:-target}/release/valerie" "$bin/valerie"
    echo "installed $bin/valerie"

# Install `rtk` into ~/.cargo/bin for the backend's server-side runs: the Apache-2.0 edition (no BUSL engine), pinned like the Docker image
[group('run')]
install-rtk:
    cargo install --locked --git https://github.com/rtk-ai/rtk --rev {{ rtk_rev }} rtk --no-default-features
    rtk --version

# Build the dashboard into crates/dashboard/dist (the backend serves it at /)
[group('dashboard')]
[working-directory('crates/dashboard')]
dashboard-build:
    rm -rf dist/.stage
    trunk build --release

# Rebuild crates/dashboard/dist automatically when missing or older than dashboard/types sources
[private]
_ensure-dashboard:
    #!/usr/bin/env bash
    set -euo pipefail
    [[ "${VALERIE_SKIP_DASHBOARD_BUILD:-0}" != "1" ]] || exit 0
    stamp="crates/dashboard/dist/index.html"
    stale=0
    if [[ ! -f "$stamp" || -d crates/dashboard/dist/.stage ]]; then
        stale=1
    elif [[ -n "$(find \
        crates/dashboard/src \
        crates/dashboard/assets \
        crates/dashboard/index.html \
        crates/dashboard/Trunk.toml \
        crates/dashboard/Cargo.toml \
        crates/types/src \
        crates/types/Cargo.toml \
        Cargo.toml \
        Cargo.lock \
        -type f -newer "$stamp" 2>/dev/null)" ]]; then
        stale=1
    fi
    if (( stale )); then
        if ! command -v trunk >/dev/null 2>&1; then
            echo "warning: crates/dashboard/dist is missing or stale and \`trunk\` is not installed (run \`cargo install trunk --locked\`)" >&2
            exit 0
        fi
        echo "dashboard bundle is missing or stale; running \`just dashboard-build\`..." >&2
        just dashboard-build
    fi

# Dashboard dev server on :8788, proxying /api to the backend on :8787
[group('dashboard')]
[working-directory('crates/dashboard')]
dashboard-serve:
    trunk serve

# Each crate on the host, no Docker. Binaries run with your args; library crates have
# nothing to run, so their recipe runs their tests (args are test filters / cargo flags).
# native-rustfs replaces `just docker-rustfs-up` for a stack with no Docker at all: start it in one
# terminal, then `just native-backend --config config/valerie.toml` in another.

# valerie-context from source (embedded HelixDB v3.10.1 + Qwen3-Embedding-0.6B): `just native-context --config config/context.toml`
[group('native')]
[positional-arguments]
native-context *args: incremental-guard
    #!/usr/bin/env bash
    set -euo pipefail
    [[ -n "${AWS_ACCESS_KEY_ID:-}" || -z "${VALERIE_S3_ACCESS_KEY_ID:-${RUSTFS_ACCESS_KEY:-}}" ]] || export AWS_ACCESS_KEY_ID="${VALERIE_S3_ACCESS_KEY_ID:-$RUSTFS_ACCESS_KEY}"
    [[ -n "${AWS_SECRET_ACCESS_KEY:-}" || -z "${VALERIE_S3_SECRET_ACCESS_KEY:-${RUSTFS_SECRET_KEY:-}}" ]] || export AWS_SECRET_ACCESS_KEY="${VALERIE_S3_SECRET_ACCESS_KEY:-$RUSTFS_SECRET_KEY}"
    export AWS_VIRTUAL_HOSTED_STYLE_REQUEST="${AWS_VIRTUAL_HOSTED_STYLE_REQUEST:-false}"
    export HELIX_TELEMETRY_LEVEL="${HELIX_TELEMETRY_LEVEL:-off}"
    export DO_NOT_TRACK="${DO_NOT_TRACK:-1}"
    exec cargo run -p valerie-context -- "$@"

# valerie-runner from source (ephemeral compute worker for server-side runs): `just native-runner`
[group('native')]
[positional-arguments]
native-runner *args: incremental-guard
    cargo run -p valerie-runner -- "$@"

# valerie-backend from source (in memory unless given a config): `just native-backend --config config/valerie.toml`
[group('native')]
[positional-arguments]
native-backend *args: incremental-guard
    #!/usr/bin/env bash
    set -euo pipefail
    is_cli_subcommand=0
    for arg in "$@"; do
        case "$arg" in
            users|tokens|llm|help|-h|--help|-V|--version) is_cli_subcommand=1; break ;;
        esac
    done
    if (( ! is_cli_subcommand )); then
        just _ensure-dashboard
    fi
    [[ -n "${VALERIE_S3_ACCESS_KEY_ID:-}" || -z "${RUSTFS_ACCESS_KEY:-}" ]] || export VALERIE_S3_ACCESS_KEY_ID="$RUSTFS_ACCESS_KEY"
    [[ -n "${VALERIE_S3_SECRET_ACCESS_KEY:-}" || -z "${RUSTFS_SECRET_KEY:-}" ]] || export VALERIE_S3_SECRET_ACCESS_KEY="$RUSTFS_SECRET_KEY"
    exec cargo run -p valerie-backend -- "$@"

# valerie (the CLI) from source: `just native-cli`, `just native-cli runs list`
[group('native')]
[positional-arguments]
native-cli *args: incremental-guard
    cargo run -q -p valerie-cli -- "$@"

# valerie-bench in release mode: `just native-bench locomo --retrieval-only`
[group('native')]
[positional-arguments]
native-bench *args: incremental-guard
    cargo run -q --release -p valerie-bench -- "$@"

# Dashboard (wasm) via trunk on :8788, proxying /api to :8787: `just native-dashboard --open`
[group('native')]
[positional-arguments]
[working-directory('crates/dashboard')]
native-dashboard *args: incremental-guard
    trunk serve "$@"

# RustFS without Docker (`brew install rustfs rc`), data in data/rustfs: S3 :9000, console :9001, makes the warehouse bucket; Ctrl-C stops it
[group('native')]
native-rustfs: _require-env incremental-guard
    #!/usr/bin/env bash
    set -euo pipefail
    : "${RUSTFS_ACCESS_KEY:?set RUSTFS_ACCESS_KEY in .env}" "${RUSTFS_SECRET_KEY:?set RUSTFS_SECRET_KEY in .env}"
    if curl -fsS http://127.0.0.1:9000/health >/dev/null 2>&1; then
        echo 'something already serves :9000 (Docker RustFS? `just docker-rustfs-down`)' >&2; exit 1
    fi
    mkdir -p data/rustfs
    RUSTFS_ADDRESS=127.0.0.1:9000 RUSTFS_CONSOLE_ADDRESS=127.0.0.1:9001 RUSTFS_CONSOLE_ENABLE=true \
        RUSTFS_OBS_LOGGER_LEVEL=warn rustfs server data/rustfs &
    pid=$!
    # rc keeps aliases (with the secret) in its config dir: use a throwaway one, not ~/.config.
    export RC_CONFIG_DIR="$(mktemp -d)"
    trap 'rm -rf "$RC_CONFIG_DIR"; kill "$pid" 2>/dev/null || true; wait "$pid" 2>/dev/null || true' EXIT
    until curl -fsS http://127.0.0.1:9000/health >/dev/null 2>&1; do
        kill -0 "$pid" 2>/dev/null || { echo 'rustfs exited before it became healthy' >&2; exit 1; }
        sleep 0.5
    done
    rc alias set valerie http://127.0.0.1:9000 "$RUSTFS_ACCESS_KEY" "$RUSTFS_SECRET_KEY" >/dev/null
    rc bucket create --ignore-existing "valerie/${VALERIE_WAREHOUSE_BUCKET:-valerie-warehouse}"
    rc bucket create --ignore-existing "valerie/${VALERIE_HELIX_BUCKET:-valerie-helix}"
    echo 'RustFS: S3 http://localhost:9000, console http://localhost:9001 (Ctrl-C stops it)'
    wait "$pid"

# valerie-core tests (agent runtime, tools, rtk, pricing)
[group('native')]
[positional-arguments]
native-core *args: incremental-guard
    cargo test -p valerie-core "$@"

# valerie-types tests, with id generation (`gen`) on as core and backend build it
[group('native')]
[positional-arguments]
native-types *args: incremental-guard
    cargo test -p valerie-types --features gen "$@"

# valerie-storage tests (catalog, Iceberg tables, objects; RustFS ones are `just test-rustfs`)
[group('native')]
[positional-arguments]
native-storage *args: incremental-guard
    cargo test -p valerie-storage "$@"

# valerie-compression tests (engine, dialects, retrieve)
[group('native')]
[positional-arguments]
native-compression *args: incremental-guard
    cargo test -p valerie-compression "$@"

# valerie-memory tests (Qwen3 ONNX end-to-end is `just test-qwen3`)
[group('native')]
[positional-arguments]
native-memory *args: incremental-guard
    cargo test -p valerie-memory --features qwen3,remote "$@"

# Start everything in Docker using prebuilt GHCR images: RustFS, context (:8789), runner, and backend + dashboard (:8787)
[group('docker')]
docker-up: _require-env
    {{ compose }} up -d

# Build from local source and start everything in Docker (deploy/docker-compose.local.yml)
[group('docker')]
docker-up-local: _require-env
    {{ compose_local }} up -d --build

# Accounts on the Docker backend: `just docker-users add you@example.com --name You`
[group('docker')]
[positional-arguments]
docker-users *args: _require-env
    {{ compose }} run --rm backend users "$@"

# Start RustFS + the dedicated `valerie-context` service in Docker (:8789) using prebuilt GHCR images
[group('docker')]
docker-context-up: docker-rustfs-up
    {{ compose }} up -d context

# Build from local source and start RustFS + `valerie-context` in Docker (:8789)
[group('docker')]
docker-context-up-local: docker-rustfs-up
    {{ compose_local }} up -d --build context

# Start only RustFS in Docker and wait for the warehouse bucket (S3 :9000, console :9001)
[group('docker')]
docker-rustfs-up: _require-env
    {{ compose }} up -d rustfs rustfs-init
    {{ compose }} wait rustfs-init

# Backend on the host with everything on RustFS (catalog, tables, objects); starts Docker RustFS first
[group('docker')]
docker-backend-persist: docker-rustfs-up _ensure-dashboard
    #!/usr/bin/env bash
    set -euo pipefail
    test -f {{ backend_config }} || { echo '{{ backend_config }} missing: run `just setup`' >&2; exit 1; }
    [[ -n "${VALERIE_S3_ACCESS_KEY_ID:-}" || -z "${RUSTFS_ACCESS_KEY:-}" ]] || export VALERIE_S3_ACCESS_KEY_ID="$RUSTFS_ACCESS_KEY"
    [[ -n "${VALERIE_S3_SECRET_ACCESS_KEY:-}" || -z "${RUSTFS_SECRET_KEY:-}" ]] || export VALERIE_S3_SECRET_ACCESS_KEY="$RUSTFS_SECRET_KEY"
    exec cargo run -p valerie-backend -- --config {{ backend_config }}

# Follow the Docker RustFS logs
[group('docker')]
docker-rustfs-logs: _require-env
    {{ compose }} logs -f rustfs

# Stop the compose stack, RustFS and any Docker backend/dashboard (data stays in the volumes)
[group('docker')]
docker-rustfs-down: _require-env
    {{ compose }} down

# Download the pinned LoCoMo dataset to data/locomo/locomo10.json and check its SHA-256
[group('bench')]
locomo-data:
    mkdir -p data/locomo
    curl -fsSL -o data/locomo/locomo10.json https://raw.githubusercontent.com/snap-research/locomo/{{ locomo_commit }}/data/locomo10.json
    echo "{{ locomo_sha256 }}  data/locomo/locomo10.json" | { sha256sum -c - 2>/dev/null || shasum -a 256 -c -; }

# LoCoMo QA benchmark: `just locomo --retrieval-only`, `just locomo --model openai/gpt-5.5`
[group('bench')]
[positional-arguments]
locomo *args:
    cargo run -q --release -p valerie-bench -- locomo "$@"

_require-env:
    @test -f .env || { echo '.env missing: run `just setup`, then fill it in' >&2; exit 1; }
