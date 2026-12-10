# Store-to-store image copy development record

> Historical development record. See the [architecture](../architecture.md)
> for current behavior and the [validation guide](../validation.md) for maintained checks.

This record follows the [copy implementation plan](hpc-image-store-copy-implementation-plan.md)
and [copy design](hpc-image-store-copy-design.md).

| Stage | Status |
| --- | --- |
| 1. Share transfer preparation and extend lock inheritance | Complete |
| 2. Build the internal copy preparation helper | Complete |
| 3. Add copy metadata and destination-local recovery | Complete |
| 4. Implement `Store::copy_from()` end to end | Complete |
| 5. Verify real transfers and interrupted recovery | Complete |
| 6. Expose copy in the low-level CLI | Complete |
| 7. Verify the crate and record the final results | Complete |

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

## Stage 4 — 6 December 2026

Implemented in the working tree on `hpc-store-copy` from `77336bc`.
`Store::copy_from()` prepares both endpoints, pins the committed source, and
runs Skopeo with both operation locks and private destination staging. It
checks the staged manifest against the pinned digest, builds fresh ref
metadata with immediate copy provenance, and reports success after durable
publication and cleanup.

The six focused tests cover literal naming, replacement and reclamation,
metadata and notes, and failures before and after recording starts. The
controlled Skopeo substitute checks both inherited descriptors and the
transfer arguments. Failure tests verify that rejected staged content leaves
the destination record in the acquiring phase and preserves the existing ref
and live CAS. During test development, the initial test helper lacked the
source argument. A subsequent run exposed a malformed fixture that needed to
be restored before seeding another ref and an assertion that expected the
field name in the graph error. The corrected gate passed.

| Command | Result |
| --- | --- |
| `cargo test --locked -p hpc-image-store --lib copy::tests` | 6 passed |
| `cargo check --locked -p hpc-image-store` | Passed |
| `git diff --check` | Passed |

The changed Rust files passed this format check:

```sh
rustfmt --check --edition 2024 --config skip_children=true \
  crates/hpc-image-store/src/{copy,error,lib,metadata,transfer}.rs \
  crates/hpc-image-store/src/copy/tests.rs
```

Stage 4 has no unresolved issues. Stage 5 covers real Skopeo transfers and
interrupted recovery. Stage 6 covers CLI tests. The broader suite, strict
Clippy, crate-wide formatting, and rustdoc remain scheduled for Stage 7.

The copy naming rule was refined during Stage 4 review. Every explicit
destination requires a tag. A digest-only source supplies a generated tag
only when the destination is omitted. The focused copy tests passed again
(6 passed), and `cargo test --locked -p hpc-image-store --lib naming` passed
all 5 copy, import, and pull naming tests.

Stage 4 review also found that Skopeo 1.18.0 can collapse `alias/..` before
following the symlink. Local OCI fixtures reproduced both a source read and
destination layout and blob writes at the lexically shortened paths.
Copy now verifies the canonical roots against the held lock descriptors and
checks the source layout, shared blobs, and destination staging parent
before beginning the mutation. Skopeo receives canonical paths for both
endpoints. The new regressions exercise aliases with decoy stores and a
colon in the canonical path on either endpoint.

| Command | Result |
| --- | --- |
| `cargo test --locked -p hpc-image-store --lib copy::tests` | 8 passed |
| `cargo test --locked -p hpc-image-store --lib copy_preparation` | 7 passed, 1 ignored subprocess helper |
| `cargo check --locked -p hpc-image-store` | Passed |
| `git diff --check HEAD` | Passed |

The changed Rust files passed this format check:

```sh
rustfmt --check --edition 2024 --config skip_children=true \
  crates/hpc-image-store/src/{copy,copy_preparation,locks}.rs \
  crates/hpc-image-store/src/copy/tests.rs
```

## Stage 5 — 6 December 2026

Implemented in the working tree on `hpc-store-copy` from `79e0592`. With
Skopeo 1.18.0, real OCI-to-OCI copies preserved the foreign-architecture
manifest and its config byte for byte. Every destination blob had a separate
inode on the same filesystem, and the source snapshot was unchanged. After
source removal, a third store copied the image and recorded the intermediate
store as its immediate source.

Opposite-direction workers both completed after a rendezvous immediately
before operational locking. A controlled transfer child survived termination
of its copy worker and continued to exclude source writers and destination
recovery while admitting source readers. After the child exited, destination
listing removed the abandoned stage with the source directory absent.
Separate failures at `ref.destination-sync` and `recovery.record-remove`
reported possible publication visibility. Destination listing recovered both
cases after source removal and preserved the committed ref and content.

