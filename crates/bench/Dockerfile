# syntax=docker/dockerfile:1
#
# valerie-bench: the LoCoMo long-term memory QA benchmark. Build from the repo root, since the
# whole workspace is needed. It reads and writes data/ (dataset, memory, runs) relative to /work,
# so mount the repo's data/ there (`just locomo-data` fetches the dataset):
#
#   docker build -f crates/bench/Dockerfile -t valerie-bench .
#   docker run --rm -v "$PWD/data:/work/data" valerie-bench locomo --retrieval-only

ARG RUST_IMAGE=rust:1.100-trixie
ARG RUNTIME_IMAGE=gcr.io/distroless/cc-debian13:nonroot

FROM ${RUST_IMAGE} AS build
WORKDIR /src
COPY . .
# target/ is a cache mount shared with the backend and cli images, so the binary is copied out in
# the same step. ort downloads ONNX Runtime at build time; its download cache is kept as well.
RUN --mount=type=cache,id=valerie-cargo-registry,target=/usr/local/cargo/registry \
    --mount=type=cache,id=valerie-cargo-git,target=/usr/local/cargo/git \
    --mount=type=cache,id=valerie-ort,target=/root/.cache/ort.pyke.io \
    --mount=type=cache,id=valerie-target,target=/src/target,sharing=locked \
    cargo build --release --locked -p valerie-bench \
 && install -D target/release/valerie-bench /out/valerie-bench
# Created here so a volume mounted on it starts out owned by nonroot.
RUN install -d -o 65532 -g 65532 /out/data

FROM ${RUNTIME_IMAGE}
COPY --from=build /out/valerie-bench /usr/local/bin/valerie-bench
COPY --from=build --chown=65532:65532 /out/data /work/data
# memvid keeps its embedding model in $XDG_CACHE_HOME: keep it with the mounted data.
ENV XDG_CACHE_HOME=/work/data/cache
WORKDIR /work
ENTRYPOINT ["/usr/local/bin/valerie-bench"]
CMD ["--help"]
