//! What this library needs from Apple's systems, asked of the linker by the
//! library itself, so an app that links it as a static library names none of
//! it. Cargo's and `#[link]`'s requests don't survive into a `.a`; a linker
//! option in an object file does, and Xcode's linker follows those of every
//! object it loads. [`REQUESTS`] makes sure it loads this one: each module that
//! calls the system refers to it.

// The VMX codec is C++.
core::arch::global_asm!(
    r#".linker_option "-lc++""#,
);

/// Refer to this from a `#[used]` static in every module that calls the system.
pub(crate) static REQUESTS: u8 = 0;
