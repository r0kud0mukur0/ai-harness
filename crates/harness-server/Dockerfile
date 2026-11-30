# Build from the repository root:
#   docker build -f crates/harness-server/Dockerfile -t harness:latest .
FROM rust:1-bookworm AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates crates
RUN cargo build --release --locked -p harness-server -p harness-code-mode --bin harness --bin harness-code-mode-worker

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates && rm -rf /var/lib/apt/lists/* \
    && useradd --system --uid 10001 --home /data harness && mkdir -p /data && chown harness /data && chmod 0777 /data
COPY --from=build /src/target/release/harness /usr/local/bin/harness
COPY --from=build /src/target/release/harness-code-mode-worker /usr/local/bin/harness-code-mode-worker
COPY web /app/web
USER harness
WORKDIR /data
ENV HARNESS_BIND=0.0.0.0:3100 \
    ENGINE_KEY_FILE=/run/secrets/engine_key \
    HARNESS_WEB_DIR=/app/web
EXPOSE 3100
HEALTHCHECK --interval=30s --timeout=3s CMD ["/bin/bash", "-c", "exec 3<>/dev/tcp/127.0.0.1/3100 && printf 'GET /healthz HTTP/1.0\\r\\n\\r\\n' >&3 && grep -q ok <&3"]
ENTRYPOINT ["/usr/local/bin/harness"]
CMD ["serve"]
