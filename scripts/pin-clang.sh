#!/usr/bin/env bash
# GitHub's ubuntu image ships several LLVMs. clang-sys then loads the NEWEST
# libclang it can find while bindgen takes the header search paths from `clang`
# on PATH. A libclang 22 parsing LLVM 21 headers fails with e.g.
#   xmmintrin.h:245: error: invalid conversion between vector type '__m128' and integer type 'int'
# (`__builtin_ia32_sqrtss` was removed in LLVM 22; PHP 8.5's zend_types.h
# includes <emmintrin.h>). Pin both to the toolchain `clang` resolves to:
#
#   eval "$(scripts/pin-clang.sh)"
set -euo pipefail

CLANG_PATH="$(readlink -f "$(command -v clang)")"
LIBCLANG_PATH="$(cd "$(dirname "$CLANG_PATH")/../lib" && pwd)"
"$CLANG_PATH" --version | head -1 >&2
echo "export CLANG_PATH='$CLANG_PATH'"
echo "export LIBCLANG_PATH='$LIBCLANG_PATH'"
