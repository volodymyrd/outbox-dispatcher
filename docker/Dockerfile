# syntax=docker/dockerfile:1

FROM debian:bookworm-slim

RUN apt-get update && \
    apt-get install -y --no-install-recommends ca-certificates wget && \
    rm -rf /var/lib/apt/lists/*

RUN useradd --uid 10001 --no-create-home --shell /sbin/nologin dispatcher

WORKDIR /app

# TARGETARCH is injected by docker buildx: "amd64" or "arm64".
# The release workflow stages pre-built binaries as
# binary/outbox-dispatcher-linux-{amd64,arm64} before invoking this build.
ARG TARGETARCH
COPY binary/outbox-dispatcher-linux-${TARGETARCH} /app/outbox-dispatcher
COPY envs/       /app/envs/
COPY migrations/ /app/migrations/

RUN chmod +x /app/outbox-dispatcher

USER dispatcher

# Admin API
EXPOSE 9090
# Prometheus metrics
EXPOSE 9091

ENV APP_ENV=prod

HEALTHCHECK --interval=15s --timeout=5s --start-period=20s --retries=3 \
    CMD wget -qO- http://localhost:9090/health || exit 1

ENTRYPOINT ["/app/outbox-dispatcher"]
