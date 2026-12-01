# syntax=docker/dockerfile:1
#
# valerie-backend: API, model gateway, run orchestration, Iceberg storage and project memory, plus
# the dashboard (crates/dashboard) at /. Build from the repo root, since the whole workspace is
# needed:
#
#   docker build -f crates/backend/Dockerfile -t valerie-backend .
#   docker run --rm -p 8787:8787 valerie-backend          # in-memory storage
#
# The runtime is Debian slim with what server-side runs need next to the backend: `sh` (the
# `shell` tool), `git` (runs that clone a repo) and `rtk`, which compacts their command output.
# rtk is its Apache-2.0 edition (`--no-default-features`, without rtk's BUSL-1.1 engine), built
# from a pinned commit. Its license ships in the image (/usr/share/licenses/rtk); see NOTICE.

ARG RUST_IMAGE=rust:1.100-trixie
ARG RUNTIME_IMAGE=debian:trixie-slim
# rtk's release tag and the commit it must resolve to. `just install-rtk` installs the same
# build locally: keep both in sync when bumping (crates/core/src/rtk.rs is checked against it).
ARG RTK_VERSION=v1.3.0
ARG RTK_REV=b3693b49c56ce2bf8d6529600a8a586345a6f226

# The dashboard's trunk build, served by the backend so the API stays same-origin (it calls
# relative /api URLs).
FROM ${RUST_IMAGE} AS dashboard
ARG TARGETARCH
ARG TRUNK_VERSION=0.22.1
# wasm-opt from binaryen version_131, the version trunk 0.22 uses by default. Installed here
# rather than left to trunk, whose own download gives up after 30 s; trunk uses the one on PATH.
RUN set -eu; \
    case "${TARGETARCH}" in \
      arm64) arch=aarch64; sha=ba991f677edd9a21d2bc96c0144bc8ac5b112d4d98a3eb266e075e22e557df2a ;; \
      amd64) arch=x86_64; sha=b5bf1f0eaf17c63ee588ff7a5954dc8f6ce2c26989051c66f24dfe9ece3e46db ;; \
      *) echo "no binaryen build for ${TARGETARCH}" >&2; exit 1 ;; \
    esac; \
    f="binaryen-version_131-${arch}-linux.tar.gz"; \
    curl -fsSL --retry 5 --retry-all-errors -o "/tmp/$f" \
      "https://github.com/WebAssembly/binaryen/releases/download/version_131/$f"; \
    echo "$sha  /tmp/$f" | sha256sum -c -; \
    mkdir -p /opt/binaryen; \
    tar -xzf "/tmp/$f" -C /opt/binaryen --strip-components=1; \
    rm "/tmp/$f"; \
    /opt/binaryen/bin/wasm-opt --version
ENV PATH=/opt/binaryen/bin:$PATH
RUN rustup target add wasm32-unknown-unknown
RUN --mount=type=cache,id=valerie-cargo-registry,target=/usr/local/cargo/registry \
    --mount=type=cache,id=valerie-cargo-git,target=/usr/local/cargo/git \
    cargo install trunk --version "${TRUNK_VERSION}" --locked
WORKDIR /src
COPY . .
WORKDIR /src/crates/dashboard
# trunk downloads wasm-bindgen on first use; keep it in its own cache.
RUN --mount=type=cache,id=valerie-cargo-registry,target=/usr/local/cargo/registry \
    --mount=type=cache,id=valerie-cargo-git,target=/usr/local/cargo/git \
    --mount=type=cache,id=valerie-trunk-tools,target=/root/.cache/trunk \
    --mount=type=cache,id=valerie-target,target=/src/target,sharing=locked \
    trunk build --release --locked

# Based on `dashboard` (and `rtk` on this) so the Rust builds run one after another: BuildKit
# builds independent stages in parallel, and parallel Rust builds run an 8 GiB Docker VM out of
# memory.
FROM dashboard AS build
WORKDIR /src
COPY . .
# target/ is a cache mount shared with the cli and bench images, so the binary is copied out in
# the same step. ort downloads ONNX Runtime at build time; its download cache is kept as well.
RUN --mount=type=cache,id=valerie-cargo-registry,target=/usr/local/cargo/registry \
    --mount=type=cache,id=valerie-cargo-git,target=/usr/local/cargo/git \
    --mount=type=cache,id=valerie-ort,target=/root/.cache/ort.pyke.io \
    --mount=type=cache,id=valerie-target,target=/src/target,sharing=locked \
    cargo build --release --locked -p valerie-backend \
 && install -D target/release/valerie-backend /out/valerie-backend
# Created here so a new volume mounted on /data starts out owned by nonroot.
RUN install -d -o 65532 -g 65532 /out/data

# rtk, the Apache-2.0 edition. The build fails if rtk-engine (BUSL-1.1) is back in its graph.
# Based on `build`, so it compiles after the backend (see `build`).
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
# git for repo clones (and ca-certificates for HTTPS ones); sh comes with the base image. The
# nonroot user keeps distroless's uid/gid 65532, so existing data volumes stay writable.
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates git \
 && rm -rf /var/lib/apt/lists/* \
 && groupadd --gid 65532 nonroot \
 && useradd --uid 65532 --gid 65532 --home-dir /home/nonroot --create-home \
      --shell /usr/sbin/nologin nonroot
COPY --from=rtk /out/rtk /usr/local/bin/rtk
COPY --from=rtk /out/licenses/rtk/LICENSE /usr/share/licenses/rtk/LICENSE
COPY LICENSE NOTICE /usr/share/licenses/valerie/
COPY --from=build /out/valerie-backend /usr/local/bin/valerie-backend
COPY --from=build --chown=65532:65532 /out/data /data
COPY --from=dashboard /src/crates/dashboard/dist /dashboard
# Without a config the backend listens on loopback, which nothing outside the container can
# reach. Compose mounts deploy/valerie.docker.toml over this file.
COPY <<'EOF' /etc/valerie/valerie.toml
# Default for `docker run`: in-memory storage, everything else under /data.
listen = "0.0.0.0:8787"
data_dir = "/data"
dashboard_dir = "/dashboard"
EOF
# memvid keeps its embedding model in $XDG_CACHE_HOME: keep it on the data volume rather than
# downloading 134 MB again for every new container.
ENV VALERIE_CONFIG=/etc/valerie/valerie.toml \
    XDG_CACHE_HOME=/data/cache \
    HOME=/home/nonroot
USER 65532:65532
EXPOSE 8787
ENTRYPOINT ["/usr/local/bin/valerie-backend"]
