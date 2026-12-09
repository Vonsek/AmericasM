# syntax=docker/dockerfile:1.7
# AmericasM V3 Production Multi-Stage Dockerfile
# Supports linux/amd64 and linux/arm64 via Buildx (`docker buildx build --platform linux/amd64,linux/arm64`).

FROM rust:1.88-slim-bookworm@sha256:38bc5a86d998772d4aec2348656ed21438d20fcdce2795b56ca434cf21430d89 AS builder

RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        build-essential \
        pkg-config \
        ca-certificates \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /src
COPY . .

RUN cargo build --release --locked -p americasm-server

FROM debian:bookworm-slim@sha256:e67eeead736ff7bbe258ef088bff683635c561b1fcfefad0806c1df4ab49ce0e AS runtime

RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        ca-certificates \
        curl \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --gid 10001 americasm \
    && useradd --uid 10001 --gid 10001 --home-dir /data --create-home --shell /usr/sbin/nologin americasm \
    && mkdir -p /data /opt/americasm/resources \
    && chown -R 10001:10001 /data /opt/americasm

COPY --from=builder /src/target/release/americasm-server /usr/local/bin/americasm-server
COPY --chown=10001:10001 resources/ /opt/americasm/resources/
COPY --chown=10001:10001 server.example.toml /opt/americasm/server.example.toml

WORKDIR /data
VOLUME ["/data"]

USER 10001:10001

# 30120/udp: Game protocol & voice
# 30122/tcp: BLAKE3 HTTP resource asset delivery
# 40120/tcp: Built-in Web Admin Panel
EXPOSE 30120/udp 30122/tcp 40120/tcp

HEALTHCHECK --interval=30s --timeout=5s --start-period=15s --retries=3 \
    CMD sh -c 'curl -fsS --max-time 3 "http://127.0.0.1:${WEBPANEL_PORT:-40120}/health" >/dev/null 2>&1' || exit 1

ENTRYPOINT ["/usr/local/bin/americasm-server"]
CMD [ \
    "--config", "/data/server.toml", \
    "--bind", "0.0.0.0:30120", \
    "--asset-http-bind", "0.0.0.0:30122", \
    "--web-panel-bind", "0.0.0.0:40120", \
    "--resources-dir", "/opt/americasm/resources", \
    "--non-interactive" \
]
