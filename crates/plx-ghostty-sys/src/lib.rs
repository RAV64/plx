//! Raw FFI bindings to libghostty-vt, generated from the Ghostty vt-1.1.0
//! headers.
//!
//! Do not use this crate directly; `plx-ghostty` is the only permitted
//! dependent (enforced by deny.toml). The bindings are committed, not
//! generated at build time; regenerate them after bumping the Ghostty pin:
//!
//! ```text
//! cargo run --manifest-path xtask/Cargo.toml -- ghostty-bindings
//! ```
//!
//! Kitty graphics functions are excluded from the bindings because plx
//! turns that protocol off on every terminal, so any use is a compile
//! error. `plx_ghostty::Feature` lists the features plx turns off.

#![no_std]

mod bindings;

pub use bindings::*;

/// The version of the libghostty-vt this crate links: the pkg-config
/// `Version:` of the pinned flake build (e.g. `1.1.0-dev+58deb5f-nix`). The
/// linked library reports the same string through `ghostty_build_info`.
pub const LINKED_VERSION: &str = env!("PLX_GHOSTTY_VT_VERSION");
