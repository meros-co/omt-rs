# Vendored: libvmx (VMX codec)

- Upstream: https://github.com/openmediatransport/libvmx
- Pinned commit: `31724bb96530325a989bc157c8e07538d6f1c4db` (2026-10-20,
  "Only return 0 on eror in VMX_SaveTo")
- License: MIT (see LICENSE in this directory)

This is a vendored copy (not a submodule) so builds are reproducible and
offline-safe. Compiled for every target (Android, iOS, macOS, Windows, Linux)
by `crates/omt-rs/build.rs` via the `cc` crate; FFI wrapper at
`crates/omt-rs/src/vmx.rs`. Moved here from DrawLive (`rust/vendor/libvmx`)
when its OMT code became omt-rs.

## Local patches

One, kept as small as possible so an upstream refresh is easy to re-apply:

- `src/thread_tasks.h` — both condition-variable waits gained predicates.
  `TaskLoop` read `running` outside the lock and then waited, so a
  `Destroy` landing in between lost its wake-up and `thread.join()` hung
  forever (seen as `VMX_SetThreads` deadlocking when a sender starts while
  other encoders run); `Join` could also return on a spurious wake-up.

To update: clone upstream at the desired commit, replace this directory's
contents (keep this file), update the pinned commit above, and re-run the
Rust tests, including the interop suite against the official libomt.
