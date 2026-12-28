#!/usr/bin/env bash
# Fails when the codec's code for x86-64 processors without AVX2 has an
# instruction those don't know. They would crash on most of them, and run
# lzcnt as another instruction with another result.
#
#     bash scripts/check-codec-cpu.sh
#
# On Linux, with clang. Needs objdump.
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."

target=x86_64-unknown-linux-gnu
for profile in debug release; do
    [ "$profile" = release ] && flag=--release || flag=
    # An empty folder, so that only this build's library is found.
    out="$(mktemp -d)"
    CARGO_TARGET_DIR="$out" cargo build -q -p omt-rs --target "$target" $flag
    lib="$(find "$out" -name libvmx.a)"
    [ "$(wc -l <<<"$lib")" = 1 ] && [ -n "$lib" ]
    code="$(objdump -d --no-show-raw-insn "$lib")"
    rm -rf "${out:?}"
    # The library is there and has the codec's functions in it.
    grep -q "VMX_DecodePlaneInternal" <<<"$code"
    found="$(awk -F'\t' 'NF > 1 { split($2, w, " "); print w[1] }' <<<"$code" | sort | uniq -c |
        grep -E ' (lzcnt|tzcnt|andn|bextr|bls(i|r|msk)|bzhi|pdep|pext|rorx|sarx|shlx|shrx|mulx|vfn?m(add|sub)[0-9a-z]*|v(broadcasti|inserti|extracti|perm(d|q|ps|pd)|psllv|psrlv|psrav|pgather|pblendd)[0-9a-z]*)[lqwb]?$' || true)"
    if [ -n "$found" ]; then
        echo "The code for processors without AVX2 needs them ($profile):" >&2
        echo "$found" >&2
        exit 1
    fi
done
echo "The code for processors without AVX2 has no instruction beyond AVX."
