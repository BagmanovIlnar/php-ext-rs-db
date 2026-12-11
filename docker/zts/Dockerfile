# ZTS stress image (bug.md §10.2): PHP built with --enable-zts from source (no
# distribution ships ZTS binaries) + the `parallel` extension (threads need ZTS)
# + Rust + Oracle Instant Client runtime. Build context: repository root.
#
#   docker compose -f docker/test/docker-compose.yml run --rm test-zts

ARG RUST_VERSION=1
ARG PHP_VERSION=8.3

# --- PHP ZTS from source ---------------------------------------------------------
FROM debian:bookworm-slim AS php-zts
ARG PHP_VERSION
RUN set -eux; \
    apt-get update; \
    apt-get install -y --no-install-recommends \
      build-essential autoconf bison re2c pkg-config libxml2-dev libssl-dev \
      libsqlite3-dev zlib1g-dev libonig-dev curl ca-certificates; \
    PHP_PATCH="$(curl -fsSL "https://www.php.net/releases/index.php?json&version=${PHP_VERSION}" \
      | sed -n 's/.*"version":"\([^"]*\)".*/\1/p' | head -n1)"; \
    echo "PHP ${PHP_PATCH}"; \
    { curl -fsSL --http1.1 --retry 5 --retry-delay 5 --max-time 600 \
        "https://www.php.net/distributions/php-${PHP_PATCH}.tar.gz" -o /tmp/php.tgz \
      || curl -fsSL --retry 5 --retry-delay 5 \
        "https://github.com/shivammathur/php-src-backup/releases/download/${PHP_PATCH}/php-${PHP_PATCH}.tar.gz" \
        -o /tmp/php.tgz; }; \
    mkdir -p /tmp/php-src; tar -xzf /tmp/php.tgz -C /tmp/php-src --strip-components=1; \
    cd /tmp/php-src; \
    ./configure --prefix=/opt/php-zts --enable-zts --enable-pcntl --enable-cli \
      --disable-all --enable-libxml --with-libxml --enable-xml --enable-sockets --with-pear; \
    make -j"$(nproc)"; make install; \
    cd /; rm -rf /tmp/php-src /tmp/php.tgz; \
    # `parallel` (threads for ZTS PHP) from the master branch (PHP 8.3+ API; the
    # 1.1.4 release does not compile against 8.3).
    curl -fsSL --retry 5 --retry-delay 5 \
      "https://github.com/krakjoe/parallel/archive/refs/heads/master.tar.gz" -o /tmp/parallel.tgz; \
    mkdir -p /tmp/parallel; tar -xzf /tmp/parallel.tgz -C /tmp/parallel --strip-components=1; \
    cd /tmp/parallel; /opt/php-zts/bin/phpize; ./configure --with-php-config=/opt/php-zts/bin/php-config; make -j"$(nproc)"; make install; \
    cd /; rm -rf /tmp/parallel /tmp/parallel.tgz /var/lib/apt/lists/*; \
    echo 'extension=parallel.so' > /opt/php-zts/lib/php.ini

# --- Oracle Instant Client 23.7 (public zip; container-registry.oracle.com needs login)
FROM debian:bookworm-slim AS instantclient
ARG TARGETARCH
RUN set -eux; \
    apt-get update; apt-get install -y --no-install-recommends ca-certificates curl unzip; \
    case "$TARGETARCH" in \
      amd64) a=x64 ;; arm64) a=arm64 ;; *) echo "unsupported arch: $TARGETARCH" >&2; exit 1 ;; \
    esac; \
    curl -fsSL -o /tmp/ic.zip \
      "https://download.oracle.com/otn_software/linux/instantclient/2370000/instantclient-basic-linux.${a}-23.7.0.25.01.zip"; \
    unzip -q /tmp/ic.zip -d /opt/oracle; \
    rm -rf /tmp/ic.zip /var/lib/apt/lists/*

FROM rust:${RUST_VERSION}-bookworm
RUN set -eux; \
    apt-get update; \
    apt-get install -y --no-install-recommends \
      clang libclang-dev pkg-config libssl-dev libaio1 libxml2 libonig5 libsqlite3-0 postgresql-client; \
    rm -rf /var/lib/apt/lists/*
COPY --from=php-zts /opt/php-zts /opt/php-zts
COPY --from=instantclient /opt/oracle/instantclient_* /opt/oracle/instantclient
RUN ln -sf /opt/php-zts/bin/php /usr/local/bin/php \
 && ln -sf /opt/php-zts/bin/php-config /usr/local/bin/php-config
ENV LD_LIBRARY_PATH=/opt/oracle/instantclient \
    PHP_CONFIG=/usr/local/bin/php-config \
    CARGO_TARGET_DIR=/tmp/rsdb-target
WORKDIR /src
