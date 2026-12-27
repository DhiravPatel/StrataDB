# StrataDB server image (spec §29.2).
# Build from the repository root:  docker build -f deployments/docker/Dockerfile -t stratadb:dev .
# CI builds this image and checks the user and `strata-server --version`. Serving
# traffic, TLS and the health check have not been run in a container.
# Production deployments should pin both base images by digest.

FROM rust:1.95-slim-bookworm AS build
WORKDIR /src
COPY . .
# The commit in system.build_info; empty means unknown.
ARG STRATADB_GIT_COMMIT=
RUN cargo build --release --locked -p stratadb-server -p stratadb-cli \
 && strip target/release/strata-server target/release/strata

FROM debian:bookworm-slim
# Non-root user with a fixed UID/GID; no shell login.
RUN groupadd --system --gid 10001 stratadb \
 && useradd --system --uid 10001 --gid stratadb --home-dir /data --shell /usr/sbin/nologin stratadb \
 && mkdir -p /data /etc/stratadb && chown stratadb:stratadb /data && chmod 0700 /data
COPY --from=build /src/target/release/strata-server /usr/local/bin/strata-server
COPY --from=build /src/target/release/strata /usr/local/bin/strata
USER 10001:10001
VOLUME ["/data"]
EXPOSE 7070
ENV STRATADB_DATA_DIR=/data
# No secrets are baked in: tokens are created at runtime (`strata-server token create`),
# TLS material is mounted read-only into /etc/stratadb/tls.
# Healthy = ready (GET /api/v1/ready). A server whose engine has failed still
# accepts connections but answers 503, and must be restarted. HTTPS first, as in
# CMD below; then plain HTTP, for a container started without TLS.
HEALTHCHECK --interval=15s --timeout=5s --start-period=30s --retries=3 \
  CMD strata-server healthcheck --addr 127.0.0.1:7070 --tls || strata-server healthcheck --addr 127.0.0.1:7070
ENTRYPOINT ["strata-server", "serve"]
CMD ["--listen", "0.0.0.0:7070", "--tls-cert", "/etc/stratadb/tls/cert.pem", "--tls-key", "/etc/stratadb/tls/key.pem"]
