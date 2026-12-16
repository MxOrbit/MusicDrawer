# syntax=docker/dockerfile:1

FROM --platform=$BUILDPLATFORM node:24-trixie-slim AS web
WORKDIR /src
COPY package.json pnpm-workspace.yaml pnpm-lock.yaml ./
COPY apps/web/package.json apps/web/package.json
RUN npm install --global "$(node -p 'require("./package.json").packageManager')"
RUN --mount=type=cache,target=/pnpm/store \
    pnpm install --frozen-lockfile --store-dir /pnpm/store
COPY apps/web/ apps/web/
COPY contracts/ contracts/
RUN pnpm web:build

FROM --platform=$BUILDPLATFORM rust:1.100.0-trixie AS server
WORKDIR /src
ARG TARGETPLATFORM
ARG BUILDPLATFORM
RUN <<'SETUP'
set -eu
if [ "$BUILDPLATFORM" = "$TARGETPLATFORM" ]; then
    exit 0
fi
case "$TARGETPLATFORM" in
    linux/amd64)   target=x86_64-unknown-linux-gnu;    gcc=x86_64-linux-gnu;      arch=amd64 ;;
    linux/arm64*)  target=aarch64-unknown-linux-gnu;   gcc=aarch64-linux-gnu;     arch=arm64 ;;
    linux/arm/v7)  target=armv7-unknown-linux-gnueabihf; gcc=arm-linux-gnueabihf; arch=armhf ;;
    linux/ppc64le) target=powerpc64le-unknown-linux-gnu; gcc=powerpc64le-linux-gnu; arch=ppc64el ;;
    linux/riscv64) target=riscv64gc-unknown-linux-gnu; gcc=riscv64-linux-gnu;     arch=riscv64 ;;
    linux/s390x)   target=s390x-unknown-linux-gnu;     gcc=s390x-linux-gnu;       arch=s390x ;;
    *) echo "Unsupported cross-compilation target: $TARGETPLATFORM" >&2; exit 1 ;;
esac
apt-get update
apt-get install -y --no-install-recommends "gcc-$gcc" "libc6-dev-$arch-cross"
rm -rf /var/lib/apt/lists/*
rustup target add "$target"
key=$(printf '%s' "$target" | tr '-' '_')
linker_key=$(printf '%s' "$key" | tr '[:lower:]' '[:upper:]')
printf 'export CARGO_BUILD_TARGET=%s CC_%s=%s-gcc CARGO_TARGET_%s_LINKER=%s-gcc\n' \
    "$target" "$key" "$gcc" "$linker_key" "$gcc" > /opt/cross.env
SETUP
COPY rust-toolchain.toml Cargo.toml Cargo.lock ./
COPY .cargo/config.toml .cargo/config.toml
COPY apps/server/ apps/server/
COPY crates/task-engine/ crates/task-engine/
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target <<'BUILD'
set -eu
if [ -f /opt/cross.env ]; then . /opt/cross.env; fi
cargo build --locked --release --package musicdrawer --bin musicdrawer
install -D "target/${CARGO_BUILD_TARGET:+$CARGO_BUILD_TARGET/}release/musicdrawer" /out/musicdrawer
BUILD

FROM gcr.io/distroless/static-debian13:nonroot AS static

FROM debian:trixie-slim AS audio-runtime
RUN apt-get update \
    && apt-get install -y --no-install-recommends libchromaprint-tools \
    && rm -rf /var/lib/apt/lists/*
COPY --from=server /out/musicdrawer /usr/local/bin/musicdrawer
COPY --from=static /etc/passwd /etc/group /runtime/etc/
RUN <<'COLLECT'
set -eu
ldd /usr/bin/fpcalc > /tmp/dependencies
ldd /usr/local/bin/musicdrawer >> /tmp/dependencies
awk '/=> not found/ { print > "/dev/stderr"; exit 1 }
     $1 ~ /^\// { print $1 }
     $2 == "=>" && $3 ~ /^\// { print $3 }' /tmp/dependencies > /tmp/libraries
sort -u /tmp/libraries -o /tmp/libraries
test -s /tmp/libraries

# Preserve the loader and SONAME paths that each architecture uses under usrmerge.
for dir in /lib /lib64; do
    if [ -L "$dir" ]; then
        target=$(realpath "$dir")
        mkdir -p "/runtime$target"
        ln -s "${target#/}" "/runtime$dir"
    fi
done
while IFS= read -r library; do
    install -D -m 755 "$library" "/runtime$library"
done < /tmp/libraries
install -D -m 755 /usr/bin/fpcalc /runtime/usr/bin/fpcalc
install -D -m 755 /usr/local/bin/musicdrawer /runtime/usr/local/bin/musicdrawer
cp /etc/ld.so.conf /runtime/etc/
cp -r /etc/ld.so.conf.d /runtime/etc/
ldconfig -r /runtime
chroot /runtime /usr/bin/fpcalc -version
for notice in /usr/share/doc/*/copyright; do
    install -D -m 644 "$notice" "/runtime$notice"
done

printf 'musicdrawer:x:10001:10001:MusicDrawer:/nonexistent:/sbin/nologin\n' >> /runtime/etc/passwd
printf 'musicdrawer:x:10001:\n' >> /runtime/etc/group
install -d -o 10001 -g 10001 /runtime/data /runtime/music
COLLECT

FROM static AS runtime
WORKDIR /app
COPY --from=audio-runtime /runtime/ /
COPY --from=web /src/apps/web/dist/ /app/web/
COPY licenses/jemalloc.txt /usr/share/doc/musicdrawer/jemalloc.txt
ENV MUSIC_ROOT=/music \
    DATABASE_URL=sqlite:///data/musicdrawer.db \
    STATIC_DIR=/app/web \
    BIND_ADDR=0.0.0.0:3000
USER 10001:10001
EXPOSE 3000
ENTRYPOINT ["/usr/local/bin/musicdrawer"]
