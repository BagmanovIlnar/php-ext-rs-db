# php-fpm image with rs_database_connect for one PHP version / thread-safety mode.
# Build context: repository root. PHP_IMAGE selects both the official cli image
# used to build (headers, php-config, gcc) and the fpm image used at runtime:
#
#   docker build --build-arg PHP_IMAGE=php:8.3     -f docker/web/Dockerfile -t rsdb-web:8.3 .
#   docker build --build-arg PHP_IMAGE=php:8.3-zts -f docker/web/Dockerfile -t rsdb-web:8.3-zts .
#
# Normally built by docker compose (profile `web`), see docker/web/up.sh.
ARG PHP_IMAGE=php:8.3

# --- Oracle Instant Client 23.7 basic-lite (public zip, x64 + arm64) -------------
FROM debian:bookworm-slim AS instantclient
ARG TARGETARCH
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates curl unzip \
 && case "$TARGETARCH" in \
      amd64) a=x64 ;; arm64) a=arm64 ;; *) echo "unsupported arch: $TARGETARCH" >&2; exit 1 ;; \
    esac \
 && curl -fsSL -o /tmp/ic.zip \
      "https://download.oracle.com/otn_software/linux/instantclient/2370000/instantclient-basiclite-linux.${a}-23.7.0.25.01.zip" \
 && unzip -q /tmp/ic.zip -d /opt/oracle \
 && rm -rf /tmp/ic.zip /var/lib/apt/lists/*

# --- build: official PHP cli image + Rust toolchain copied from the rust image ---
FROM ${PHP_IMAGE}-cli-bookworm AS builder
COPY --from=rust:1-slim-bookworm /usr/local/cargo /usr/local/cargo
COPY --from=rust:1-slim-bookworm /usr/local/rustup /usr/local/rustup
ENV PATH="/usr/local/cargo/bin:$PATH" \
    RUSTUP_HOME=/usr/local/rustup \
    CARGO_HOME=/usr/local/cargo \
    CARGO_TARGET_DIR=/target \
    PHP_CONFIG=/usr/local/bin/php-config
RUN apt-get update \
 && apt-get install -y --no-install-recommends libclang-dev pkg-config libssl-dev \
 && rm -rf /var/lib/apt/lists/*
WORKDIR /src
COPY Cargo.toml Cargo.lock build.rs ./
COPY core ./core
COPY .cargo ./.cargo
COPY src ./src
# Cache mounts keep crates.io and the compiled dependencies between the variants;
# build the variants sequentially (docker/web/up.sh): they share /target.
# ext-php-rs's build script does not notice a different PHP installation (same
# php-config path), so its cached bindings are dropped before every build.
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/target \
    cargo clean --release -p ext-php-rs \
 && cargo build --release --features postgres,oracle \
 && cp "$CARGO_TARGET_DIR/release/librs_database_connect.so" /tmp/rs_database_connect.so

# --- runtime: official php-fpm image + the extension + Instant Client ------------
FROM ${PHP_IMAGE}-fpm-bookworm
RUN apt-get update \
 && apt-get install -y --no-install-recommends libaio1 \
 && rm -rf /var/lib/apt/lists/*
COPY --from=instantclient /opt/oracle/instantclient_* /opt/oracle/instantclient
COPY --from=builder /tmp/rs_database_connect.so /tmp/rs_database_connect.so
RUN install -m 0755 /tmp/rs_database_connect.so "$(php-config --extension-dir)/rs_database_connect.so" \
 && rm /tmp/rs_database_connect.so \
 && printf 'extension=rs_database_connect.so\nzend.exception_ignore_args=On\n' \
      > /usr/local/etc/php/conf.d/20-rs_database_connect.ini
ENV LD_LIBRARY_PATH=/opt/oracle/instantclient
