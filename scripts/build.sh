#!/usr/bin/env bash
# Unified build script (bug.md §10.1) — the one place CI and Release build, load-test,
# package and checksum the extension. Inputs (env, all optional):
#
#   PHP_VERSION         8.1 .. 8.6          (default: from the `php` on PATH)
#   PHP_TS              nts | zts           (default: from `php`)
#   TARGET_OS           linux | macos | windows   (default: uname)
#   TARGET_ARCH         x86_64 | aarch64 ...      (default: uname -m)
#   DATABASE_FEATURES   cargo features, comma separated (default: postgres,oracle)
#   RSDB_VERSION        archive version tag (default: git describe / "dev")
#   RSDB_PROFILE        release | debug     (default: release; debug = no LTO, target/debug)
#   RSDB_SKIP_PACKAGE=1 build + load only
#
# Output: dist/rs_database_connect-<ver>-<os>-<arch>-php<ver>-<ts>.(tar.gz|zip)(.sha256)
#         and prints the archive path on the last line.
set -euo pipefail

cd "$(dirname "$0")/.."

OS="${TARGET_OS:-}"
case "$(uname -s)" in
  Linux)   OS="${OS:-linux}";   NATIVE="so" ;;
  Darwin)  OS="${OS:-macos}";   NATIVE="dylib" ;;
  MINGW*|MSYS*|CYGWIN*) OS="${OS:-windows}"; NATIVE="dll" ;;
  *) echo "unsupported OS: $(uname -s)" >&2; exit 1 ;;
esac
ARCH="${TARGET_ARCH:-$(uname -m)}"
FEATURES="${DATABASE_FEATURES:-postgres,oracle}"
PROFILE="${RSDB_PROFILE:-release}"
VER="${RSDB_VERSION:-$(git describe --tags --always 2>/dev/null || echo dev)}"
export CARGO_TERM_COLOR=always

# ---- PHP version / thread safety (from the toolchain, unless given) -------------
if [[ -z "${PHP_VERSION:-}" || -z "${PHP_TS:-}" ]]; then
  read -r php_ver php_ts < <(php -r 'echo PHP_MAJOR_VERSION.".".PHP_MINOR_VERSION, " ", PHP_ZTS ? "zts" : "nts";')
  PHP_VERSION="${PHP_VERSION:-$php_ver}"
  PHP_TS="${PHP_TS:-$php_ts}"
fi
echo "==> $OS/$ARCH PHP $PHP_VERSION $PHP_TS features=$FEATURES profile=$PROFILE version=$VER"

# ---- Windows: ext-php-rs needs nightly + rust-lld; no php-config there -----------
if [[ "$OS" == "windows" ]]; then
  unset PHP PHP_CONFIG || true
  export RUSTUP_TOOLCHAIN=nightly
  export RUSTFLAGS="-C linker=rust-lld"
else
  export PHP_CONFIG="${PHP_CONFIG:-$(command -v php-config)}"
  "$PHP_CONFIG" --version
fi
php -v | head -n 1

# ---- Build ------------------------------------------------------------------------
OUT_DIR="${CARGO_TARGET_DIR:-target}/$PROFILE"
if [[ "$PROFILE" == "debug" ]]; then
  cargo build --no-default-features --features "$FEATURES"
else
  cargo build --release --no-default-features --features "$FEATURES"
fi
SRC="$OUT_DIR/librs_database_connect.$NATIVE"
if [[ "$OS" == "windows" ]]; then SRC="$OUT_DIR/rs_database_connect.dll"; fi
test -f "$SRC"

