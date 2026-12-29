# syntax=docker/dockerfile:1.7

FROM rust:1-alpine AS builder
RUN apk add --no-cache musl-dev
WORKDIR /build
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN cargo build --release --locked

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
