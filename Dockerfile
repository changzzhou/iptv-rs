# syntax=docker/dockerfile:1.7

FROM rust:1-alpine AS builder
RUN apk add --no-cache musl-dev
WORKDIR /build
COPY Cargo.toml Cargo.lock ./
# Build dependencies in a cache-friendly layer before copying the real source.
RUN mkdir -p src \
    && printf 'pub fn placeholder() {}\n' > src/lib.rs \
    && printf 'fn main() {}\n' > src/main.rs \
    && cargo build --release --locked
COPY src ./src
# Docker may preserve older source mtimes from the build context; touch the
# crate roots so Cargo rebuilds the real package while reusing dependency
# artifacts from the previous layer.
RUN touch src/lib.rs src/main.rs \
    && cargo build --release --locked

FROM alpine:3.24
RUN apk add --no-cache \
        ca-certificates \
        ffmpeg \
        intel-media-driver \
        onevpl-intel-gpu \
        tzdata \
    && rm -rf /var/cache/apk/*
ENV TZ=Asia/Shanghai \
    IPTV_RS_FFMPEG_PATH=/usr/bin/ffmpeg \
    IPTV_RS_FFPROBE_PATH=/usr/bin/ffprobe
COPY --from=builder /build/target/release/iptv-rs /usr/local/bin/iptv-rs
EXPOSE 28001
ENTRYPOINT ["iptv-rs"]
CMD ["--help"]
