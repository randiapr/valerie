# syntax=docker/dockerfile:1.7
#
# valerie-bench: the LoCoMo long-term memory QA benchmark. Build from the repo root, since the
# whole workspace is needed. It reads and writes data/ (dataset and runs) relative to /work, so
# mount the repo's data/ there (`just locomo-data` fetches the dataset), and point it at a running
# `valerie-context` service via VALERIE_CONTEXT_URL (or `--context-url`):
#
#   docker build -f crates/bench/Dockerfile -t valerie-bench .
#   docker run --rm -v "$PWD/data:/work/data" -e VALERIE_CONTEXT_URL=http://host.docker.internal:8789 \
#     valerie-bench locomo --retrieval-only

ARG RUST_IMAGE=rust:1.100-trixie
ARG RUNTIME_IMAGE=gcr.io/distroless/cc-debian13:nonroot

FROM ${RUST_IMAGE} AS build
WORKDIR /src
COPY . .
# target/ is a cache mount shared with the other images, so the binary is copied out in the same
# step.
RUN --mount=type=cache,id=valerie-cargo-registry,target=/usr/local/cargo/registry \
    --mount=type=cache,id=valerie-cargo-git,target=/usr/local/cargo/git \
    --mount=type=cache,id=valerie-target,target=/src/target,sharing=locked \
    cargo build --release --locked -p valerie-bench \
 && install -D target/release/valerie-bench /out/valerie-bench
# Created here so a volume mounted on it starts out owned by nonroot (65532:65532).
RUN install -d -o 65532 -g 65532 /out/data

FROM ${RUNTIME_IMAGE}
COPY LICENSE NOTICE /usr/share/licenses/valerie/
COPY --from=build /out/valerie-bench /usr/local/bin/valerie-bench
COPY --from=build --chown=65532:65532 /out/data /work/data
WORKDIR /work
ENTRYPOINT ["/usr/local/bin/valerie-bench"]
CMD ["--help"]
