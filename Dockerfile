# syntax=docker/dockerfile:1

ARG RUST_VERSION=1.100
FROM rust:${RUST_VERSION}-trixie AS builder

WORKDIR /src
COPY . .

RUN cargo build --release --locked --bin tug

FROM debian:trixie-slim

ARG VERSION=dev
ARG VCS_REF=unknown
ARG BUILD_DATE
LABEL org.opencontainers.image.title="tug" \
      org.opencontainers.image.description="Local multi-account Claude and Codex subscription proxy with quota-based rotation" \
      org.opencontainers.image.licenses="MIT" \
      org.opencontainers.image.version="${VERSION}" \
      org.opencontainers.image.revision="${VCS_REF}" \
      org.opencontainers.image.created="${BUILD_DATE}"

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates gosu tini \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --gid 1000 tug \
    && useradd --system --uid 1000 --gid 1000 --home-dir /data --no-create-home --shell /usr/sbin/nologin tug \
    && mkdir -p /data/state \
    && chmod 700 /data/state \
    && chown -R tug:tug /data

ENV TUG_HOST=0.0.0.0 \
    TUG_CONFIG=/data/config.toml \
    TUG_STATE_DIR=/data/state

COPY --from=builder --chown=root:root --chmod=755 /src/target/release/tug /usr/local/bin/tug
COPY --chown=root:root --chmod=755 docker-entrypoint.sh /usr/local/bin/docker-entrypoint.sh

WORKDIR /data

EXPOSE 3457 3458

HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
    CMD ["tug", "status", "--json"]

ENTRYPOINT ["docker-entrypoint.sh", "tug"]
CMD ["serve"]