# ---- Load-test in the target PHP --------------------------------------------------
if [[ "$OS" == "windows" ]]; then DIR="$(pwd -W)"; else DIR="$PWD"; fi
# absolute paths (CARGO_TARGET_DIR) are used as-is; relative ones are made absolute
if [[ "$SRC" = /* ]]; then EXT_PATH="$SRC"; else EXT_PATH="${DIR}/${SRC}"; fi
php -d "extension=${EXT_PATH}" -r '
  exit(extension_loaded("rs_database_connect") && class_exists("RsDataBaseConnect")
       && ini_get("rs_database_connect.lob_max_bytes") !== false ? 0 : 1);'
echo "==> extension loads in PHP $PHP_VERSION $PHP_TS"

# ---- Dynamic dependencies (what the server needs without a Rust toolchain) -------
DEPS="$OUT_DIR/rs_database_connect.deps.txt"
case "$OS" in
  linux)  ldd "$SRC" | awk '{print $1}' | grep -Ev '^(linux-vdso|ld-linux|/lib)' | sort -u > "$DEPS" || true ;;
  macos)  otool -L "$SRC" | awk 'NR>1 {print $1}' | sort -u > "$DEPS" ;;
  windows) if command -v objdump >/dev/null 2>&1; then objdump -p "$SRC" | awk '/DLL Name/ {print $3}' | sort -u > "$DEPS"; else echo "(objdump not available)" > "$DEPS"; fi ;;
esac
echo "==> dynamic dependencies:"; cat "$DEPS"
# Oracle's libclntsh is loaded by ODPI-C at runtime (dlopen), not linked; note it.
if [[ ",$FEATURES," == *oracle* ]]; then echo "libclntsh.so (Oracle Instant Client, loaded at runtime via ODPI-C)" >> "$DEPS"; fi
if [[ ",$FEATURES," == *postgres* ]]; then echo "libssl/libcrypto (OpenSSL, for sslmode)" >> "$DEPS"; fi

[[ "${RSDB_SKIP_PACKAGE:-0}" == "1" ]] && exit 0

# ---- Package ----------------------------------------------------------------------
STAGE="dist/rs_database_connect"
rm -rf dist && mkdir -p "$STAGE"
cp "$SRC" "$STAGE/rs_database_connect.$NATIVE"
[[ "$OS" == "windows" ]] && cp "$SRC" "$STAGE/php_rs_database_connect.dll"
cp stubs/rs_database_connect.stub.php "$STAGE/"
cp "$DEPS" "$STAGE/DEPS.txt"
INI="$STAGE/rs_database_connect.ini"; [[ "$OS" == "windows" ]] && INI="$STAGE/php.ini.snippet"
printf '%s\n' \
  'extension=rs_database_connect' \
  'zend.exception_ignore_args=On' \
  'rs_database_connect.max_connections_per_process=2' \
  'rs_database_connect.pool_wait_timeout_ms=30000' \
  'rs_database_connect.idle_validate_ms=60000' \
  'rs_database_connect.session_reset=1' \
  'rs_database_connect.lob_max_bytes=16777216' \
  'rs_database_connect.stmt_cache_size=20' \
  > "$INI"
cat > "$STAGE/INSTALL.txt" <<EOF
rs_database_connect $VER
Platform: $OS $ARCH
PHP: $PHP_VERSION $PHP_TS
Drivers: $FEATURES (Oracle needs the Instant Client at runtime, see DEPS.txt)

1. Copy the binary into the PHP extension directory (php-config --extension-dir; Windows: php_rs_database_connect.dll)
2. Enable it: extension=rs_database_connect (ini snippet: $(basename "$INI"))
3. For Oracle: install the Instant Client and put it on LD_LIBRARY_PATH (macOS: DYLD_LIBRARY_PATH; Windows: PATH)
4. Restart the SAPI; php -m | grep rs_database_connect
EOF
if [[ "$OS" == "windows" ]]; then
  ARCHIVE="rs_database_connect-$VER-$OS-$ARCH-php$PHP_VERSION-$PHP_TS.zip"
  (cd dist && 7z a -tzip "../$ARCHIVE" rs_database_connect >/dev/null)
else
  ARCHIVE="rs_database_connect-$VER-$OS-$ARCH-php$PHP_VERSION-$PHP_TS.tar.gz"
  tar -C dist -czf "$ARCHIVE" rs_database_connect
fi
if command -v sha256sum >/dev/null 2>&1; then sha256sum "$ARCHIVE" | tee "$ARCHIVE.sha256"; else shasum -a 256 "$ARCHIVE" | tee "$ARCHIVE.sha256"; fi
echo "$ARCHIVE"
