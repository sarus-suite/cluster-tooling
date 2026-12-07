# ImageService: HPC image store copy orchestration

**Status:** Consolidated feature design; implementation pending.

**Component:** The `ImageService` provisioner abstraction in `crates/hpc-image-store/src/provisioner.rs`.

**Baseline:** `oci-cas-provisioner`, commit `39511a332e7bdd35e931b53d072bfb527eea2d6e`. Review the actual implementation baseline before planning if the branch has evolved.

This document is intended as input to a component-scoped implementation plan. The storage operation is specified in `hpc-image-store-copy-design.md`; the application CLI is specified in `sarusctl-image-copy-design.md`. The storage feature is a prerequisite to this integration. This document defines the orchestration contract, not an alternative storage implementation or a plan to restructure the provisioner.

## 1. Purpose and component boundary

Add a service operation that copies one stored OCI image between two distinct filesystem-based HPC image stores accessible from the same host. Users can distribute an image from their configured store to another store, retrieve one from another store, or copy between two explicitly selected stores.

`ImageService` owns application policy: default endpoint selection, Docker-compatible reference normalization, configured tools, and coordination with other service workflows. `Store` owns store validity, initialization, identity, operational locking, selection, transfer, destination naming, replacement, publication, recovery and the acquisition report. `sarusctl` owns CLI parsing, configuration overrides, presentation and command dispatch.

The copy operation is **persistent image management only**. Unlike `ensure_image()`, `pull_image()` and `import_image()`, it must not prepare a runtime image. It must not invoke Podman, create job-local runtime directories, initialize a Parallax store, migrate an image, check runtime availability or fall back to a registry. Existing workflows and reference handling outside this new operation remain unchanged.

The service must use `Store::copy_from()` rather than implementing its own Skopeo invocation, publication or multi-store coordination. The low-level store API and CLI do not acquire provisioner locks or normalize references.

## 2. Public service interface

Use a service-level method accepting the original input reference strings, not pre-parsed `ImageSelector` values. The existing normalization helper lives privately in the provisioner and must be applied here, before any selection or storage operations.

Proposed concrete signature (parameter order may follow nearby conventions):

```rust
impl ImageService<'_> {
    pub fn copy_image(
        &self,
        source: &str,
        destination: Option<&str>,
        from_store: Option<&Path>,
        to_store: Option<&Path>,
        options: &CopyOptions,
    ) -> ProvisionResult<CopyReport>;
}
```

This illustrates the API contract, not a compilable method body. Use the Store-level public `CopyOptions` and `CopyReport` rather than introducing duplicate application-layer storage types. The caller supplies replacement and notes policy through `CopyOptions`. The service derives `CopyContext { skopeo: ... }` from `config.skopeo_path`; callers do not supply Skopeo or Podman contexts. No temporary-directory parameter is required. The existing `with_streaming_output()` option pertains to Parallax migration and need not acquire new semantics for copy.

The lower-level dependency is:

```rust
impl Store {
    pub fn copy_from(
        &self,
        source_store: &Store,
        source: &ImageSelector,
        destination: Option<&ImageSelector>,
        context: &CopyContext,
        options: &CopyOptions,
    ) -> Result<CopyReport>;
}
```

`CopyReport` contains `local_ref`, `stored_root`, `content` and `ignored_destination_digest`. On success, return that report without re-resolving the destination tag. Propagate typed `ProvisionError`/`Error` information on failure, including any existing indication that publication may already be visible. No new provisioning error should obscure a storage or tool failure.

## 3. Effective endpoints and configuration

The configured `ImageService` store is the effective default for either unspecified endpoint. The application supplies the configuration after applying its existing overrides, including `--hpc-image-store` in sarusctl. The service does not interpret CLI flags or load a second configuration.

Resolve endpoints independently:

- Source: `from_store` when supplied; otherwise the configured HPC store.
- Destination: `to_store` when supplied; otherwise the configured HPC store.

At least one endpoint must be explicit (also checked by the sarusctl interface). The resolved endpoints must represent different stores; do not allow a same-store rename or a no-op. The Store layer enforces authoritative same-store rejection using validated canonical paths and permanent lock-file identities. A service-level missing-endpoint check may reject an obviously invalid request before side effects; it is not a substitute for the Store identity check.

