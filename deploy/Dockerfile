# NexusAgent 云端服务部署样例（M6-C）
# 构建：docker build -f deploy/Dockerfile -t nexus-agent:local .
# 运行：docker compose -f deploy/docker-compose.yml up -d

FROM rust:1.100.1-bookworm AS builder
WORKDIR /src
COPY Cargo.toml Cargo.lock rust-toolchain.toml ./
COPY crates ./crates
RUN cargo build --release --locked -p nexus-server

FROM debian:bookworm-slim AS runtime
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/*
RUN useradd --system --uid 10001 --home /var/lib/nexus-agent --create-home nexus
COPY --from=builder /src/target/release/nexus-server /usr/local/bin/nexus-server
COPY Config/model.toml /etc/nexus-agent/model.toml
COPY apps/web/public /usr/share/nexus-agent/web
RUN mkdir -p /var/lib/nexus-agent && chown -R nexus:nexus /var/lib/nexus-agent
USER nexus
ENV NEXUS_DB=/var/lib/nexus-agent/nexus.db
VOLUME ["/var/lib/nexus-agent"]
EXPOSE 17626
HEALTHCHECK --interval=60s --timeout=10s --start-period=15s --retries=3 \
  CMD nexus-server doctor --db "$NEXUS_DB" --json || exit 1
ENTRYPOINT ["/usr/local/bin/nexus-server"]
CMD ["cloud", "--host", "0.0.0.0", "--port", "17626", "--multi-tenant", \
     "--db", "/var/lib/nexus-agent/nexus.db", \
     "--config", "/etc/nexus-agent/model.toml", \
     "--web-dir", "/usr/share/nexus-agent/web"]
