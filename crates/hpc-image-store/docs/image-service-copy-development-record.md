# ImageService copy development record

This record follows the [implementation plan](image-service-copy-implementation-plan.md)
and [feature design](image-service-copy-design.md).

| Stage | Status |
| --- | --- |
| 1. Verify the Store prerequisite and normalization | Complete |
| 2. Add the service API and endpoint routing | Complete |
| 3. Verify the service boundary end to end | Pending |
| 4. Verify and close out the crate | Pending |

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
[Store naming rules](architecture.md#selectors-and-local-lookup) · [Design §4](image-service-copy-design.md#4-reference-normalization-normalize-early-once-at-imageservice)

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
