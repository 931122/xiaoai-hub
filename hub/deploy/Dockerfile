FROM rust:1.86-alpine AS builder
RUN apk add --no-cache musl-dev
WORKDIR /src
COPY hub/Cargo.toml hub/Cargo.lock* ./
COPY hub/src ./src
COPY hub/web ./web
RUN cargo build --release

FROM alpine:3.21
# Include optional OTA firmware repack toolchain (squashfs-tools, python3, nodejs, patch, openssl, bash, file)
RUN apk add --no-cache ca-certificates tzdata bash python3 squashfs-tools nodejs patch openssl file
WORKDIR /app/hub
COPY --from=builder /src/target/release/xiaoai-hub /usr/local/bin/xiaoai-hub
COPY hub/config.example.yaml /app/hub/config.example.yaml
COPY firmware/patcher/patches /app/firmware/patcher/patches
COPY firmware/patcher/src /app/firmware/patcher/src
EXPOSE 8080/tcp 19528/udp
ENTRYPOINT ["xiaoai-hub"]
CMD ["--config", "/app/hub/config.yaml"]
