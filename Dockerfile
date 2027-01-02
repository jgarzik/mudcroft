# syntax=docker/dockerfile:1

# =============================================================================
# Stage 1: Rust toolchain plus cargo-chef, shared by planner and builder so
# both always run the same cargo-chef
# =============================================================================
FROM rust:1-trixie AS rust-chef

RUN cargo install cargo-chef --locked
WORKDIR /mudd

# =============================================================================
# Stage 2: Rust dependency planner
# =============================================================================
FROM rust-chef AS rust-planner

COPY mudd/Cargo.toml mudd/Cargo.lock ./
COPY mudd/src ./src
RUN cargo chef prepare --recipe-path recipe.json

# =============================================================================
# Stage 3: Rust dependency cache and build
# =============================================================================
FROM rust-chef AS rust-builder

# Build dependencies (cached layer)
COPY --from=rust-planner /mudd/recipe.json recipe.json
RUN cargo chef cook --locked --release --recipe-path recipe.json

# Build application
COPY mudd/Cargo.toml mudd/Cargo.lock ./
COPY mudd/src ./src
RUN cargo build --locked --release --bin mudd --bin mudd_init --bin mudd_admin

# =============================================================================
# Stage 4: Node frontend build
# =============================================================================
FROM node:26-trixie-slim AS node-builder

WORKDIR /client

# Install dependencies (cached layer)
COPY client/package.json client/package-lock.json ./
RUN npm ci --ignore-scripts

# Build frontend
COPY client/ ./
RUN npm run build

# =============================================================================
# Stage 5: Final runtime image
# =============================================================================
FROM debian:trixie-slim AS runtime

LABEL org.opencontainers.image.source="https://github.com/jgarzik/mudcroft"
LABEL org.opencontainers.image.licenses="MIT"
LABEL org.opencontainers.image.description="Mudcroft multi-user dungeon server"

# mudd serves the client, the API and the WebSocket itself (gzip and
# security headers included): no proxy or process supervisor needed.
# curl is for the health check; setpriv (util-linux) drops root.
RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    curl \
    && rm -rf /var/lib/apt/lists/*

# Unprivileged user that runs mudd_init and mudd
RUN useradd -m -u 1000 -s /usr/sbin/nologin appuser \
    && mkdir -p /app/lib /app/scripts /app/static /data \
    && chown appuser:appuser /data

COPY --from=rust-builder /mudd/target/release/mudd /app/mudd
COPY --from=rust-builder /mudd/target/release/mudd_init /app/mudd_init
COPY --from=rust-builder /mudd/target/release/mudd_admin /app/mudd_admin
COPY mudd/lib/*.lua /app/lib/
# Scripts for POST /universe/{id}/run_script (read relative to /app)
COPY scripts/*.lua /app/scripts/
COPY --from=node-builder /client/dist /app/static
COPY docker/entrypoint.sh /usr/local/bin/entrypoint.sh
RUN chmod +x /usr/local/bin/entrypoint.sh

WORKDIR /app

ENV MUDD_DATABASE_PATH=/data/mudcroft.db \
    MUDD_BIND_ADDR=0.0.0.0:8080 \
    MUDD_LIB_DIR=/app/lib \
    RUST_LOG=mudd=info

# Players; and other servers of a cluster
EXPOSE 8080 7420

VOLUME ["/data"]

HEALTHCHECK --interval=30s --timeout=3s --retries=3 --start-period=15s \
    CMD curl -fsS http://localhost:8080/health || exit 1

ENTRYPOINT ["/usr/local/bin/entrypoint.sh"]
