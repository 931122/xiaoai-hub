# Build from repo root:
#   docker build -f firmware/patcher/Dockerfile -t xiaoai-patcher .
# Run:
#   docker run --rm -e MODEL=LX06 -e SSH_PASSWORD=my-pass -v "$PWD/firmware/patcher/assets:/app/firmware/patcher/assets" xiaoai-patcher
FROM rust:1.86-alpine AS builder
RUN apk add --no-cache musl-dev
WORKDIR /src
COPY hub/Cargo.toml hub/Cargo.lock* ./
COPY hub/src ./src
COPY hub/web ./web
RUN cargo build --release

FROM alpine:3.21

ENV TZ=Asia/Shanghai

RUN apk add --no-cache \
        ca-certificates \
        tzdata \
        bash \
        file \
        patch \
        squashfs-tools

COPY --from=builder /src/target/release/xiaoai-hub /usr/local/bin/xiaoai-hub
WORKDIR /app/firmware/patcher
COPY firmware/patcher/patches ./patches
COPY firmware/patcher/src ./src
COPY speaker/usb-audio /app/speaker/usb-audio

CMD ["bash", "src/build.sh"]
