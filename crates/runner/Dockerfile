# syntax=docker/dockerfile:1.7
#
# valerie-runner: ephemeral compute worker for decoupled server-side agent runs (`sh`, `git` and
# Apache-2.0 `rtk`, with no durable storage). Build from the repo root:
#
#   docker build -f crates/runner/Dockerfile -t valerie-runner .
#   docker run --rm -p 8791:8791 valerie-runner
#
# rtk is built from the same pinned commit as crates/backend/Dockerfile (`--no-default-features`,
# Apache-2.0 edition without rtk's BUSL-1.1 engine). Its license ships at
# /usr/share/licenses/rtk/LICENSE; see NOTICE.

ARG RUST_IMAGE=rust:1.100-trixie
ARG RUNTIME_IMAGE=debian:trixie-slim
ARG RTK_VERSION=v1.4.0
ARG RTK_REV=53db0fe8254ac6589b4c7f8ff8e4d00b880a3a56

FROM ${RUST_IMAGE} AS build
WORKDIR /src
COPY . .
# target/ is a cache mount shared with the other images, so the binary is copied out in the same
# step.
RUN --mount=type=cache,id=valerie-cargo-registry,target=/usr/local/cargo/registry \
    --mount=type=cache,id=valerie-cargo-git,target=/usr/local/cargo/git \
    --mount=type=cache,id=valerie-target,target=/src/target,sharing=locked \
    cargo build --release --locked -p valerie-runner \
 && install -D target/release/valerie-runner /out/valerie-runner
# Created here so the ephemeral workspaces directory is owned by nonroot (65532:65532).
RUN install -d -o 65532 -g 65532 /out/workspaces

# rtk, the Apache-2.0 edition. The build fails if rtk-engine (BUSL-1.1) is back in its graph.
# Based on `build`, so it compiles after valerie-runner rather than in parallel.
FROM build AS rtk
ARG RTK_VERSION
ARG RTK_REV
RUN git clone --quiet --depth 1 --branch "${RTK_VERSION}" https://github.com/rtk-ai/rtk.git /rtk \
 && test "$(git -C /rtk rev-parse HEAD)" = "${RTK_REV}"
WORKDIR /rtk
RUN --mount=type=cache,id=valerie-cargo-registry,target=/usr/local/cargo/registry \
    --mount=type=cache,id=valerie-cargo-git,target=/usr/local/cargo/git \
    --mount=type=cache,id=valerie-rtk-target,target=/rtk/target,sharing=locked \
    cargo tree --locked -p rtk --no-default-features -e normal --prefix none > /tmp/rtk-deps \
 && ! grep -q '^rtk-engine ' /tmp/rtk-deps \
 && cargo build --release --locked -p rtk --no-default-features \
 && install -D target/release/rtk /out/rtk \
 && install -D -m 0644 LICENSE /out/licenses/rtk/LICENSE

FROM ${RUNTIME_IMAGE}
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates curl git \
 && rm -rf /var/lib/apt/lists/* \
 && groupadd --gid 65532 nonroot \
 && useradd --uid 65532 --gid 65532 --home-dir /home/nonroot --create-home \
      --shell /usr/sbin/nologin nonroot

COPY --from=rtk /out/rtk /usr/local/bin/rtk
COPY --from=rtk /out/licenses/rtk/LICENSE /usr/share/licenses/rtk/LICENSE
COPY LICENSE NOTICE /usr/share/licenses/valerie/
COPY --from=build /out/valerie-runner /usr/local/bin/valerie-runner
COPY --from=build --chown=65532:65532 /out/workspaces /tmp/valerie-workspaces

ENV VALERIE_RUNNER_LISTEN=0.0.0.0:8791 \
    VALERIE_RUNNER_WORK_DIR=/tmp/valerie-workspaces \
    HOME=/home/nonroot \
    RTK_TELEMETRY_DISABLED=1 \
    RUST_LOG=valerie_runner=info
USER 65532:65532
EXPOSE 8791
ENTRYPOINT ["/usr/local/bin/valerie-runner"]
