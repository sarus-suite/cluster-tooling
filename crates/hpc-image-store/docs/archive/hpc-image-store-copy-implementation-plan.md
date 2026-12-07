# Store-to-store image copy implementation plan

> Historical implementation plan. See the [architecture](../architecture.md)
> for current behavior and the [validation guide](../validation.md) for maintained checks.

## Goal and baseline

Add a destination-oriented Rust API and an independent low-level CLI command that copy one committed OCI image manifest between two distinct, locally accessible HPC image stores. Success means the destination ref preserves the selected stored manifest digest, owns usable content independently of the source, and has completed durable publication and cleanup. The feature is scoped to the storage library and the low-level CLI. [Copy design](hpc-image-store-copy-design.md)

This plan is grounded in `hpc-store-copy` at `ded15f8`, which includes the design's baseline `39511a3` and the explicit `Store::require_initialized()` and `Store::initialize()` APIs. Export already selects and validates a source under a shared guard. Import and pull already stage, publish, and recover recorded acquisitions under an exclusive guard. Use those paths as the implementation starting points. [Store preparation](../../src/store.rs) · [Import and export](../../src/transfer.rs) · [Registry pull](../../src/pull.rs)

## How to run and hand off each stage

1. Start with the first unfinished stage. Read the copy design, the relevant architecture and source, and the preceding stage's evidence. Check the current branch and working tree before making changes. Keep each stage buildable and run its gate before advancing. [Crate instructions](../../AGENTS.md) · [Architecture](../architecture.md)
2. In Stage 1, create `hpc-image-store-copy-development-record.md` in this directory. Initialize all stage statuses to pending and link back to this plan. For each stage, record the date and revision, what changed, exact commands and results, skipped checks and reasons, any unresolved issues, and the next stage. Mark a stage complete when its acceptance criteria have evidence. Retain the record for the next agent.
3. Run `git diff --check` at every stage. Use the crate's stop rule for a consequential design conflict. Record the evidence, affected behavior, remaining work, and alternatives so the next agent can resume at that boundary. Update the crate [validation guide](../validation.md) only after the Stage 7 verification sweep, with the overall crate results and a link to the feature record for details.

**Baseline evidence to carry forward.** On `ded15f8` the existing descriptor-inheritance test, two real-Skopeo interruption tests, and the CLI naming-error test passed. Skopeo 1.18.0 advertised the three required copy flags. Strict Clippy stopped on existing `raster` warnings, and the crate format check flagged existing trailing whitespace in `src/provisioner.rs`. Recheck both at the final gate and distinguish any new findings from this baseline.

## Stage 1. Share transfer preparation and extend lock inheritance

Change `subprocess::run` from an optional descriptor to `&[RawFd]`. Pass an empty slice for existing probes and a one-element slice for existing transfers. Capture the descriptor list before spawning. The child clears `FD_CLOEXEC` on those descriptors through the existing pre-exec mechanism. Keep the parent descriptors close-on-exec and preserve release by closing the last descriptor for a locked open-file description.

Extract a guard-bound helper for export's `inventory::select()`, `refs::read()`, and single-manifest check. Share the Skopeo `copy --help` probe and flag matching so copy can require both shared-blob options and digest preservation. Preserve the current import, export, and pull command behavior. [Subprocess runner](../../src/subprocess.rs) · [Transfer helpers](../../src/transfer.rs)

**Gate.** Run the library tests filtered by `subprocess::tests`, `transfer::tests`, and `pull::tests` using `cargo test --locked -p hpc-image-store --lib <filter>`. Extend the descriptor test to cover zero, one, and two inherited descriptors with an unrelated guard present. Assert that the unrelated descriptor stays out of the child and all parent descriptors stay close-on-exec.

## Stage 2. Build the internal copy preparation helper

Add a crate-private helper that takes the source and destination `Store` handles and returns both role-labelled guards and the canonical source path. Test it directly in this stage. Stage 4 calls it from the public `Store::copy_from()` method.

Inside the helper, call `source_store.require_initialized()` and propagate any error. Call `destination_store.require_initialized()`, then call `destination_store.initialize()` only if that check returns `MissingStore` or `InitializationIncomplete`. Let the existing initializer enforce the prepared-parent and recognized-scaffolding rules. Finish bootstrap before retaining either operational guard. Recover pending image mutations during the later operational preparation of each store.

Validate the configured paths before canonicalization. Inspect each permanent `locks/store.lock` using the existing safe open and regular-file checks, and obtain device and inode from the opened descriptor. Reject equality of the canonical roots or the lock identities, with both endpoints in the error. Compare canonical roots using native path ordering. Use the configured paths for actual operations.

