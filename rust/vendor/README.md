Patched third-party crates, wired in through `[patch.crates-io]` in `rust/Cargo.toml`.

- `fff-notify-debouncer-full`: targets notify 9.0.0 (see the patch comment in `Cargo.toml`).
- `gpui-pre-wgpu` 0.3.16 (the Linux text system): `load_family` skips the Latin `m` check for
  user fallback faces, so a colour emoji font can sit in a font's fallback list. Without it the
  face is dropped and cosmic-text's Unix list picks DejaVu Sans (monochrome) for emoji.