| Effective default | Explicit source | Explicit destination | Transfer |
| --- | --- | --- | --- |
| A | omitted | B | A → B |
| A | B | omitted | B → A |
| A | B | C | B → C |
| A | omitted | omitted | Error |
| A | A | omitted | Error |
| A | B | B | Error |

Construct/reuse `Store` handles using existing `StoreConfig` policy. In particular, `Store::new()` constructs a handle only; it does not access or initialize a filesystem store. When both endpoints are explicit, the configured default store is not an endpoint and must not be inspected, locked, initialized or otherwise provisioned. A configuration is still required for configured tool settings and normal service construction. Do not create a source store or acquire a source provisioner lock.

Use existing application and store path validation; sarusctl enforces its existing explicit path policy at its boundary. Do not create a new path grammar or replace configured paths with canonical paths in ways that bypass Store validation. The Store determines canonical identity and operational lock ordering. Both layers rely on consistent naming of stores for lock coordination; arbitrary mount aliases/inconsistent mount naming are outside scope.

## 4. Reference normalization: normalize early, once, at ImageService

Reuse the existing private `normalized_selector()` helper in `provisioner.rs`, based on `oci_spec::distribution::Reference`, for both the source string and any explicitly supplied destination string. Normalize before acquiring the provisioner lock or calling the storage layer. Use the resulting normalized `ImageSelector` values consistently for every subsequent action that interprets a reference.

- `sarusctl` passes the raw source and destination arguments unchanged. It does not normalize, add tags, strip digests, or pre-parse them with the literal `ImageSelector` grammar.
- `ImageService` normalizes the source and the explicit destination independently. If the destination is absent, pass `None`; the Store derives its name from the normalized source using existing acquisition rules. Do not invent a destination from a resolved source tag or digest.
- Reuse the current Docker-compatible normalization rules; do not introduce another parser, a new local shorthand convention or a fallback to a literal lookup. Reference normalization is offline and does not contact a registry.
- Preserve explicit selectors' tag and digest semantics through normalization. An explicit digest remains an explicit digest, and a digest-only selector must not acquire a synthetic tag that would defeat Store's digest-derived naming rules. Verify the existing helper handles combined tag/digest input as required; if it cannot preserve the established selector contract, identify that conflict and resolve it explicitly rather than silently dropping input information or adding normalization at Store level.
- Store itself does not normalize, including when invoked by the low-level CLI. A literal unnormalized reference created by that CLI may be distinct from its normalized counterpart and may not be addressable by the normalized service copy operation. Do not search both variants or silently fall back. This follows the chosen boundary: service operations use normalized names, while Store operations use literal names.

Examples (D and E denote full 64-character hexadecimal digest values):

| Raw source | Raw destination | Normalized source passed to Store | Normalized destination passed to Store |
| --- | --- | --- | --- |
| `alpine` | omitted | `docker.io/library/alpine:latest` | None |
| `alpine:3.20` | omitted | `docker.io/library/alpine:3.20` | None |
| `team/tool:release` | `base:stable` | `docker.io/team/tool:release` | `docker.io/library/base:stable` |
| `quay.io/team/tool:1` | `team/base` | `quay.io/team/tool:1` | `docker.io/team/base:latest` |
| `alpine@sha256:D` | omitted | `docker.io/library/alpine@sha256:D` | None |
| `alpine@sha256:D` | `base@sha256:E` | `docker.io/library/alpine@sha256:D` | `docker.io/library/base@sha256:E` |

The Store retains its existing destination naming rules after normalization. It uses the explicit destination tag if present, otherwise the effective source tag if destination is omitted, otherwise derives a tag from the first 12 hexadecimal characters of an explicit source digest when the effective destination has no tag. An explicit destination digest is accepted but ignored and reported, not used as a content assertion or as a generated tag. The source's selected root is preserved. Thus in the last example the destination is `docker.io/library/base:first12(D)` and E is reported as ignored. A digest-only destination with no explicit source digest is invalid under the acquisition rules.

A bare destination name receives the normalizer's usual `latest` default; a digest-only destination does not. This is the expected distinction between the service's Docker-compatible interface and the Store's literal interface. A source with both a tag and digest selects by digest but uses the supplied tag for default destination naming.

The normalized selectors determine storage lookup, destination naming, and source acquisition provenance. The report's actual committed ref and digest determine the application-visible result. Do not change these back to the raw spelling or normalize a report again. This ensures copied refs use the same naming convention as other normalized acquisition/provisioning operations and can be queried later by their normalized identity.

