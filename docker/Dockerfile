# syntax=docker/dockerfile:1.7
# Multi-stage Linux Docker image for AmericasM dedicated multiplayer stack:
# - larp-server  (UDP game server + SQLite WAL + Lua 5.4 + Admin REST API)
# - cta-webpanel (Admin Control Web Panel)

FROM rust:1.88-slim-bookworm AS builder

RUN apt-get update \
    && apt-get install -y --no-install-recommends build-essential pkg-config ca-certificates \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /src
COPY . .

RUN cargo build --release --locked \
    -p larp-server \
    -p cta-webpanel

FROM debian:bookworm-slim AS runtime

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --gid 10001 americasm \
    && useradd --uid 10001 --gid 10001 --home-dir /var/lib/americasm --create-home --shell /usr/sbin/nologin americasm \
    && mkdir -p /var/lib/americasm/data /var/lib/americasm/resources \
    && chown -R 10001:10001 /var/lib/americasm

COPY --from=builder /src/target/release/larp-server /usr/local/bin/larp-server
COPY --from=builder /src/target/release/cta-webpanel /usr/local/bin/cta-webpanel
COPY --chown=10001:10001 resources/ /var/lib/americasm/resources/

WORKDIR /var/lib/americasm/data
USER 10001:10001

EXPOSE 30120/udp 30122/tcp 30123/tcp 30140/tcp

ENTRYPOINT ["/usr/local/bin/larp-server"]
CMD ["--bind", "0.0.0.0:30120", "--resources-dir", "/var/lib/americasm/resources"]
