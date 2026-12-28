# Образ сервера мониторинга парка касс OpenKKM (openkkm-fleet-server, docs/FLEET.md).
# Сборка из корня репозитория:
#   docker build -f packaging/fleet/Dockerfile -t openkkm-fleet-server .
# Образ собирает и размещает сама сеть; в публичный реестр он не публикуется.
FROM rust:1-bookworm AS builder
WORKDIR /app
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
RUN cargo build --release --locked -p openkkm-fleet --bin openkkm-fleet-server

FROM debian:bookworm-slim
# curl — только для проверки работоспособности (HEALTHCHECK).
RUN apt-get update \
    && apt-get install -y --no-install-recommends curl \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --system --gid 10001 openkkm-fleet \
    && useradd --system --uid 10001 --gid openkkm-fleet --home-dir /var/lib/openkkm-fleet \
        --shell /usr/sbin/nologin openkkm-fleet \
    && mkdir -p /etc/openkkm-fleet /var/lib/openkkm-fleet \
    && chown openkkm-fleet:openkkm-fleet /var/lib/openkkm-fleet
COPY --from=builder /app/target/release/openkkm-fleet-server /usr/local/bin/openkkm-fleet-server

# Конфигурация монтируется только для чтения; путь можно сменить переменной или --config.
ENV OPENKKM_FLEET_CONFIG=/etc/openkkm-fleet/fleet-server.toml
# Адрес проверки работоспособности: тот же порт, что в bind конфигурации.
ENV OPENKKM_FLEET_HEALTH_URL=http://127.0.0.1:8790/health
# Каталог состояния (state_file = "/var/lib/openkkm-fleet/fleet-state.json").
WORKDIR /var/lib/openkkm-fleet
VOLUME ["/var/lib/openkkm-fleet"]
USER openkkm-fleet:openkkm-fleet
EXPOSE 8790
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
    CMD curl -fsS "$OPENKKM_FLEET_HEALTH_URL" >/dev/null || exit 1
# SIGTERM (docker stop) — штатная остановка с сохранением состояния точек.
STOPSIGNAL SIGTERM
ENTRYPOINT ["openkkm-fleet-server"]
CMD ["serve"]
