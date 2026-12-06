# Store-to-store image copy development record

Follow the [copy implementation plan](hpc-image-store-copy-implementation-plan.md) and its stage gates. The [copy design](hpc-image-store-copy-design.md) defines the feature behavior.

| Stage | Status |
| --- | --- |
| 1. Share transfer preparation and extend lock inheritance | Complete |
| 2. Build the internal copy preparation helper | Complete |
| 3. Add copy metadata and destination-local recovery | Complete |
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

## Stage 2 — 6 December 2026

Implemented in the working tree on `hpc-store-copy` from `915eb57`. The internal helper requires an initialized source and finishes any eligible destination setup before retaining either operational guard. It rejects equal canonical roots or equal permanent lock identities, then prepares the stores in canonical path order through the existing local recovery flow. It returns the shared source guard, exclusive destination guard, and canonical source path. Each newly opened operational lock descriptor is checked before waiting, including both reopens during source recovery.

The focused tests cover destination setup and rejected endpoints, both acquisition orders, recovery at each endpoint, and release of the first guard on second-lock timeout. Subprocess handshakes verify that the source is unlocked during destination setup and that replacing an inspected lock produces an identity error while the replacement is held. The alias test uses hard-linked fixture locks and verifies local device and inode identity detection.

| Command | Result |
| --- | --- |
| `cargo test --locked -p hpc-image-store --lib copy_preparation` | 7 passed, 1 ignored subprocess worker |
| `cargo test --locked -p hpc-image-store --lib locks::tests` | 8 passed, 1 ignored subprocess worker |
| `cargo test --locked -p hpc-image-store --lib recovery::tests` | 24 passed, 1 ignored subprocess worker |
| `cargo test --locked -p hpc-image-store --lib tests::separate_processes_obey_the_lock_matrix` | 1 passed |
| `cargo test --locked -p hpc-image-store --lib tests::operation_matrix_is_explicit` | 1 passed |
| `cargo check --locked -p hpc-image-store` | Passed |
| `git diff --check` | Passed |

The changed Rust files passed the following format check:

```sh
rustfmt --check --edition 2024 --config skip_children=true \
  crates/hpc-image-store/src/{lib,copy_preparation,locks,store,error,tests}.rs \
  crates/hpc-image-store/src/copy_preparation/tests.rs
```

The full runtime suite, strict Clippy, crate-wide formatting, and rustdoc checks remain scheduled for Stage 7. The lock order assumes all cooperating clients use consistent canonical names for the same stores. Cross-node behavior and deployment filesystems require site validation.

Stage 2 has no unresolved issues. Stage 3 is next and adds copy provenance and destination-local recovery records. Stage 4 will call the helper and remove its temporary dead-code allowance.

## Stage 3 — 6 December 2026

Implemented in the working tree on `hpc-store-copy` from `c7db869`. Ref
metadata schema 4 adds copy provenance and rejects a copy digest that differs
from the stored root. Mutation snapshot version 2 adds the copy kind and uses
the existing acquisition lifecycle under the destination guard. Store format
remains 2. The source path is descriptive metadata.

Synthetic tests cover recovery of an abandoned copy stage and a published
replacement with an unavailable source. Recovery preserves the published ref
and shared blobs and reclaims the retired content when it is unreferenced.
The tests also verify that schema-3 ref metadata and a version-1 active
snapshot are rejected with their on-disk contents preserved.

| Command | Result |
| --- | --- |
| `cargo test --locked -p hpc-image-store --lib --quiet` | 234 passed, 7 ignored subprocess helpers |
| `cargo test --locked -p hpc-image-store --test cli commands_finish_recorded_recovery_before_execution_and_keep_json_clean` | 1 passed |
| `cargo test --locked -p hpc-image-store --test cli inventory_formats_and_digest_export_use_the_collected_identities` | 1 passed |
| `cargo check --locked -p hpc-image-store --tests` | Passed |
| `git diff --check` | Passed |

The first library run exposed a test assertion that included directory
timestamps changed by normal record cleanup. Rebuilding the test binary while
that run was active also caused worker launches to fail. The rerun with the
corrected assertion passed. The changed Rust files passed
`rustfmt --check --edition 2024 --config skip_children=true`.

The test-target check compiled the opt-in Docker Hub smoke test. Its runtime
check was skipped. The broader runtime suite, strict
Clippy, crate-wide formatting, and rustdoc remain scheduled for Stage 7.
Stage 3 has no unresolved issues. Stage 4 will construct copy metadata and
start destination records through `Store::copy_from()`.
