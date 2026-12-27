#!/usr/bin/env bash
# Builds the official OMT libraries (libvmx, libomtnet, libomt) from source
# for the interop tests, on Linux or macOS. Upstream publishes no Linux
# binaries, so source is the only route there; it is used everywhere for one
# code path.
#
#   scripts/build-libomt.sh [out-dir]      (default: target/libomt-ref)
#   LD_LIBRARY_PATH=$PWD/target/libomt-ref OMT_LIB_DIR=$PWD/target/libomt-ref \
#     cargo test --features interop --test interop
#   (DYLD_LIBRARY_PATH on macOS: libomt loads libvmx by name.)
#
# Needs git, the .NET 10 SDK (NativeAOT) and clang++.
set -euo pipefail
root="$(cd "$(dirname "$0")/.." && pwd)"
out="${1:-$root/target/libomt-ref}"
work="$out/_src"
mkdir -p "$work" "$out"

# The commits the tests were written against. Newer ones have changed the .NET
# they need and the way they build.
fetch() {
  local dir="$work/$1"
  [ -d "$dir/.git" ] || git init -q "$dir"
  git -C "$dir" cat-file -e "$2^{commit}" 2>/dev/null ||
    git -C "$dir" fetch -q --depth 1 "https://github.com/openmediatransport/$1.git" "$2"
  git -C "$dir" checkout -q --force "$2"
}
fetch libvmx 31724bb96530325a989bc157c8e07538d6f1c4db
fetch libomtnet 565a3c047bac3da8be9b6e02d76d8d88f0deeb9c
fetch libomt b573b0d51243bd94034036a1486932a74a9a5243

case "$(uname -s)-$(uname -m)" in
  Darwin-*)        script=buildmacuniversal.sh; ext=dylib; rid="" ;;
  Linux-aarch64)   script=buildlinuxarm64.sh;   ext=so;    rid=linux-arm64 ;;
  Linux-*)         script=buildlinuxx64.sh;     ext=so;    rid=linux-x64 ;;
  *) echo "unsupported host $(uname -s)-$(uname -m)" >&2; exit 1 ;;
esac

# libomt's NativeAOT shim compiles against libomtnet, so it goes first.
(cd "$work/libomtnet" && dotnet build libomtnet.sln -c Release)
(cd "$work/libvmx/build" && bash "$script")
(cd "$work/libomt/build" && bash "$script")

cp "$work/libvmx/build/libvmx.$ext" "$out/"
if [ -n "$rid" ]; then
  cp "$work/libomt/bin/Release/net10.0/$rid/native/libomt.$ext" "$out/"
else
  cp "$work/libomt/build/libomt.$ext" "$out/"
fi
echo "libomt + libvmx in $out"