| Command | Result |
| --- | --- |
| `skopeo --version` | 1.18.0 |
| `cargo test --locked -p hpc-image-store --lib copy::lifecycle_tests` | 4 passed, 1 ignored subprocess entry point exercised by the parent tests |
| `cargo test --locked -p hpc-image-store --lib copy::tests` | 8 passed |
| `git diff --check` | Passed |

The following format check passed:

```sh
rustfmt --check --edition 2024 --config skip_children=true \
  crates/hpc-image-store/src/{copy,copy_preparation,test_support}.rs \
  crates/hpc-image-store/src/copy/lifecycle_tests.rs
```

Stage 5 has no unresolved issues. The tests ran on a local filesystem.
Cross-node locking and crash durability on Lustre and VAST require deployment
validation. The crate-wide sweep remains scheduled for Stage 7. Stage 6 is
next and adds the low-level CLI command and its tests.

## Stage 6 — 6 December 2026

Implemented in the working tree on `hpc-store-copy` from `ca6757b`.
The CLI now exposes `Store::copy_from()` with literal selectors, replacement,
notes, and human or JSON output. An explicit `--platform` is a usage error
before either store is prepared. The user guide includes default-name and
renamed copy examples and explains how to interpret failures after publication.

The CLI tests use a controlled Skopeo executable to transfer a synthetic
manifest and config from the source store and verify that a dummy Podman
executable is never invoked. The unprivileged cleanup test verifies that both
output modes report possible publication on stderr with status 1 and empty
stdout. Destination listing then recovers and retains the ref with the source
path unavailable.

| Command | Result |
| --- | --- |
| `cargo test --locked -p hpc-image-store --test cli` | 36 passed, 1 ignored unprivileged worker entry point. Its owning test exercised the unprivileged cases. |
| `git diff --check` | Passed |

The changed Rust files passed this format check:

```sh
rustfmt --check --edition 2024 --config skip_children=true \
  crates/hpc-image-store/src/main.rs crates/hpc-image-store/tests/cli.rs
```

Stage 6 has no unresolved issues. These CLI checks ran on a local filesystem
with a controlled transfer tool. Stage 5 records real Skopeo transfer results.
Stage 7 is next and covers the crate-wide checks and validation summary.

## Stage 7 verification

On 7 December 2026, ran the crate-wide sweep on `hpc-store-copy` at
`d1f5106` with the Stage 7 guide edits. The local Linux x86-64 runner used
Rust and Cargo 1.99.1, Skopeo 1.18.0, and Podman 5.4.2. The copy fixtures
used local temporary directories. The Podman round trip used the test's
disposable overlay storage.

| Command | Result |
| --- | --- |
| `cargo check --locked -p hpc-image-store` | Passed |
| `cargo test --locked -p hpc-image-store` | Passed. See the target counts below. |
| `cargo clippy --locked -p hpc-image-store --all-targets -- -D warnings` | Exit 101. Stopped on 114 lint errors in the unchanged `raster` dependency, consistent with the baseline. |
| `cargo fmt -p hpc-image-store -- --check` | Passed. The baseline trailing whitespace in `src/provisioner.rs` was already gone. |
| `RUSTDOCFLAGS="-D warnings" cargo doc --locked -p hpc-image-store --no-deps` | Passed. The generated guide links to the copy method, types, and recovery error. |
| `git diff --check` | Passed |
| `cargo clippy --locked -p hpc-image-store --all-targets --no-deps -- -D warnings` | Initially flagged `chunks_exact(2)` in the copy metadata test. Passed after switching to `as_chunks`. |
| `cargo test --locked -p hpc-image-store --lib copy` | Passed after the lint correction. 27 passed, 2 worker entry points ignored. |

| Full runtime target | Passed | Ignored |
| --- | ---: | ---: |
| Library | 246 | 8 |
| CLI binary unit tests | 0 | 0 |
| CLI integration | 36 | 1 |
| Image service provisioning | 11 | 0 |
| Image service removal | 5 | 0 |
| Real Podman/Skopeo round trip | 1 | 0 |
| Controlled registry | 5 | 1 |
| Doctests | 8 | 0 |

The first test attempt could not open the configured Cargo build lock in
the restricted sandbox. It passed with build-cache and runtime access. The
library and CLI worker entry points were invoked by their owning tests. The
live Docker Hub smoke test remained ignored as an opt-in check.

The sweep confirmed foreign-architecture digest preservation and onward copy
after source removal, both lock orders and concurrent opposite-direction copies,
surviving-child lock inheritance, destination recovery without the source, and
CLI naming, JSON, and post-publication errors. The local alias tests exercise
canonical path equality and lock identity through a hard link. Cross-node locking,
visibility, filesystem primitives, and crash durability on Lustre and VAST
require deployment-site testing.

The maintained guides now describe the verified feature. This record, the
design, and the implementation plan are archived with the stage history intact.
