#!/usr/bin/env bash
# GitHub's ubuntu image ships several LLVMs. clang-sys then loads the NEWEST
# libclang it can find while bindgen takes the header search paths from `clang`
# on PATH. A libclang 22 parsing LLVM 21 headers fails with e.g.
#   xmmintrin.h:245: error: invalid conversion between vector type '__m128' and integer type 'int'
# (`__builtin_ia32_sqrtss` was removed in LLVM 22; zend_types.h includes <emmintrin.h>).
# Pin both to the toolchain `clang` resolves to, and make the pin stick for the
# following workflow steps (GITHUB_ENV), not only for the shell that evals this:
#
#   eval "$(scripts/pin-clang.sh)"
set -euo pipefail

CLANG_PATH="$(readlink -f "$(command -v clang)")"
MAJOR="$("$CLANG_PATH" --version | sed -n 's/^.*version \([0-9]*\).*/\1/p' | head -n1)"
LIBCLANG_PATH="$(cd "$(dirname "$CLANG_PATH")/../lib" && pwd)"
"$CLANG_PATH" --version | head -1 >&2

# The image may carry `clang-N` without `libclang-N`: install the matching dev package.
if ! ls "$LIBCLANG_PATH"/libclang-*.so* >/dev/null 2>&1; then
  SUDO=""; [ "$(id -u)" = 0 ] || SUDO="sudo"
  $SUDO apt-get install -y "libclang-${MAJOR}-dev" >&2
fi
ls "$LIBCLANG_PATH"/libclang-*.so* >&2

echo "export CLANG_PATH='$CLANG_PATH'"
echo "export LIBCLANG_PATH='$LIBCLANG_PATH'"
if [ -n "${GITHUB_ENV:-}" ]; then
  printf 'CLANG_PATH=%s\nLIBCLANG_PATH=%s\n' "$CLANG_PATH" "$LIBCLANG_PATH" >> "$GITHUB_ENV"
fi
