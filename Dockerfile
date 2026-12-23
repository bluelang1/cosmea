# syntax=docker/dockerfile:1
# Barycenter container image: build with the pinned toolchain, run as a non-root user.
#   docker build -t cosmea/barycenter:dev .
ARG RUST_VERSION=1.99.1

FROM rust:${RUST_VERSION}-slim-trixie AS builder
WORKDIR /src
# rust-toolchain.toml is left out on purpose: the image tag already pins the same version,
# and the file would make rustup download clippy and rustfmt the build does not need.
COPY Cargo.toml Cargo.lock ./
COPY store ./store
COPY server ./server
# Only the manifest of the `cosmea` client is needed (it is a workspace member, so cargo reads
# it); its sources are never built here: `-p barycenter` builds the server alone. Empty target
# files stand in for them.
COPY client/Cargo.toml ./client/Cargo.toml
RUN mkdir -p client/src && touch client/src/lib.rs client/src/main.rs
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked -p barycenter \
    && cp target/release/barycenter /usr/local/bin/barycenter

FROM debian:trixie-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --uid 10001 --no-create-home --shell /usr/sbin/nologin barycenter
COPY --from=builder /usr/local/bin/barycenter /usr/local/bin/barycenter
# The license of the binary and the notices of the packages built into it.
COPY LICENSE.md THIRD_PARTY_LICENSES.md /usr/share/doc/barycenter/
USER 10001:10001
ENV BARYCENTER_LISTEN=0.0.0.0:8787 \
    BARYCENTER_LOG_FORMAT=json
EXPOSE 8787
# The binary checks itself (no curl in the image): exit 0 when /health answers 200.
HEALTHCHECK --interval=10s --timeout=5s --start-period=5s --retries=3 \
    CMD ["barycenter", "health-check"]
ENTRYPOINT ["barycenter"]
CMD ["serve"]
