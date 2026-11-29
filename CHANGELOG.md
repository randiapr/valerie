# Changelog

All notable changes to valerie are documented in this file. Every crate shares one version, `version`
under `[workspace.package]` in `Cargo.toml`. A pull request that changes what valerie ships bumps it
and adds its section here (the Changelog check). Pushes to `main` draft the next `vX.Y.Z` release
(`.github/workflows/draft-release.yaml`), and publishing that draft builds and attaches the release
images and CLI archives (`.github/workflows/publish.yaml`).

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and valerie adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html)
(pre-1.0: MINOR bumps may include breaking changes).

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
