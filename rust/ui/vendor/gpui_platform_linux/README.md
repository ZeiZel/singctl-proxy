# Vendored `gpui_platform_linux` 0.3.0 (Rust 1.99 compatibility)

This directory is a minimal vendored copy of the crates.io package
`gpui_platform_linux` 0.3.0 (Apache-2.0, upstream `zed-industries/gpui`,
git commit `531fd5df2f7fb9c6f8406f885c5254dfa5755ba9`, crate checksum
`661f1ddbc3dd778f083f4bdffc931dfc13ad02c6d4c1b6b434c4b85dbcf12f51`).

Only `src/linux/platform.rs` is modified: the unstable `str::trim_prefix`
call in `compositor_gpu_hint_from_dev_t::read_sysfs_hex_id` (line ~1690 of the
pristine crate) is replaced with the stable equivalent on the already-trimmed
string:

```rust
let trimmed = content.trim();
let trimmed = trimmed.strip_prefix("0x").unwrap_or(trimmed);
```

This preserves the original whitespace handling and behavior and keeps the
Linux ARM64/aarch64 desktop build working on Rust 1.99 (`rust:1.99-bookworm`).
No other source, dependency, or behavior changes are made.

Provenance files retained from the crate archive: `Cargo.toml`,
`Cargo.toml.orig`, `LICENSE-APACHE`, `.cargo_vcs_info.json`, and `src/`.
The vendored crate is selected through `[patch.crates-io]` in
`rust/Cargo.toml` and `rust/ui/Cargo.toml`.