## 5. Destination provisioner lock

Copy must acquire the provisioner lock for the **actual destination HPC store**, before delegating to `Store::copy_from()`, and retain it until that operation returns (including error paths). It must not acquire a provisioner lock at the Store layer, nor acquire a provisioner lock for the source or an unrelated default store.

The baseline `ImageService` has a `lock_path` derived from its configured store, using `provision_lock_path()` to construct a sibling file such as `/project/images.provision.lock`. When a different destination is specified, derive the lock path from that endpoint using the existing helper, not from `self.lock_path`. Reuse the existing `ProvisionLock::acquire()` behavior, including its parent-directory creation, permissions, validation, acquisition and descriptor inheritance policies. Do not introduce copy-specific provisioner lock files or change the provisioner lock implementation as part of this feature.

This is an application coordination lock: it serializes copy with service workflows that may resolve a ref and subsequently export it to Parallax, or remove it from the authoritative store. A replacing copy must not reclaim a ref between those steps of another cooperating destination provisioning operation. It is not a replacement for the Store's permanent operational lock. Low-level Store operations remain independent of the provisioner and rely on their existing integrity guarantees.

The lock hierarchy is:

```text
Destination provisioner lock (ImageService only)
    └── Store::copy_from()
          ├── preliminary independent store initialization checks/setup
          └── ordered operational Store guards
                ├── earlier canonical store path
                └── later canonical store path
```

The Store takes a shared source guard and an exclusive destination guard, in lexicographic canonical path order. It never acquires a provisioner lock. The service acquires only the destination provisioner lock and must not request a second provisioner lock while holding Store guards. Two opposite-direction copy operations can hold different provisioner locks while contending for the ordered store locks, but neither waits for the other's provisioner lock. The established lock hierarchy and consistent path naming assumption prevent a circular wait between cooperating copy operations.

Preserve existing provisioner-lock parent-directory creation behavior, even for an explicit destination. This is the application-level policy; the storage library itself still requires a prepared immediate parent and does not create missing ancestors. Copy should not create arbitrary missing ancestors or add a separate filesystem provisioning scheme. A failed operation may leave a destination provisioner lock file, its prepared parent, or an initialized empty destination under existing policies. It must not publish an incomplete ref. Do not create lock bookkeeping at the source or unrelated default endpoint.

## 6. Service orchestration

The intended flow is deliberately small:

1. Validate endpoint presence and normalize source and optional destination using the existing helper; return invalid input errors before storage acquisition. Resolve effective endpoints from the service configuration and explicit options.
2. Construct/reuse source and destination Store handles and prepare the copy context from configured Skopeo. Derive the actual destination provisioner lock path. Use the existing lock acquisition behavior to obtain the destination provisioner lock.
3. Invoke `destination_store.copy_from(&source_store, &normalized_source, normalized_destination.as_ref(), &context, options)` while holding that lock. Store performs the independent initialization phase, identity checks, ordered guards and transfer/publication/recovery.
4. Return the exact `CopyReport` or propagate the underlying failure; release the provisioner lock via its existing lifetime behavior.

The Store remains responsible for deciding when destination initialization is needed, for source readiness checks, for same-store identity rejection, and for retaining both store descriptors in Skopeo. Do not duplicate `require_initialized()` / `initialize()` orchestration in the service, since the Store and low-level CLI need those same guarantees independently. The service's explicit provisioner lock is additional application policy only.

Do not invoke `provision_image()`, `ensure_store_locations()`, `ensure_runtime_store()`, `prepare_runtime_store()` or their Parallax helpers. Do not call `normalized_selector()` indirectly by routing through `pull_image()`/`import_image()`. The new method should reuse the relevant focused helpers while remaining a distinct persistent-copy operation. Do not reuse the private runtime acquisition enum to imply a subsequent Parallax migration. Do not run the existing Parallax creation hook for a pure HPC store copy.

## 7. Shared storage semantics

The service exposes, rather than reimplements, these Store guarantees:

