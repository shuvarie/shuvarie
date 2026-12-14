# Vendored `turso_core` 0.8.4

This is the crates.io `turso_core` 0.8.4 source, unmodified except for the
patch below. It is vendored through the `[patch.crates-io]` block in the
workspace `Cargo.toml` because the released crate does not build with the
`fts` feature on a toolchain where `allocator_api` is stable.

## The patch

Upstream commit `28972ff382` ("core/fts: call TursoVecInExt::new_in explicitly
so fts builds on nightly") removes the `#[cfg(not(nightly))]` import of
`TursoVecInExt` and calls the trait method through UFCS at every `DynVec`
construction site in `index_method/fts/`:

- `index_method/fts/directory.rs`

  - `use crate::alloc::{…, TursoVecInExt};` (no longer `cfg(not(nightly))`)
  - `buffer: <DynVec<u8> as TursoVecInExt<u8, DynAllocator>>::new_in(self.allocator.clone())`

Without it, `DynVec::new_in(..)` resolves to the inherent `Vec::new_in` (stable
as of `allocator_api`) and fails with

```
expected `Global`, found `DynAllocator`
```

## Removing the vendored copy

When a released `turso_core` (and the `turso` SDK version Toasty's driver
accepts) contains the fix, delete `vendor/turso_core` and the
`[patch.crates-io]` block in the workspace `Cargo.toml`.
