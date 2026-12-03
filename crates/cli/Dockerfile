# syntax=docker/dockerfile:1
#
# valerie (the CLI): an interactive session on /work through a valerie backend. Build from the
# repo root, since the whole workspace is needed:
#
#   docker build -f crates/cli/Dockerfile -t valerie-cli .
#   docker run --rm -it -v "$PWD:/work" -e VALERIE_API_TOKEN \
#     -e VALERIE_BACKEND_URL=http://host.docker.internal:8787 valerie-cli
#
# The runtime is distroless, so the agent can read and edit files but its `shell` tool has no
# `sh` to run, and without `git` the folder gets a private memory instead of its project's. Build
# with --build-arg RUNTIME_IMAGE=gcr.io/distroless/cc-debian13:debug-nonroot for a busybox shell.
# The browser login can't reach the CLI's loopback callback inside the container, so pass a token
# in VALERIE_API_TOKEN instead.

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
    cargo build --release --locked -p valerie-cli \
 && install -D target/release/valerie /out/valerie
# Created here so volumes mounted on them start out owned by nonroot.
RUN install -d -o 65532 -g 65532 /out/config /out/work

FROM ${RUNTIME_IMAGE}
COPY LICENSE NOTICE /usr/share/licenses/valerie/
COPY --from=build /out/valerie /usr/local/bin/valerie
COPY --from=build --chown=65532:65532 /out/config /home/nonroot/.config
COPY --from=build --chown=65532:65532 /out/work /work
# There is no browser to open: print the login URL instead.
ENV VALERIE_NO_BROWSER=1
WORKDIR /work
ENTRYPOINT ["/usr/local/bin/valerie"]