- Source initialized and resolvable; missing images do not trigger pull. Destination can be initialized as needed. Both stores are distinct.
- Copy one stored manifest with exact digest preservation, no platform selection, conversion or runtime activity.
- Destination naming via existing acquisition policy; explicit destination digest accepted but ignored and reported.
- `replace` is false by default. Existing refs, including identical-content refs, require explicit replacement. Do not turn `RefExists` into a successful handoff as the cached-or-pull provisioning workflow sometimes does.
- Notes inherited unless explicitly overridden through `CopyOptions.notes`. New acquisition metadata records the immediate copy (canonical source store path, normalized source selector, resolved manifest digest); no recursive lineage.
- Independent destination content, durable publication, existing conservative replacement and recovery behavior. Success means the destination acquisition completed; errors may carry post-publication visibility context.

The detailed storage specification is the authority for operational implementation. The service must not weaken these guarantees by catching and suppressing failures or re-resolving a changed tag after copy.

## 8. Consumer contract and acceptance criteria

`sarusctl` will expose `image copy SOURCE [DESTINATION] --from-store PATH --to-store PATH --replace`, with independently optional endpoint flags and at least one explicit endpoint. Its `ImageServiceOps` adapter passes raw source/destination strings, optional explicit endpoints and `CopyOptions` to `ImageService::copy_image()` after loading configuration and applying the existing default-store override. It receives `CopyReport` for presentation. Notes override is available at the service/library level and in the low-level CLI; no sarusctl `--notes` option is required by this design. No changes to existing commands or a new HPC source transport for `pull` are part of this integration.

Tests should exercise the service with the real Store feature and the existing service/tool fixture infrastructure where appropriate:

1. Both default-store directions, both endpoints explicit, and configuration override; the unrelated default store is untouched when both are explicit.
2. Normalization of raw source and explicit destination (short names, repository names, registry ports, name-only defaults, digest-only and tag-plus-digest selectors). Verify the committed reference, ignored destination digest and provenance use the normalized inputs; destination omission stays absent until Store naming. Invalid input fails without invoking transfer/runtime tools. No literal fallback.
3. Acquire the provisioner lock corresponding to the actual destination, not source or default. Verify contention with other cooperating destination mutation/provisioning workflows and release on success/failure using bounded process coordination, not arbitrary sleeps. Preserve existing lock parent creation and avoid unrelated store/lock side effects. The Store's own opposite-direction and interruption tests remain the authority for operational locking.
4. Propagate replacement and notes policy, missing source, collision and transfer failures, including post-publication contextual errors. No implicit replacement or collision-as-success. Return the committed report without another mutable tag lookup.
5. Verify no registry pull, Podman, runtime temporary directories, Parallax setup, migration, removal or availability queries for copy. Existing provisioner workflows continue unchanged.

Run relevant crate checks and tests according to `crates/hpc-image-store/AGENTS.md`. Keep service API documentation and any appropriate development notes aligned with verified behavior. Record validation limits; the higher-level tests do not establish distributed filesystem correctness. Do not implement sarusctl CLI dispatch or unrelated provisioner changes in this component's implementation plan unless separately authorized.

## 9. Source anchors

- [`provisioner.rs`: ImageService, current orchestration, normalization and provisioner lock](https://github.com/sarus-suite/cluster-tooling/blob/39511a332e7bdd35e931b53d072bfb527eea2d6e/crates/hpc-image-store/src/provisioner.rs), especially `ImageService::new`, `provision_image`, `ensure_store_locations`, `normalized_selector`, `provision_lock_path`, `ProvisionLock::acquire`.
- [`store.rs`: initialization and preparation](https://github.com/sarus-suite/cluster-tooling/blob/39511a332e7bdd35e931b53d072bfb527eea2d6e/crates/hpc-image-store/src/store.rs#L54-L130).
- [`image_service_provisioning.rs`: integration tests](https://github.com/sarus-suite/cluster-tooling/blob/39511a332e7bdd35e931b53d072bfb527eea2d6e/crates/hpc-image-store/tests/image_service_provisioning.rs), [`image_service_removal.rs`](https://github.com/sarus-suite/cluster-tooling/blob/39511a332e7bdd35e931b53d072bfb527eea2d6e/crates/hpc-image-store/tests/image_service_removal.rs).
- [`sarusctl/src/lib.rs`: existing ImageServiceOps consumer](https://github.com/sarus-suite/cluster-tooling/blob/39511a332e7bdd35e931b53d072bfb527eea2d6e/crates/sarusctl/src/lib.rs#L185-L272).
