# syntax=docker/dockerfile:1@sha256:572cebbc2b15e6f84c077742952674889cb63cd5e9b80abdffcbe587b6f19183
# Cosmea worker image (stage M4h step 3, stage M4h3 design notes, not in this repository):
# Claude Code pinned to an exact version, a static Linux `cosmea` (musl) for `worker-mcp` /
# `worker-hook`, and socat for the per-worker gate (one image for both: the gate runs it
# `--entrypoint socat`).
# It bundles third-party programs under their own terms and is meant to be built by the user,
# not redistributed.
# Build from the repository root (this file's own .dockerignore keeps the context small):
#   docker build -f client/worker-image/Dockerfile -t cosmea/worker:dev .
# Every base image is pinned by digest; the Claude Code binary by version and SHA-256.
# amd64 or arm64 (set by BuildKit): picks the Claude Code stage below.
ARG TARGETARCH

# --- 1. `cosmea`, static (musl), the workspace's pinned Rust version (rust-toolchain.toml).
FROM rust:1.99.1-alpine@sha256:44819b27be4c97b0e4d7203bd2e02c4820f97700211b6a37fb4c246a2de59383 AS cosmea
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
# The other workspace members' manifests only (cargo reads them); empty target files stand in
# for their sources, which are never built here (`-p cosmea`).
COPY store/Cargo.toml ./store/Cargo.toml
COPY server/Cargo.toml ./server/Cargo.toml
RUN mkdir -p store/src server/src \
    && touch store/src/lib.rs server/src/lib.rs server/src/main.rs
COPY client/Cargo.toml ./client/Cargo.toml
COPY client/src ./client/src
COPY client/rules ./client/rules
# Embedded in the program (`client/src/skill.rs`).
COPY skill/cosmea ./skill/cosmea
# Embedded in the program (`client/src/init.rs`).
COPY plugins/gemini/gemini-extension.json ./plugins/gemini/gemini-extension.json
# The musl target links statically by default (crt-static); the check below fails the build
# if the result has a dynamic loader.
# The caches are per architecture and apart from the Barycenter build's: a target directory
# shared across architectures could hand one architecture's binary to the other. The check
# after the copy fails the build when the binary is not for the target architecture.
ARG TARGETARCH
RUN --mount=type=cache,id=cosmea-worker-registry-${TARGETARCH},target=/usr/local/cargo/registry \
    --mount=type=cache,id=cosmea-worker-target-${TARGETARCH},target=/src/target \
    cargo build --release --locked -p cosmea \
    && cp target/release/cosmea /usr/local/bin/cosmea \
    && if readelf -l /usr/local/bin/cosmea | grep -q INTERP; then \
         echo "cosmea is not static" >&2; exit 1; \
       fi \
    && machine="$(readelf -h /usr/local/bin/cosmea | sed -n 's/^ *Machine: *//p')" \
    && case "$TARGETARCH:$machine" in \
         "arm64:AArch64"|"amd64:Advanced Micro Devices X86-64") ;; \
         *) echo "cosmea is built for '$machine', not $TARGETARCH" >&2; exit 1 ;; \
       esac

# --- 2. Claude Code: the native build, one exact version, checked against SHA-256 values
# kept here (taken from that version's manifest.json: to bump it, change the version in both URLs
# and put that manifest's SHA-256 for each platform in the matching `--checksum`).
# No node, no npm install scripts. BuildKit checks `--checksum` before the file is used, and
# builds only the stage of the target architecture (one download).
FROM scratch AS claude-amd64
ADD --checksum=sha256:8bc94a846d365351c589c3e249b3c15de0f4fa7b17e32b903ad137d9cfdfa2fa --chmod=0755 \
    https://downloads.claude.ai/claude-code-releases/2.1.352/linux-x64/claude /claude
FROM scratch AS claude-arm64
ADD --checksum=sha256:c8cb45c2b0d99c8ff8c8d5c82bee3164a367da500de74635afb656278edf8588 --chmod=0755 \
    https://downloads.claude.ai/claude-code-releases/2.1.352/linux-arm64/claude /claude
FROM claude-${TARGETARCH} AS claude

# --- 3. The worker image.
FROM debian:trixie-slim@sha256:353279db7fe205451ab3aaf24621c31ce51c344b72fc8a1e9e8003dc03833747
# socat: the gate. ca-certificates: TLS to the model API (through the proxy, M4i). bash is in
# the base (Claude Code's shell tool needs bash or zsh). Exact versions: a moved package fails
# the build instead of changing the image silently.
RUN apt-get update \
    && apt-get install -y --no-install-recommends \
       socat=1.8.0.3-1+deb13u1 \
       ca-certificates=20250419+deb13u1 \
    && rm -rf /var/lib/apt/lists/* /var/cache/apt/* /var/log/apt /var/log/dpkg.log \
    && useradd --uid 10001 --user-group --no-create-home --home-dir /home/worker \
       --shell /usr/sbin/nologin worker \
    && find / -xdev -perm /6000 -type f -exec chmod a-s {} +
# No setuid or setgid program is left (su, passwd, mount, …): the runner also passes
# `no-new-privileges`, this holds for a bare `docker run` too.
COPY --from=cosmea /usr/local/bin/cosmea /usr/local/bin/cosmea
COPY --from=claude /claude /usr/local/bin/claude
# The runner passes `--user <uid>:<gid>` (any uid, no passwd entry), HOME and the Claude
# configuration directory on a tmpfs, `--read-only` and `--init` (no tini here); these are only
# the defaults for a bare `docker run`.
ENV HOME=/home/worker \
    SHELL=/bin/bash \
    DISABLE_AUTOUPDATER=1
USER 10001:10001
WORKDIR /work
# No ENTRYPOINT: the runner runs `<image> claude …`, the gate `--entrypoint socat`.
CMD ["claude", "--version"]
