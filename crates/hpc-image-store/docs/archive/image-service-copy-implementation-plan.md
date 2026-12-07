# ImageService copy implementation plan

## Summary

Add `ImageService::copy_image()` to copy one committed OCI image between distinct HPC image stores. The service selects the endpoints, normalizes references, and holds the destination provisioner lock. The existing `Store::copy_from()` performs the transfer and returns the committed result. Copy runs locally with the configured Skopeo and involves no registry or runtime activity. `sarusctl` integration is a separate follow-up. [Feature design](image-service-copy-design.md) · [Library guide](../library-guide.md#copying-between-stores) · [Architecture](../architecture.md)

The planning baseline is `cbbb7b88857754e0dd78ad4bb33fe6f6a84c0c76`. The Store API and low-level CLI already implement copy. The agreed destination rule follows that implementation. Every explicit destination must have a tag after normalization. For example, `base` becomes `docker.io/library/base:latest`, while `base@sha256:…` returns `ProvisionError::Store(Error::InvalidCopyDestination { .. })` even when the source includes a digest. An explicit destination with both a tag and digest is accepted, and the report identifies the ignored digest. [Selector rules](../architecture.md#selectors-and-local-lookup) · [Feature design §4](image-service-copy-design.md#4-reference-normalization-normalize-early-once-at-imageservice)

## Development record and stage gates

At the start of Stage 1, create `docs/image-service-copy-development-record.md` in the crate. Link it to this plan and the design, and initialize each stage as pending. For each stage, record the revision, completed work, exact validation commands and outcomes, skipped checks and reasons, and the next step. Mark the stage complete when its gate has recorded evidence. Run `git diff --check` at each gate. If a consequential design conflict surfaces, stop at that boundary and record the evidence, affected behavior, preserved progress, and options for resolution. [Crate instructions](../../AGENTS.md) · [Validation guide](../validation.md)

## Stage 1. Verify the Store prerequisite and normalization

- Run the existing focused Store copy tests against the implementation branch. Carry forward the agreed explicit-destination rule in the development record.
- Extend the existing `normalized_selector()` tests for registry ports, a digest-only selector, and a combined tag and digest. The locked `oci-spec` version preserves both fields and only adds `latest` when both are absent. Keep the existing helper and cover malformed input through its typed error.

**Gate.** Run `cargo test --locked -p hpc-image-store --lib copy::tests` and `cargo test --locked -p hpc-image-store --lib normalization_tests`. Confirm the exact normalized strings and the existing Store naming contract.

## Stage 2. Add the service API and endpoint routing

Add this method to the existing public `ImageService`.

```rust
pub fn copy_image(
    &self,
    source: &str,
    destination: Option<&str>,
    from_store: Option<&Path>,
    to_store: Option<&Path>,
    options: &CopyOptions,
) -> ProvisionResult<CopyReport>;
```

- Return a new `ProvisionError::MissingCopyEndpoint` when both endpoint options are omitted. Normalize the source and supplied destination before acquiring the lock or calling Store. Pass an omitted destination through as `None`.
- Resolve each omitted endpoint to the configured `self.store`. Construct explicit handles with `StoreConfig::new()` and `Store::new()`. With both endpoints explicit, use the configuration for Skopeo and leave the configured default store and its lock untouched.
- Derive the provisioner lock from the effective destination, reusing `self.lock_path` for the configured destination and `provision_lock_path()` for an explicit one. Acquire only that provisioner lock and retain it through the return from `Store::copy_from()`. Preserve the existing immediate-parent creation and descriptor inheritance behavior. Store retains responsibility for initialization, same-store identity checks, and operational locking.
- Call `destination_store.copy_from()` once with the normalized selectors, `CopyContext` built from `config.skopeo_path`, and the caller’s `CopyOptions`. Return the `CopyReport` directly and propagate typed Store errors through `ProvisionError::Store`. Copy has no runtime directory argument and invokes no Podman, Parallax, or registry workflow.

**Gate.** Run `cargo check --locked -p hpc-image-store`, `cargo test --locked -p hpc-image-store --lib provisioner`, and `cargo test --locked -p hpc-image-store --test image_service_provisioning`. Add focused service tests for missing endpoint options and malformed source or destination input, with assertions that these requests create no locks or stores and invoke no tools.

## Stage 3. Verify the service boundary end to end

- Exercise the public API with real temporary Stores and the existing service tool fixture. Extend the fixture to handle OCI-to-OCI copy from the selected source layout and shared blobs into private destination staging. Verify configured-to-explicit, explicit-to-configured, and explicit-to-explicit copies. Supply an alternate `Config::hpc_image_store` directly to verify the effective default, and show that an unrelated default store and its provisioner lock are untouched.
- Verify the committed ref, root digest, and normalized copy provenance. Cover an omitted destination with a digest-only source, a tag-plus-digest source whose tag controls naming and whose digest controls selection, a bare destination receiving `latest`, and an explicitly tagged destination reporting its ignored digest. Verify the typed error for a digest-only destination and a missing normalized source when only its literal short-name ref exists.
- Exercise typed errors for a missing source store, the same store selected through an alias, an equal-content collision, and Skopeo failure. Verify explicit replacement, inherited notes, and an empty notes override. Inject `ref.destination-sync` in a crate unit test and assert that `ProvisionError::Store` preserves the published-ref context, that the committed ref remains visible, and that ordinary destination access can finish recovery. Check tool logs and filesystem state for the absence of runtime and registry activity.
- Use bounded subprocess handshakes and independent lock probes to verify that the actual destination provisioner lock excludes a cooperating destination mutation while copy is in flight. Show that the source and unrelated default locks do not block that copy, and that the destination lock is available again after success and a transfer failure. Cover immediate destination parent creation and rejection of missing ancestors. Use the existing Store lifecycle suite for operational lock ordering and interrupted-transfer recovery.

**Gate.** Run `cargo test --locked -p hpc-image-store --lib provisioner`, `cargo test --locked -p hpc-image-store --test image_service_provisioning --test image_service_removal`, and `cargo test --locked -p hpc-image-store --lib copy::lifecycle_tests`. Record the service and Store results in the development record.

## Stage 4. Verify and close out the crate

Document the service method in rustdoc and add a checked example to the [library guide](../library-guide.md). Record the service’s normalization, endpoint defaults, destination lock, report, and error behavior. Reconcile the digest-only destination example in the [feature design](image-service-copy-design.md) with the agreed rule once the tests confirm it.

Run the final checks from the workspace root.

```sh
cargo check --locked -p hpc-image-store
cargo test --locked -p hpc-image-store
cargo clippy --locked -p hpc-image-store --all-targets -- -D warnings
cargo fmt -p hpc-image-store -- --check
RUSTDOCFLAGS="-D warnings" cargo doc --locked -p hpc-image-store --no-deps
git diff --check
```

If strict Clippy stops on the previously recorded `raster` warnings, record the failure and run crate-only Clippy with `--no-deps`. If the full suite stops before doctests, run `cargo test --locked -p hpc-image-store --doc` separately. Check the example and documentation links. Record exact outcomes and environment limits in the development record. [Local checks and test environments](../validation.md#local-checks)

After the final verification sweep, move `image-service-copy-design.md`, `image-service-copy-implementation-plan.md`, and `image-service-copy-development-record.md` from the crate’s `docs/` directory to `docs/archive/`. Update relative links in the archived documents and any links that point to them.

Update the [crate validation guide](../validation.md) after archiving. Summarize the overall crate check results and material limits, then link to the archived development record for stage details. Verify the links from their final locations and rerun `git diff --check`. Local results leave cross-node locking, namespace visibility, and crash durability on Lustre and VAST for deployment-site qualification. [Qualification limits](../validation.md#qualification-limits)
