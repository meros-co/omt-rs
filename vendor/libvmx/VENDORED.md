# Vendored: libvmx (VMX codec)

- Upstream: https://github.com/openmediatransport/libvmx
- Pinned commit: `31724bb96530325a989bc157c8e07538d6f1c4db` (2026-10-20,
  "Only return 0 on eror in VMX_SaveTo")
- License: MIT (see LICENSE in this directory)

This is a vendored copy (not a submodule) so builds are reproducible and
offline-safe. Compiled for every target (Android, iOS, macOS, Windows, Linux)
by `crates/omt-rs/build.rs` via the `cc` crate; FFI wrapper at
`crates/omt-rs/src/vmx.rs`.

## Local patches

Eleven, kept as small as possible so an upstream refresh is easy to re-apply:

- `src/thread_tasks.h` — both condition-variable waits gained predicates.
  `TaskLoop` read `running` outside the lock and then waited, so a
  `Destroy` landing in between lost its wake-up and `thread.join()` hung
  forever (seen as `VMX_SetThreads` deadlocking when a sender starts while
  other encoders run); `Join` could also return on a spurious wake-up.
- `src/vmxcodec.cpp` — the 0xFF bytes that stop the decoder at the end of a
  damaged AC stream were too few: upstream reserves one bit per pixel, and the
  code they hold takes two. A full stream of garbage still read past the
  buffer. They now follow the buffer instead of taking up its end, so the
  longest stream the codec takes (`MaxStreamLength`) is what it always was.
- `src/vmxcodec_common.h`, `VMX_CreateAlignedStrideBuffer` — for a width that
  isn't a multiple of 32 or 64 pixels the converters work in a buffer with
  padded rows, and took a caller's stride that equals the padded one to mean
  that there is no such buffer. The decoded picture was then never copied out,
  the encoder read memory nobody had written, and the buffer leaked.
- `src/vmxcodec_common.h` (`VMX_LAST_ROW`), `src/vmxcodec_x86.cpp` and
  `src/vmxcodec_arm.cpp` (`VMX_UYVYToPlanar`, `VMX_YUY2ToPlanar`,
  `VMX_BGRAToYUV4224`) — these write whole vectors, up to 24 pixels past a row
  whose width isn't a multiple of 32. After a slice's last row those are the
  next slice's first pixels, which another thread may be encoding. The last
  row now goes through a buffer of its own.
- `src/vmxcodec_common.h`, `VMX_CopyToAlignedStrideBuffer` — the padding of
  those rows gets encoded as well and was uninitialized memory. It repeats the
  row's last pixels now.
- `src/thread_tasks.h`, `DestroyTasks` — frees the array of tasks too.
- `src/vmxcodec_x86.cpp` — the path for processors without AVX2 counted zeros
  with `lzcnt`, which those run as `bsr`: other numbers, so wrong pictures. It
  uses `bsr` and `bsf` now, with 64 (or 32) for zero.
- `src/vmxcodec.cpp`, `VMX_DecodeBGRX` — filled the alpha plane with 255 for as
  many rows as the picture has. An interlaced 1080 picture uses 1088 rows, so
  rows 1073, 1075, 1077 and 1079 kept the alpha of the last picture that had
  one. It fills the aligned height now.
- `src/vmxcodec.cpp`, `VMX_FillLastBlocks` — a field of an interlaced 1080
  picture has 540 rows, so it ends within its last 8x8 blocks, and the 4 rows
  below it held whatever was in memory. That showed as ringing in the last 8
  rows of the picture; progressive pictures whose height isn't a multiple of 8
  had the same. Those rows repeat the last one now. Decoders cut them off as
  before.
- `src/vmxcodec.cpp`, `src/vmxcodec.h`, `src/vmxcodec_common.h`,
  `exports.def` — `VMX_EncodeRGBX` and `VMX_EncodeRGBA`, which take red first
  and blue third with the color factors in that order. Swapping the bytes beforehand took longer
  than encoding at 2160p.

- `src/vmxcodec.cpp`, `VMX_Create` — MSVC's build took AVX2 from CPUID's leaf 7
  alone. Some processors without that leaf answer with another one's bits, and
  a system that doesn't save AVX registers can't run it. It checks both now, as
  `vmx_cpu.h` does for the other compilers.

## Compiler flags on x86-64

They are part of the `vmxcodec_x86.cpp` patch. `vmxcodec.cpp` and `vmxcodec_x86.cpp` run on
processors without AVX2, so they get SSE4.1 and nothing more (`-msse4.1`; MSVC
needs no flag for it). Upstream's scripts for Windows give them `/arch:AVX`,
and the codec then crashes on a processor without AVX. Upstream's scripts give all files `-mavx2 -mlzcnt -mbmi`, and the
compiler then puts instructions like `andn` and `bextr` into them, which crash
there. Only `vmxcodec_avx2.cpp` gets those flags (`/arch:AVX2`).
`scripts/check-codec-cpu.sh` looks for such instructions in the built library.

On a processor without SSE4.1 the codec can't run. `VmxInstance::new` checks for
it, and the error says so.

## Tests

The tests in `crates/omt-rs/src/vmx.rs` cover the patches, and
`scripts/test-codec-asan.sh` runs those under the address sanitizer. They
encode every kind of picture the codec takes (BGRA, BGRX, UYVY, UYVA, YUY2,
NV12, YV12, P216, PA16) and decode to every layout but the previews,
progressive and interlaced, on both x86-64 paths. `VMX_EncodePlanar`, the
preview decoders and the BGRX to UYVY converters aren't covered.

To update: clone upstream at the desired commit, replace this directory's
contents (keep this file), update the pinned commit above, and re-run the
Rust tests, including the interop suite against the official libomt.
