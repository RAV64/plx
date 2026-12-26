use plx_ghostty::{Optimize, Presence, verify_build};

/// The pinned version comes from the flake build itself (plx-ghostty-sys's
/// build script), so this needs no hand-kept commit hash.
#[test]
fn linked_library_is_the_pinned_stock_build() {
    let info = verify_build().unwrap();
    assert_eq!(info.optimize, Optimize::ReleaseSafe);
    // Stock: compiled in, and turned off per terminal (feed.rs checks).
    assert_eq!(info.kitty_graphics, Presence::CompiledIn);
}
