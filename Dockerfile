# syntax=docker/dockerfile:1.7
# Multi-stage: Node builds the SPA, Rust builds a static musl binary, scratch ships only binary + CA certs.

FROM node:22-alpine AS web
WORKDIR /web
COPY web/package*.json ./
RUN npm ci --no-audit --no-fund
COPY web/ ./
RUN npm run build

FROM rust:1-alpine AS build
ARG TARGETARCH
RUN apk add --no-cache musl-dev git
WORKDIR /app
COPY Cargo.toml Cargo.lock ./
# Dependency layer: compile third-party crates once against a dummy binary so
# Docker/GHA cache reuses them; source-only changes then only rebuild cue-store.
RUN set -eu; \
    case "$TARGETARCH" in \
      amd64) TRIPLE=x86_64-unknown-linux-musl ;; \
      arm64) TRIPLE=aarch64-unknown-linux-musl ;; \
      *) echo "unsupported TARGETARCH=$TARGETARCH" >&2; exit 1 ;; \
    esac; \
    rustup target add "$TRIPLE"; \
    mkdir -p src; printf 'fn main() {}\n' > src/main.rs; \
    CARGO_TARGET_DIR=/app/target cargo build --release --locked --target "$TRIPLE"
COPY migrations ./migrations
COPY src ./src
COPY --from=web /web/dist ./web/dist
RUN rustup component add rustfmt
# Version baked into the binary so the UI, /metrics and MCP report the release
# instead of the stale crate version. Precedence:
#   1. VERSION build arg (the release pipeline computes the next tag itself)
#   2. git describe of the checkout (a build of tag v0.0.4 says 0.0.4)
#   3. CARGO_PKG_VERSION, for a tarball build with no repo metadata
ARG VERSION=""
ENV CUE_STORE_VERSION=${VERSION}
RUN --mount=type=bind,source=.,target=/ctx,ro \
    set -eu; \
    if [ -z "${CUE_STORE_VERSION}" ] && [ -d /ctx/.git ]; then \
      v="$(git -C /ctx -c safe.directory=/ctx describe --tags --always 2>/dev/null || true)"; \
      if [ -n "$v" ]; then v="${v#v}"; fi; \
      echo "cue-store version from git: ${v:-none}"; \
      if [ -n "$v" ]; then CUE_STORE_VERSION="$v"; export CUE_STORE_VERSION; fi; \
    fi; \
    case "$TARGETARCH" in \
      amd64) TRIPLE=x86_64-unknown-linux-musl ;; \
      arm64) TRIPLE=aarch64-unknown-linux-musl ;; \
      *) echo "unsupported TARGETARCH=$TARGETARCH" >&2; exit 1 ;; \
    esac; \
    find src -name '*.rs' -exec touch {} +; \
    cargo fmt --check; \
    CARGO_TARGET_DIR=/app/target cargo test --release --locked --target "$TRIPLE"; \
    CARGO_TARGET_DIR=/app/target cargo build --release --locked --target "$TRIPLE"; \
    cp "/app/target/$TRIPLE/release/cue-store" /app/cue-store; \
    strip /app/cue-store || true

FROM scratch
COPY --from=build /etc/ssl/certs/ca-certificates.crt /etc/ssl/certs/ca-certificates.crt
COPY --from=build /app/cue-store /cue-store
USER 10001:10001
EXPOSE 3000
HEALTHCHECK --interval=30s --timeout=3s --start-period=10s --retries=3 CMD ["/cue-store", "healthcheck"]
ENTRYPOINT ["/cue-store"]
