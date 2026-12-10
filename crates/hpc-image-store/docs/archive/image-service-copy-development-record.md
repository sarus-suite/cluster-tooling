# ImageService copy development record

This record follows the [implementation plan](image-service-copy-implementation-plan.md)
and [feature design](image-service-copy-design.md).

| Stage | Status |
| --- | --- |
| 1. Verify the Store prerequisite and normalization | Complete |
| 2. Add the service API and endpoint routing | Complete |
| 3. Verify the service boundary end to end | Complete |
| 4. Verify and close out the crate | Complete |

## Stage 1 — Store prerequisite and normalization

Work started on `image-service-copy` at
`de491d35d5ddb3769123d7196bca579e01ffa31c`.

Every explicit copy destination must have a tag after normalization. A bare
destination such as `base` becomes `docker.io/library/base:latest`. An explicit
digest-only destination such as `base@sha256:<digest>` returns
`Error::InvalidCopyDestination` from Store, even when the source supplies a
digest. A destination with both a tag and digest uses the tag and reports the
ignored digest. When the destination is omitted and the source has only a
digest, Store uses the first 12 hexadecimal digits of that digest as the tag.
The digest-only destination example in the design describes a different result.
Stage 4 will update the example to match the agreed Store contract.
[Store naming rules](../architecture.md#selectors-and-local-lookup) · [Design §4](image-service-copy-design.md#4-reference-normalization-normalize-early-once-at-imageservice)

The existing Store tests verified literal names, digest-derived naming for an
omitted destination, ignored destination digests, and rejection of a
digest-only destination before setup. The normalization tests now cover
registry ports with default and explicit tags, a combined tag and digest, and
the typed parse error for `alpine:`. The existing digest-only case still checks
that normalization preserves the digest without adding a tag.

| Command | Result |
| --- | --- |
| `cargo test --locked -p hpc-image-store --lib copy::tests` | 8 passed before editing the normalization tests |
| `cargo test --locked -p hpc-image-store --lib normalization_tests` | 2 passed |
| `rustfmt --check --edition 2024 --config skip_children=true crates/hpc-image-store/src/provisioner.rs` | Passed |
| `git diff --check` | Passed |

The Stage 1 gate passed on the first attempt. During planning, the baseline
normalization run needed a retry with write access to the configured Cargo
cache. The full crate sweep remains scheduled for Stage 4.

## Stage 2 — Service API and endpoint routing

Implemented and verified in the working tree on `image-service-copy` at
`addb5dd079bd14e04e15ae76c939141ac4d06ae2`.

`ImageService::copy_image()` rejects missing endpoint options and malformed
references before setup. It uses the configured store for an omitted endpoint,
holds the effective destination's provisioner lock, and delegates to
`Store::copy_from()` with the configured Skopeo and the caller's options. The
service returns the Store report or typed error directly. Three public API
tests verify that missing endpoints and malformed source or destination input
leave the stores, provisioner locks, runtime directories, and tool log untouched.

| Command | Result |
| --- | --- |
| `cargo check --locked -p hpc-image-store` | Passed |
| `cargo test --locked -p hpc-image-store --lib provisioner` | 15 passed |
| `cargo test --locked -p hpc-image-store --test image_service_provisioning` | 14 passed, including the three new cases |
| `rustfmt --check --edition 2024 --config skip_children=true crates/hpc-image-store/src/provisioner.rs crates/hpc-image-store/tests/image_service_provisioning.rs` | Passed |
| `git diff --check` | Passed |

The Stage 2 gate passed. Stage 3 is next and verifies successful copies across
endpoint combinations, Store error propagation, and destination lock contention.
The full crate suite, Clippy, crate-wide formatting, and strict rustdoc checks
remain scheduled for the Stage 4 closeout.

## Stage 3 — Verify the service boundary end to end

Implemented and verified in the working tree on `image-service-copy` at
`8a643029286f510ecddaf6d75ea970806fe1331e`.

The service tests copy between real temporary stores using a controlled Skopeo
fixture. They verify all three endpoint combinations, a configuration override,
normalized selection and destination naming, and the committed digest and
provenance. They also verify typed errors, explicit replacement, inherited and
empty notes, and that copy invokes only local OCI transfer commands.

An injected destination ref sync failure preserves the typed publication error.
The test reads the published ref before recovery and verifies that a normal
destination lookup completes recovery. Bounded worker tests verify that a
cooperating runtime-store preparation waits through copy publication and cleanup,
that held source and unrelated default provisioner locks permit the copy to
proceed, and that transfer failure releases the destination provisioner lock.
The service tests also cover immediate parent creation and rejection of missing
ancestors.

| Command | Result |
| --- | --- |
| `cargo test --locked -p hpc-image-store --lib provisioner` | 16 passed |
| `cargo test --locked -p hpc-image-store --test image_service_provisioning --test image_service_removal` | 24 provisioning and 5 removal tests passed |
| `cargo test --locked -p hpc-image-store --lib copy::lifecycle_tests` | 4 passed with Skopeo 1.18.0 |
| `rustfmt --check --edition 2024 --config skip_children=true crates/hpc-image-store/src/provisioner.rs crates/hpc-image-store/tests/image_service_provisioning.rs crates/hpc-image-store/tests/support/image_service_tools.rs` | Passed |
| `git diff --check` | Passed |

The provisioning and Store lifecycle runners each ignored one subprocess
entry point during ordinary discovery. The owning tests invoked those workers.
The initial Cargo run needed a retry with write access to the configured build
cache.

The fixture is shared with `sarusctl`. The additional
`cargo test --locked -p sarusctl --test pull` run passed 12 tests and failed
`pull_validates_syntax_before_setup_and_rejects_invalid_store_paths`. The test
expects a lock-open diagnostic for a parent that is a regular file. The service
reports the invalid parent during validation. The same assertion failed on an
archived copy of the starting revision with an isolated Cargo target directory,
using the filter
`cargo test --locked --target-dir /tmp/hpc-stage3-baseline.Q7Jnae/target -p sarusctl --test pull pull_validates_syntax_before_setup_and_rejects_invalid_store_paths -- --exact`.

The Stage 3 gate passed. Stage 4 is next and includes the crate-wide checks,
rustdoc and library guide updates, and the design example correction. The local
tests verify coordination and recovery on one host. Cross-node visibility,
locking, and crash durability on Lustre and VAST need deployment-site
qualification. [Validation limits](../validation.md#qualification-limits)

### Lock test review follow-up

The contention test now waits for Linux to report the preparation worker's
blocked exclusive `flock` on the destination lock's device and inode before
releasing Skopeo. In both copy outcomes the worker reports the result and waits
for the parent to reopen the same lock, acquire it, and acknowledge the result.
The parent holds its lock until the worker exits.

The Stage 3 gate and scoped formatting check above passed again with the same
counts. In a disposable checkout with an isolated Cargo target, the following
checks failed as expected:

| Injected fault | Command | Observed failure |
| --- | --- | --- |
| Bypass the lock in `prepare_runtime_store()` | `cargo test --locked --target-dir target -p hpc-image-store --test image_service_provisioning copy_holds_only_the_destination_provision_lock_during_transfer -- --exact` | The preparation hook ran while copy was paused. The preparation worker exited before the parent observed lock contention. |
| Leak the copy guard after a successful transfer | `cargo test --locked --target-dir target -p hpc-image-store --test image_service_provisioning copy_holds_only_the_destination_provision_lock_during_transfer -- --exact` | The copy worker reported success, but the preparation worker stayed blocked until the deadline. |
| Leak the copy guard after a failed transfer | `cargo test --locked --target-dir target -p hpc-image-store --test image_service_provisioning copy_releases_the_destination_provision_lock_after_a_transfer_failure -- --exact` | The parent's lock probe returned `WouldBlock` while the copy worker awaited acknowledgment. |

## Stage 4 — Verify and close out the crate

On 7 December 2026, ran the crate checks on `image-service-copy` at
`ec8ca6320cea2c45fa155e5783e1d55c1acd7e14` with the Stage 4 documentation edits.
The Linux x86-64 runner used Rust and Cargo 1.99.1, rustfmt 1.10.0-stable,
Clippy 0.1.99, Skopeo 1.18.0, Podman 5.4.2, and Python 3.13.5.

The method rustdoc and the [library example](../library-guide.md#copying-with-imageservice)
describe the configured endpoint defaults, reference normalization, destination
provisioner lock, committed report, and typed errors. The feature design now
matches the tested destination rule. An explicit digest-only destination is
rejected even when the source includes a digest. A digest-derived tag applies
when the destination is omitted and the source supplies a digest without a tag.

| Command | Result |
| --- | --- |
| `cargo check --locked -p hpc-image-store` | Passed |
| `cargo test --locked -p hpc-image-store` | Passed on retry with access to the configured Cargo build cache. The first attempt stopped before running tests because the build lock was on a read-only filesystem in the sandbox. |
| `cargo clippy --locked -p hpc-image-store --all-targets -- -D warnings` | Exit 101 on 114 existing `raster` lint errors, matching the Store copy baseline. |
| `cargo clippy --locked -p hpc-image-store --all-targets --no-deps -- -D warnings` | Passed |
| `cargo fmt -p hpc-image-store -- --check` | Passed |
| `RUSTDOCFLAGS="-D warnings" cargo doc --locked -p hpc-image-store --no-deps` | Passed. Verified the generated links and targets for the service method, Store method, copy types, and error variants. |
| `git diff --check` | Passed before and after archiving. |

| Test target | Passed | Ignored |
| --- | ---: | ---: |
| Library unit tests | 248 | 8 |
| CLI binary unit tests | 0 | 0 |
| CLI integration | 36 | 1 |
| ImageService provisioning | 24 | 1 |
| ImageService removal | 5 | 0 |
| Disposable rootless Podman/Skopeo round trip | 1 | 0 |
| Registry pull | 5 | 1 |
| Doctests | 9 | 0 |

The 328 passing tests include the explicit digest-only destination regression
and the new compile-only service example. The owning tests exercised the ten
ignored subprocess workers. The live Docker Hub smoke test remained ignored
because it is opt-in and uses a live registry. The full suite reached doctests,
so a separate doctest run was unnecessary.

The design, implementation plan, and development record are archived together.
The [validation guide](../validation.md#validation-record) summarizes the crate
results. Relative links and heading anchors were checked from their final locations.
Lustre and VAST still require deployment-site qualification for cross-node
locking, namespace visibility, filesystem primitives, and crash durability.
Application CLI integration remains a separate follow-up.