Add internal `CopySource` and `CopyDestination` roles with shared and exclusive access respectively, and with initialization disabled in both roles. Reuse the normal preparation and recovery path to acquire the pair in ascending canonical path order. Compare the opened descriptor identity against the inspected identity before each lock attempt, including the exclusive source recovery handoff and shared reacquisition. If acquiring or preparing the second store fails, the first guard drops through RAII. Retain both role-labelled guards for the caller. [Store preparation](../../src/store.rs) · [Lock policy](../../src/locks.rs) · [Design sections 4 and 5](hpc-image-store-copy-design.md#4-store-preparation-and-identity)

**Gate.** Put the focused endpoint and ordering tests under a `copy_preparation` test filter and run them with `cargo test --locked -p hpc-image-store --lib copy_preparation`. Run the existing library lock and recovery tests as well. Cover the following cases using existing fault injection, readiness handshakes, and short test lock waits.

- Bootstrap a fresh root, a pristine empty root, and an interrupted destination. Check an already initialized destination and reject a missing destination parent, unexpected setup entries, unsupported formats, and disallowed symlinks. Reject a missing or incomplete source and show that exclusive source access remains available while destination bootstrap is paused.
- Reject a same-root alias and a same-lock alias. Use hard-linked fixture lock files for the latter so the test runs without bind-mount privileges. Exercise a descriptor identity mismatch and confirm it fails before waiting on the wrong lock.
- Exercise both orders, local recovery on the source in each order, and destination recovery. Hold the second lock after readiness checks to force operational contention. Verify that the first lock is released on failure and that neither endpoint has started a new acquisition.

## Stage 3. Add copy metadata and destination-local recovery

- Add `Acquisition::Copy { source_store: PathBuf, requested_reference: String, resolved_digest: Sha256Digest }`. Treat the source path as descriptive provenance. When reading ref metadata, require the copy provenance digest to equal the stored root.
- Add serialized `mutation::Kind::Copy` to the existing acquisition state machine. Use the same validation and cleanup rules as import and pull, and keep every path used by the mutation record confined to the destination.
- Keep store format **2** and advance ref metadata to schema **4** and mutation snapshots to version **2**. Update current writers, validators, fixtures, and documented version numbers together. Reject older development schemas through the existing version checks and preserve the entries. Stage 4 will construct copy metadata and create the records through the public operation. [Persisted formats design](hpc-image-store-copy-design.md#7-metadata-and-persisted-formats) · [Metadata](../../src/metadata.rs) · [Mutation lifecycle](../../src/mutation.rs)

**Gate.** Run `cargo test --locked -p hpc-image-store --lib` and `cargo test --locked -p hpc-image-store --test cli commands_finish_recorded_recovery_before_execution_and_keep_json_clean`. Verify round-trip copy provenance, rejection of a mismatched digest, and preservation of old-version entries on rejection. Build synthetic copy records with the existing mutation primitives and exercise ordinary destination recovery for both an abandoned stage and a published ref, using fixtures with no accessible source. Verify that existing import, pull, and removal fixtures still work with the new versions.

## Stage 4. Implement `Store::copy_from()` end to end

Expose this method and its types from the crate. Use a dedicated copy module for the operation.

```rust
pub fn copy_from(
    &self,
    source_store: &Store,
    source: &ImageSelector,
    destination: Option<&ImageSelector>,
    context: &CopyContext,
    options: &CopyOptions,
) -> Result<CopyReport>;
```

- `CopyContext { skopeo: PathBuf }` defaults to the executable `skopeo`. `CopyOptions { replace: bool, notes: Option<String> }` defaults to `false` and `None`. The serializable `CopyReport` contains `local_ref: LocalRef`, `stored_root: Sha256Digest`, `content: ContentMetadata`, and `ignored_destination_digest: Option<Sha256Digest>`.
- Reuse `acquisition_destination()` for literal naming. Require a tag on every explicit destination and return `InvalidCopyDestination` if it is missing. Report a digest on an explicit tagged destination as ignored. If the destination is omitted, use the source name and tag, or generate a tag from the first 12 hex characters of a digest-only source. A source digest overrides a tag for selection within the same repository. Validate naming, a nonempty executable path, and OCI path representability before setup. Use the anchored paths for the OCI transport's colon check. Reject a non-UTF-8 canonical source path before recording a copy.
- After validating the inputs, call Stage 2's preparation helper with `source_store` and `self` as the destination. Under the returned guards, use Stage 1's source helper to pin the committed raw layout and root. Run `refs::check_destination()` under the destination guard. Existing refs require explicit replacement even when the root matches. Probe for `--preserve-digests`, `--src-shared-blob-dir`, and `--dest-shared-blob-dir` before recording a mutation.
- Begin `Kind::Copy` on the destination and get its private `AcquisitionStage`. Run one synchronous OCI-to-OCI Skopeo transfer with both descriptors. Use the source `blobs` directory for shared reads and the private stage blob directory for writes. After Skopeo exits, use `acquired_content()` and compare the staged root with the pinned source digest before publication intent or live CAS insertion.
- Build fresh ref metadata using Stage 3's copy provenance. Derive content from the stage, record a new acquisition timestamp, and store the canonical source path, literal requested selector, and pinned digest. Inherit source notes for `None` and use any supplied override, including an empty string.
- Use `AcquisitionStage::complete()`, `Mutation::publish()`, and `Mutation::finish()` before constructing the report. Keep both guards through completion and preserve typed causes and potentially visible namespace changes on failure. [Selector rules](hpc-image-store-copy-design.md#3-literal-selector-and-destination-semantics) · [Publication design](hpc-image-store-copy-design.md#6-transfer-publication-and-recovery)

**Gate.** Run `cargo test --locked -p hpc-image-store --lib copy::tests` with synthetic OCI fixtures and a controlled Skopeo substitute.

- Cover all rows of the design's naming table, literal names with registry ports, metadata and notes, collision even for equal content, explicit replacement, unchanged reused destination CAS objects, and reclamation that respects surviving refs. A same-store copy with replacement enabled must still fail.
- Exercise invalid layout paths, non-UTF-8 canonical source provenance, invalid source wrappers, unsupported source roots, and each missing capability. Check that these failures leave no new acquisition record.
- Exercise Skopeo failure, invalid staged declarations, and a valid staged manifest with the wrong digest. Check that these fail before publication intent or live CAS additions, and that an existing destination ref is preserved.

## Stage 5. Verify real transfers and interrupted recovery

Build on the existing synthetic OCI fixture and subprocess coordination tests. Keep the copy acceptance tests runnable with local fixtures, Skopeo, and the crate's existing test dependencies. [Test fixture helpers](../../src/test_support.rs) · [Real Skopeo interruption tests](../../src/transfer/skopeo_interruption_tests.rs) · [Recovery tests](../../src/recovery/tests.rs)

**Gate.** Put the copy lifecycle tests under `copy::lifecycle_tests` and run `cargo test --locked -p hpc-image-store --lib copy::lifecycle_tests`. Record these results in the feature development record.

- Run real Skopeo OCI-to-OCI with both shared-blob flags and a manifest whose architecture differs from the host. Verify exact manifest and config digests and separate source and destination blob identities on the same filesystem. Snapshot the source to verify that copy itself leaves it unchanged. Remove the source and copy onward from the destination, verifying independent content and immediate provenance.
- Rendezvous opposite-direction copy workers after initialization and identity preflight, then release both into operational preparation. Use bounded waits and assert that both copies complete. This exercises operational ordering directly.
- Pause a Skopeo test child after it signals readiness in private staging. Terminate its wrapper, confirm that source writers and destination recovery remain excluded while source readers can proceed, then release the child. Verify that it published no ref and that ordinary destination preparation can recover abandoned work with the source unavailable.
- Inject a post-rename ref-directory sync failure at `ref.destination-sync` and a final cleanup failure at `recovery.record-remove`. Verify the returned error carries possible publication visibility, the committed ref remains, and ordinary destination preparation restores an idle store. Include recovery after source removal for a published copy as well as for private staging.

## Stage 6. Expose copy in the low-level CLI

Add `hpc-image-store --store PATH copy --from-store PATH <SOURCE> [DESTINATION]` with `--replace` and `--notes`, honoring global `--skopeo` and `--json`. Reject explicit `--platform` as a usage error before store preparation. Use literal selector parsing and call `Store::copy_from` with `CopyContext`. Print the committed ref and root in human mode or the copy report on stdout in JSON mode, and send notices for ignored destination digests to stderr in either mode. [CLI dispatch](../../src/main.rs) · [CLI design](hpc-image-store-copy-design.md#8-low-level-cli)

**Gate.** Run `cargo test --locked -p hpc-image-store --test cli`. Cover required paths, literal selectors, replacement and notes, platform rejection before either store changes, and behavior with a dummy Podman executable. Verify exit codes 0 for success, 2 for usage errors including invalid destination naming, and 1 for operational failures. Assert clean JSON and no success output for failures, including those reporting possible publication.

Document the verified copy command and examples in the [user guide](../user-guide.md). Record the CLI test results in the feature development record for the Stage 7 handoff.

## Stage 7. Verify the crate and record the final results

Review the evidence from Stages 1–6. Update the [README](../../README.md), [architecture](../architecture.md), [library guide](../library-guide.md), and [administration guide](../administration.md) for verified behavior. Document the consistent canonical-path naming required across concurrent clients and the limits of local alias tests.

**Gate.** Run the crate-wide checks from the workspace root and record exact outcomes in the feature development record before updating the crate-level validation summary.

```sh
cargo check --locked -p hpc-image-store
cargo test --locked -p hpc-image-store
cargo clippy --locked -p hpc-image-store --all-targets -- -D warnings
cargo fmt -p hpc-image-store -- --check
RUSTDOCFLAGS="-D warnings" cargo doc --locked -p hpc-image-store --no-deps
git diff --check
```

If the environment prevents the broader runtime suite from completing, record the specific failed or skipped targets and run the available local and copy-specific checks. Run `cargo test --locked -p hpc-image-store --doc` separately if the broader run did not reach the doctests. In the final crate validation summary, report overall check results, relevant environment constraints, and the limits of local qualification. Cross-node coordination, filesystem visibility, and crash durability on Lustre or VAST require deployment-site validation. [Crate validation guide](../validation.md)
