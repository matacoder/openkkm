# Multi-stage Dockerfile for deploying OpenKKM Telemetry Collector on Dokploy (openkkm.mtkv.ru)
FROM rust:1-bookworm AS builder
WORKDIR /app
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
RUN cargo build --release --bin openkkm-telemetry-collector

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates curl && rm -rf /var/lib/apt/lists/*
WORKDIR /app
COPY --from=builder /app/target/release/openkkm-telemetry-collector /usr/local/bin/openkkm-telemetry-collector
ENV PORT=8080
ENV DATA_DIR=/data
VOLUME ["/data"]
EXPOSE 8080
CMD ["openkkm-telemetry-collector"]
