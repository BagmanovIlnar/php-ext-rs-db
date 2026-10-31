# Test runner image: Rust + PHP (dev headers) + Oracle Instant Client (runtime)
# + PostgreSQL client (psql, used by tests/phpt/005_pool_recovery.phpt).
#
# The OCI driver links Oracle client libraries lazily at runtime, so the build
# itself does not need Instant Client; it is copied in only to run oci8 tests.
#
# Build context: repository root.
#
#   docker build -t rsdb-test -f docker/test/Dockerfile .

ARG RUST_VERSION=1.85
ARG PHP_VERSION=8.3
# Public Oracle image (no login); override for arm64 hosts or newer versions.
ARG IC_IMAGE=container-registry.oracle.com/database/instantclient:23.5

FROM ${IC_IMAGE} AS instantclient

FROM rust:${RUST_VERSION}-bookworm
ARG PHP_VERSION

# --- PHP (sury repo provides 8.2–8.5 for bookworm) + build deps + clients ---
RUN apt-get update && apt-get install -y --no-install-recommends \
      ca-certificates curl gnupg unzip \
      clang libclang-dev pkg-config libssl-dev \
      libaio1 postgresql-client \
    && install -d -m 0755 /etc/apt/keyrings \
    && curl -fsSL https://packages.sury.org/php/apt.gpg -o /etc/apt/keyrings/sury.gpg \
    && echo "deb [signed-by=/etc/apt/keyrings/sury.gpg] https://packages.sury.org/php/ bookworm main" \
        > /etc/apt/sources.list.d/sury.list \
    && apt-get update \
    && apt-get install -y --no-install-recommends \
        "php${PHP_VERSION}-cli" \
        "php${PHP_VERSION}-dev" \
    && rm -rf /var/lib/apt/lists/* \
    && ln -sf "/usr/bin/php${PHP_VERSION}" /usr/local/bin/php \
    && ln -sf "/usr/bin/php-config${PHP_VERSION}" /usr/local/bin/php-config

# --- Oracle Instant Client runtime libraries ---
COPY --from=instantclient /opt/oracle/instantclient_* /opt/oracle/instantclient
ENV LD_LIBRARY_PATH=/opt/oracle/instantclient

# Keep build artifacts inside the container: the source tree is bind-mounted
# from the host and must stay free of root-owned files.
ENV PHP_CONFIG=/usr/local/bin/php-config \
    CARGO_TARGET_DIR=/tmp/rsdb-target

WORKDIR /src
