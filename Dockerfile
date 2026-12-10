# syntax=docker/dockerfile:1

FROM node:24-trixie-slim AS web
WORKDIR /src
COPY package.json pnpm-workspace.yaml pnpm-lock.yaml ./
COPY apps/web/package.json apps/web/package.json
RUN npm install --global "$(node -p 'require("./package.json").packageManager')"
RUN --mount=type=cache,target=/pnpm/store \
    pnpm install --frozen-lockfile --store-dir /pnpm/store
COPY apps/web/ apps/web/
COPY contracts/ contracts/
RUN pnpm web:build

FROM rust:1.100.0-trixie AS server
WORKDIR /src
COPY rust-toolchain.toml Cargo.toml Cargo.lock ./
COPY apps/server/ apps/server/
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --locked --release --package musicdrawer --bin musicdrawer \
    && install -D target/release/musicdrawer /out/musicdrawer

FROM debian:trixie-slim AS runtime
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates libchromaprint-tools \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --gid 10001 musicdrawer \
    && useradd --uid 10001 --gid 10001 --no-create-home --shell /usr/sbin/nologin musicdrawer \
    && install -d -o musicdrawer -g musicdrawer /data /music
WORKDIR /app
COPY --from=server /out/musicdrawer /usr/local/bin/musicdrawer
COPY --from=web /src/apps/web/dist/ /app/web/
ENV MUSIC_ROOT=/music \
    DATABASE_URL=sqlite:///data/musicdrawer.db \
    STATIC_DIR=/app/web \
    BIND_ADDR=0.0.0.0:3000
USER 10001:10001
EXPOSE 3000
ENTRYPOINT ["/usr/local/bin/musicdrawer"]
