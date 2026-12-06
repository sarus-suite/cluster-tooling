# Store-to-store image copy development record

Follow the [copy implementation plan](hpc-image-store-copy-implementation-plan.md) and its stage gates. The [copy design](hpc-image-store-copy-design.md) defines the feature behavior.

| Stage | Status |
| --- | --- |
| 1. Share transfer preparation and extend lock inheritance | Complete |
| 2. Build the internal copy preparation helper | Pending |
| 3. Add copy metadata and destination-local recovery | Pending |
| 4. Implement `Store::copy_from()` end to end | Pending |
| 5. Verify real transfers and interrupted recovery | Pending |
| 6. Expose copy in the low-level CLI | Pending |
| 7. Verify the crate and record the final results | Pending |

## Baseline

The [implementation plan](hpc-image-store-copy-implementation-plan.md) records that strict Clippy stopped on existing `raster` warnings and the crate format check flagged existing trailing whitespace in `src/provisioner.rs` at `ded15f8`. Recheck both in Stage 7.

## Stage 1 — 5 December 2026

Implemented in the working tree on `hpc-store-copy` from `bd57c33`. The subprocess runner now accepts a slice of lock descriptors and clears close-on-exec on those descriptors in the child. Existing transfers pass one descriptor, and probes and inspection commands pass an empty slice. Export uses a shared, guard-bound source validation helper. Import, export, and pull use one helper for Skopeo help probes and exact flag matching.

The existing descriptor test now checks inheritance with zero, one, and two requested descriptors while an unrelated guard stays held. It also checks that the parent descriptors retain close-on-exec after each run.

| Command | Result |
| --- | --- |
| `cargo test --locked -p hpc-image-store --lib subprocess::tests` | 1 passed |
| `cargo test --locked -p hpc-image-store --lib transfer::tests` | 42 passed, 1 ignored subprocess worker |
| `cargo test --locked -p hpc-image-store --lib pull::tests` | 20 passed, 1 ignored subprocess worker |
| `git diff --check` | Passed |

The first Cargo attempt could not open the build lock because the configured target directory was read-only in the sandbox. All three filters passed on retry with write access to the build cache. The changed Rust files also passed this format check:

```sh
rustfmt --check --edition 2024 --config skip_children=true \
  crates/hpc-image-store/src/subprocess.rs \
  crates/hpc-image-store/src/transfer.rs \
  crates/hpc-image-store/src/pull.rs \
  crates/hpc-image-store/src/recovery/tests.rs \
  crates/hpc-image-store/src/transfer/skopeo_interruption_tests.rs \
  crates/hpc-image-store/src/transfer/tests.rs
```

The broader test suite, strict Clippy, crate-wide formatting, and rustdoc checks are deferred to the Stage 7 sweep. Stage 1 has no unresolved issues. Stage 2 is next and covers initialization, endpoint identity checks, and ordered acquisition of the two store guards.
