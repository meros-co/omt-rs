#!/usr/bin/env bash
# The codec's tests on Linux and macOS with the C++ code under clang's address
# sanitizer, which finds reads and writes outside its buffers.
#
#     bash scripts/test-codec-asan.sh [test filter]
#
# Needs clang with its sanitizer runtime.
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."

# With a --target, cargo leaves build scripts out of RUSTFLAGS.
target="$(rustc -vV | sed -n 's/^host: //p')"
export CXX=clang++
export CXXFLAGS="-fsanitize=address -fno-omit-frame-pointer -g"
export RUSTFLAGS="-Clinker=clang -Clink-arg=-fsanitize=address"
if [ "$(uname)" = Darwin ]; then
    # rustc links with -nodefaultlibs there, and clang then leaves its
    # sanitizer runtime out: name it, and where the test finds it.
    runtime="$(clang -print-resource-dir)/lib/darwin"
    RUSTFLAGS="$RUSTFLAGS -Clink-arg=$runtime/libclang_rt.asan_osx_dynamic.dylib -Clink-arg=-Wl,-rpath,$runtime"
fi
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-target}/asan"
cargo test -p omt-rs --lib --target "$target" -- "${1:-vmx::}"
