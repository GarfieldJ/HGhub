# Stage 1: Build React/Vite frontend
FROM node:22-bookworm-slim AS frontend
WORKDIR /app
RUN corepack enable && corepack prepare pnpm@10 --activate
COPY package.json pnpm-lock.yaml pnpm-workspace.yaml .npmrc tsconfig.json tsconfig.tests.json vite.config.ts index.html ./
COPY public ./public
COPY scripts ./scripts
COPY src ./src
COPY tests ./tests
RUN pnpm install --frozen-lockfile && pnpm build

# Stage 2: Build Rust hghub_web server binary
FROM rust:1.90-bookworm AS backend
WORKDIR /app
RUN apt-get update && apt-get install -y --no-install-recommends build-essential pkg-config libssl-dev && rm -rf /var/lib/apt/lists/*
COPY src-tauri/crates/hpp ./src-tauri/crates/hpp
COPY src-tauri/vendor ./src-tauri/vendor
RUN cargo build --release --manifest-path src-tauri/crates/hpp/Cargo.toml --bin hghub_web

# Stage 3: Hardened minimal non-root production runtime
FROM debian:bookworm-slim
WORKDIR /app
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd -g 10001 hghub \
    && useradd -u 10001 -g hghub -m -s /usr/sbin/nologin hghub \
    && mkdir -p /data/hpp \
    && chown -R hghub:hghub /app /data
COPY --from=frontend --chown=hghub:hghub /app/dist ./dist
COPY --from=backend --chown=hghub:hghub /app/src-tauri/crates/hpp/target/release/hghub_web ./hghub_web
ENV HGHUB_BIND=0.0.0.0:3000 \
    HGHUB_DATA_DIR=/data/hpp \
    HGHUB_DIST_DIR=/app/dist \
    HGHUB_LOCK_STRICT=1
VOLUME ["/data"]
EXPOSE 3000
USER 10001:10001
CMD ["./hghub_web"]
