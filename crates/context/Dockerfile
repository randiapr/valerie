# syntax=docker/dockerfile:1.7
#
# valerie-context: dedicated memory and unified SDLC context service running embedded HelixDB
# v3.10.0 (memory, local disk, or S3/RustFS with bounded NVMe hybrid caches) + in-process
# Qwen3-Embedding-0.6B INT8 ONNX. Build from the repo root:
#
#   docker build -f crates/context/Dockerfile -t valerie-context .
#   docker run --rm -p 8789:8789 valerie-context          # in-memory HelixDB

ARG RUST_IMAGE=rust:1.100-trixie
ARG RUNTIME_IMAGE=debian:trixie-slim

FROM ${RUST_IMAGE} AS build
WORKDIR /src

RUN apt-get update \
 && apt-get install -y --no-install-recommends \
      build-essential \
      ca-certificates \
      clang \
      cmake \
      git \
      libssl-dev \
      pkg-config \
 && rm -rf /var/lib/apt/lists/*

COPY . .
# target/ is a cache mount shared with the other images, so the binary is copied out in the same
# step. ort downloads ONNX Runtime at build time; its download cache is kept as well.
RUN --mount=type=cache,id=valerie-cargo-registry,target=/usr/local/cargo/registry \
    --mount=type=cache,id=valerie-cargo-git,target=/usr/local/cargo/git \
    --mount=type=cache,id=valerie-ort,target=/root/.cache/ort.pyke.io \
    --mount=type=cache,id=valerie-target,target=/src/target,sharing=locked \
    cargo build --release --locked -p valerie-context \
 && install -D target/release/valerie-context /out/valerie-context
# Created here so fresh named volumes start out owned by nonroot (65532:65532).
RUN install -d -o 65532 -g 65532 /out/cache /out/models

FROM ${RUNTIME_IMAGE}
RUN apt-get update \
 && apt-get install -y --no-install-recommends \
      ca-certificates \
      curl \
      libssl3 \
      libstdc++6 \
 && rm -rf /var/lib/apt/lists/* \
 && groupadd --gid 65532 nonroot \
 && useradd --uid 65532 --gid 65532 --home-dir /home/nonroot --create-home \
      --shell /usr/sbin/nologin nonroot

COPY LICENSE NOTICE /usr/share/licenses/valerie/
COPY --from=build /out/valerie-context /usr/local/bin/valerie-context
COPY --from=build --chown=65532:65532 /out/cache /var/cache/valerie-context
COPY --from=build --chown=65532:65532 /out/models /var/lib/valerie-context/models
# Default for standalone `docker run`: in-memory HelixDB listening on all interfaces. Compose
# mounts deploy/context.docker.toml over this file.
COPY <<'EOF' /etc/valerie/context.toml
listen = "0.0.0.0:8789"
mode = "writer"

[storage]
kind = "memory"
database = "valerie-context"

[embedding]
cache_dir = "/var/lib/valerie-context/models"
dimension = 768
max_tokens = 1536
batch_size = 4
intra_threads = 2
EOF

ENV VALERIE_CONTEXT_CONFIG=/etc/valerie/context.toml \
    HELIX_TELEMETRY_LEVEL=off \
    DO_NOT_TRACK=1 \
    HOME=/home/nonroot \
    RUST_LOG=valerie_context=info,valerie_memory=info
USER 65532:65532
EXPOSE 8789
ENTRYPOINT ["/usr/local/bin/valerie-context"]
