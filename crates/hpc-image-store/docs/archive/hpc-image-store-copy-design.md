# HPC image store: store-to-store image copy

> Historical design. See the [architecture](../architecture.md),
> [user guide](../user-guide.md#copy-between-stores), and
> [library guide](../library-guide.md#copying-between-stores) for current behavior.

**Component:** `hpc-image-store` — storage library (`Store`) and its low-level CLI.

**Baseline:** `oci-cas-provisioner` at commit `39511a332e7bdd35e931b53d072bfb527eea2d6e`. The explicit `Store::require_initialized()` and `Store::initialize()` APIs from that branch are prerequisites. Reconcile this design with the actual implementation baseline if the branch evolves.

This document defines the storage operation and its guarantees. It is intended as input to a component-scoped implementation plan, not as an implementation plan or authorization to modify code. The companion [ImageService copy design](image-service-copy-design.md) specifies the service interface. Application CLI integration is a separate follow-up. The storage feature must work without either higher-level integration. Existing crate architecture and invariants remain in force except for the explicitly described extensions to multi-store coordination and acquisition metadata.

## 1. Goal and scope

Copy one selected, committed OCI image manifest from an initialized source HPC image store to a distinct destination HPC image store. Both endpoints are filesystem paths accessible from the same host. The destination may already exist or be initialized as part of the operation.

Treat copy as an acquisition on the destination store. Reuse export's source selection and OCI source preparation, and import/pull's private staging, validation, recorded mutation, durable publication and cleanup. No intermediate portable OCI layout is needed.

The operation must:

- Preserve the exact selected stored manifest digest and its referenced OCI content, regardless of how the source image was originally acquired.
- Publish a destination reference that is independently usable, with no dependency on the source store after successful completion. Removing the source reference or store must not affect the destination.
- Leave the source image and its metadata unchanged by the copy itself. Normal prerequisite mutation recovery may still change previously interrupted source state.
- Use the existing destination CAS and its deduplication, immutability and reclamation rules; no cross-store links or shared ownership of objects.
- Reject same-store copies, even with a different destination reference or `replace` enabled.
- Require explicit replacement of an existing destination ref, even if it already points to the same digest. Replacement is not repair.
- Report success only after the recorded destination mutation has durably finished, including required cleanup.

Out of scope: registry acquisition or fallback, network image transfers, Podman/containers-storage, Parallax, runtime provisioning, provisioner locks, platform selection, stored-index/multi-platform copying, same-store tagging, multiple-image copies, cross-store transactions, new repair mechanisms, CAS-aware transfer optimizations, and general changes to shared-lock permissions.

## 2. Public library interface

Use a destination-oriented API, consistent with `Store::import()` and `Store::pull()`:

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

The signature is illustrative Rust API notation, not a compilable method body. The receiving store is `self`; no separate `copy_to()` method is needed.

The intended public types are:

```rust
#[derive(Clone, Debug)]
pub struct CopyContext {
    pub skopeo: PathBuf,
}

#[derive(Clone, Debug, Default)]
pub struct CopyOptions {
    pub replace: bool,
    pub notes: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct CopyReport {
    pub local_ref: LocalRef,
    pub stored_root: Sha256Digest,
    pub content: ContentMetadata,
    pub ignored_destination_digest: Option<Sha256Digest>,
}
```

Implement `Default` for `CopyContext` with executable `skopeo`. Export the public types from the crate. `replace` defaults to false; absent notes means inherit. The report describes the committed destination acquisition, not a later lookup of a mutable tag. No containers-storage image ID is needed.

Use a dedicated context rather than exposing Podman, overlay storage or platform fields that have no meaning here. Share internal command and capability helpers with existing operations where useful. Return typed store errors with endpoint, operation and ref context where relevant; preserve existing mutation error and visibility semantics. Adapt acquisition naming errors to identify copy rather than mislabel it as import or pull.

## 3. Literal selector and destination semantics

The storage library continues to interpret `ImageSelector` literally. It must not apply Docker-compatible normalization, infer a registry prefix or supply `latest`. That policy belongs to `ImageService`; the low-level CLI and library must remain capable of addressing literal refs.

Reuse existing `ImageSelector`, `LocalRef`, inventory selection and `acquisition_destination()` rules (extend the operation-specific error handling as needed):

- A source selector is `name[:tag][@sha256:digest]`, with at least a tag or a valid full digest. A digest overrides a tag and selects a committed stored root in the same literal repository. Do not resolve by config digest, original acquisition digest, or provenance.
- An explicit destination must include a tag. If it also includes a digest, use the destination tag, ignore the digest and return it in `ignored_destination_digest`. An explicit destination digest is not an assertion of copied content and cannot be used to automatically generate a destination tag. The selected source root determines content identity.
- When the destination is omitted, use the supplied source name and tag. For a digest-only source, derive the destination tag from the first 12 hexadecimal characters of that digest.
- A source containing both tag and digest selects by digest but retains the supplied tag for default destination naming. Do not substitute the actual selected local tag for the requested naming selector.

`D` and `E` below stand for full 64-character hexadecimal digests; `first12(D)` is the first 12 characters of D.

| Source | Destination | Result |
| --- | --- | --- |
| `analysis/tool:release` | omitted | `analysis/tool:release` |
| `analysis/tool:release` | `base:stable` | `base:stable` |
| `analysis/tool@sha256:D` | omitted | `analysis/tool:first12(D)` |
| `analysis/tool@sha256:D` | `base@sha256:E` | Error. An explicit destination requires a tag. |
| `analysis/tool:release` | `base:stable@sha256:E` | `base:stable`; report ignored E |
| `analysis/tool:release` | `base@sha256:E` | Error. An explicit destination requires a tag. |
| `analysis/tool:old@sha256:D` | omitted | `analysis/tool:old`; select content by D |

Source selection and source wrapper validation must occur under the retained source guard, using the same policy as export. Reject unsupported roots (including indexes); the per-ref OCI layout's `index.json` wrapper is not itself a multi-platform stored image. No fallback to a registry or alternate ref on failure beyond existing selector resolution rules.

## 4. Store preparation and identity

### 4.1 Separate initialization from operational locking

Use the explicit initialization API introduced by the provisioner branch. `require_initialized()` calls `prepare_initialized(Operation::Check)` and drops its temporary guard before returning. It validates setup but does not create a store, resume initialization, or recover image mutations. `initialize()` delegates to the existing durable initialization protocol and returns without retaining a guard; it may resume interrupted initialization but does not recover image mutations.

Preparation before retaining the operational pair:

1. Validate selector naming, transfer context and the configured paths' OCI `:` restriction before setup. `StoreConfig` anchors relative paths. Check the canonical OCI paths and the canonical source path's JSON representability before beginning a destination mutation (see sections 6 and 7).
2. Require an initialized source with `source_store.require_initialized()`. Propagate missing or incomplete source initialization as an error. Never initialize the source.
3. Call `self.require_initialized()` for the destination. Initialize only on `Error::MissingStore(_)` or `Error::InitializationIncomplete { .. }`, using `self.initialize()`. Propagate other errors. Do not attempt to adopt or repair unexpected contents or unsupported formats. A subsequent operational preparation validates initialization again; an additional readiness check is not necessary for correctness.
4. After initialization, both store roots and their permanent lock files exist. Establish identity and order as described below. No source guard is held during destination initialization, and no operational guard is retained during preliminary identity inspection.

The immediate destination parent must already be prepared according to the existing storage initialization and durability contract. The library creates only the store root and internal structures, never missing ancestors. The higher-level provisioner may separately prepare its lock parent; do not move that policy into `Store`. A failed copy may leave a legitimately initialized but empty destination, just as acquisition may do today.

### 4.2 Store identity and ordering

Validate each configured endpoint through existing initialization and path checks before canonicalization. These checks reject symlinks at the store root and in protected internal paths. Use the configured paths for setup, locks, recovery, staging, and publication. Use canonical paths for identity, ordering, descriptive source provenance, and the verified Skopeo arguments described in section 6.

For each existing store, determine:

- The canonical absolute store-root path (`std::fs::canonicalize`).
- The device and inode of its validated, permanent `locks/store.lock` regular file, using Unix `MetadataExt` on a safely opened descriptor. Reuse existing no-follow/regular-file policies.

Reject if canonical paths are equal **or** the two permanent lock identities are equal. This catches ordinary path aliases and additional aliases such as bind mounts where the same underlying lock identity is exposed. No copy or rename operation within one store is permitted. No temporary locks or persistent store UUIDs are introduced.

Acquire operational store locks in ascending lexicographic order of the canonical store-root paths, irrespective of copy direction. Device/inode comparison supplements equality detection; it is not the ordering key. Use a consistent path comparison (native path ordering, not a lossy display string).

The identity of each acquired guard's lock descriptor should agree with the inspected permanent lock identity. Keep identity inspection and acquisition consistent with the existing permanent-lock invariant; never intentionally take shared and exclusive locks on the same lock file. Fail on detected identity changes or mismatches; do not continue using a stale ordering or silently repair locks. Ordinary store operations never replace the permanent lock. Concurrent external remounting, renaming or replacement of store paths/locks is outside the supported setup model; do not add a general filesystem identity or mount-management system.

**Deployment assumption:** all concurrent multi-store operations use consistent canonical path names for the same participating stores, including across hosts sharing a filesystem. Realpath ordering is not a global deadlock guarantee when different mount aliases yield different orderings. The additional lock-file identity check is a same-store safeguard, not a solution for arbitrary cross-node mount aliasing. Retain existing bounded store lock waits. Document this assumption in the architecture/administration guidance. Existing unsupported nested-store setup restrictions remain unchanged; do not introduce ancestor scans.

## 5. Ordered operational guards and recovery

Represent the two copy roles explicitly in the internal operation policy (suggested names `CopySource` and `CopyDestination`):

| Operation | Lock mode | May initialize in `prepare()`? |
| --- | --- | --- |
| Copy source | Shared | No |
| Copy destination | Exclusive | No |

Although the overall copy can initialize its destination, neither role may initialize while acquiring the ordered operational pair. This prevents bootstrap from becoming an additional nested locking phase. Preserve existing policies for other operations.

Reuse `Store::prepare()` in the canonical order established above. Conceptually, if the source sorts first, prepare the source then destination; otherwise prepare the destination then source. Return or retain both role-labelled guards. RAII must release the first if acquiring/preparing the second fails. No mutation starts until both guards are held and required recovery has completed.

The existing `prepare()` recovery behaviour is compatible with this ordering:

- Destination recovery runs under its exclusive operational guard.
- Source recovery may require releasing its shared lock, obtaining an exclusive recovery lock on that same source, releasing it, then retrying shared preparation. Never perform an in-place `flock` upgrade or retain a second lock descriptor on the same store during the handoff.
- If the source sorts first, complete that recovery before acquiring the destination. If the source sorts second, the earlier-ordered destination guard may remain held during the source's recovery handoff. No earlier-ordered store is acquired while holding a later-ordered one.
- Recovery is strictly local to the store whose guard is being prepared. Copy records must not create source-store dependencies that could invalidate this property.
- Preliminary initialization checks are not operational readiness guarantees. Recheck pending state under the relevant operational lock as the existing `prepare()` machinery does. Never proceed with unresolved recovery.

Retain both operational guards through source selection, Skopeo execution, destination validation, publication and mutation completion. Use existing guard-bound refs and stages; no per-ref lock bookkeeping. Preserve existing wait warnings, timeout and contextual errors.

### 5.1 Child-process lifetime

Extend the existing subprocess helper, which currently accepts one optional lock descriptor, to accept a set/slice of relevant descriptors (for example `&[RawFd]`). Existing callers pass zero or one; copy passes both guards' descriptors.

Preserve the existing inheritance contract: parent-side store lock descriptors stay close-on-exec; only the intended descriptors are made inheritable in the Skopeo child, using the existing safe pre-exec mechanism. Do not explicitly unlock the shared open-file descriptions. No unrelated store descriptor should be inherited.

If the wrapper process dies while Skopeo survives, both store locks must remain effective until the child closes its inherited descriptions. This prevents source removal/replacement from reclaiming objects still being read and prevents destination recovery from removing a stage still being written. The surviving child may finish private work but cannot publish. Copy must not depend on a higher-level provisioner lock for these guarantees.

## 6. Transfer, publication and recovery

After preparation, reuse the existing storage workflow:

1. Select the source ref with `inventory::select()` under the retained source guard, read it using `refs::read()`, and require a supported single OCI manifest as export does. Pin the selected authoritative root and committed raw-image layout for the operation. Reuse export's wrapper and root checks; do not introduce a full preliminary integrity scan.
2. Derive/check the destination ref using existing acquisition naming and `refs::check_destination()` under the exclusive destination guard. Verify each canonical root's permanent lock file against its held descriptor. Resolve the selected raw layout, source shared-blob directory, and destination `tmp` through the configured paths and check that they match their expected locations under those roots. Check the canonical raw layout and staging parent for `:`. Before beginning the destination mutation, probe Skopeo for `--preserve-digests`, `--src-shared-blob-dir`, and `--dest-shared-blob-dir`.
3. Start a recorded destination acquisition with `Mutation::begin()` and a new copy mutation kind. Obtain its existing private `AcquisitionStage` (layout and shared blob directory).
4. Invoke Skopeo synchronously with both lock descriptors, conceptually:

   ```sh
   skopeo copy \
       --preserve-digests \
       --src-shared-blob-dir "$SOURCE_BLOBS" \
       --dest-shared-blob-dir "$STAGING_BLOBS" \
       "oci:$SOURCE_RAW_LAYOUT" \
       "oci:$STAGING_LAYOUT"
   ```

   Pass the verified canonical source paths and build the destination arguments by appending the recorded stage's relative paths to the verified canonical `tmp`. This avoids a different interpretation of an ancestor symlink followed by `..` during Skopeo path cleaning. The source shared-blob directory is the parent of the source `blobs/sha256` CAS directory, as in export. The destination shared-blob directory is the private staging blob directory, as in import/pull. No Skopeo writes into either live CAS, no platform overrides or `--all`, no Podman. Use the existing inherited tool environment/policy and transfer error conventions; no registry fallback.
5. Once all producer writers have stopped, use `acquired_content()` to validate the staged single root, supported dependency declarations and derived metadata. Require the resulting root digest to equal the pinned source root, independently of Skopeo's preservation flag. Reuse the existing staged object validation and dependency rules; no new full hashing requirement or weaker validation path. Reject mismatched or unsupported staged content before publication intent or live CAS insertion.
6. Build the destination metadata as specified below, complete the stage with `AcquisitionStage::complete()`, publish through `Mutation::publish()`, and finish through `Mutation::finish()`. Use existing immutable CAS insertion, same-filesystem hard links *within the destination*, atomic ref publication, directory syncs, replacement safety and reclamation. Do not write or link into the source. Do not optimize transfer by exposing the live destination CAS to Skopeo.
7. Return `CopyReport` only after durable completion; release both guards. Propagate tool errors, mutation context and potentially visible namespace changes as existing acquisition operations do. Never roll back a committed ref to conceal a post-publication failure.

A new serialized `mutation::Kind::Copy` participates in the existing acquisition state machine, validation, cleanup and recovery rules. Review all exhaustive matches and assumptions about acquisition kinds. The destination alone owns the record. No source mutation is created by copy, no distributed transaction is introduced, and destination recovery must work even if the source is no longer accessible. Keep recorded paths confined to the destination; source provenance is never a recovery path.

## 7. Metadata and persisted formats

Extend the existing ref acquisition enum with immediate copy provenance:

```rust
Copy {
    source_store: PathBuf,
    requested_reference: String,
    resolved_digest: Sha256Digest,
}
```

- `source_store`: canonical absolute source store path at copy time; descriptive only. Reject an unrepresentable (non-UTF-8) canonical source path before starting the destination mutation so JSON serialization cannot fail late for this reason. This is a copy provenance constraint, not a general change to `StoreConfig`.
- `requested_reference`: selector supplied to `Store::copy_from()` (literal at the Store boundary, already normalized when invoked through `ImageService`). It is not necessarily the selected committed tag.
- `resolved_digest`: pinned source stored root; must equal destination `stored_root`, including when deserializing metadata, analogous to pull provenance.

Create new ref metadata rather than copying the source metadata file. Set `local_ref` from destination naming, derive `content` (config digest, platform, creation time and unique content size) from completed staged content with the existing helper, and record a new acquisition timestamp. Preserve the source's notes unless `CopyOptions.notes` supplies a replacement. `Some("")` is an explicit override, not absence. Do not recursively embed previous acquisition records or propagate original registry/Podman provenance. Never interpret provenance as a lookup alias or live dependency.

The code is pre-production, with no deployed HPC stores and no requirement for backward compatibility, migration or mixed-version access. Extend the acquisition and mutation schemas directly. For planning, the recommended concrete convention is to retain store format 2 (layout unchanged), bump ref metadata schema 3 to 4 and mutation snapshot version 1 to 2, and update constructors, validators, fixtures and documentation consistently. The exact version numbers are a routine format convention, not a compatibility requirement; if the project elects to retain the development schema numbers, make that choice explicit and consistent. Do not add legacy readers or automatic migration/deletion of older data.

## 8. Low-level CLI

Expose the library operation independently of `ImageService`:

```text
hpc-image-store --store PATH copy [OPTIONS] --from-store PATH <SOURCE> [DESTINATION]
```

`--store` is required and selects the destination. `--from-store` is required and selects the source. `SOURCE` and optional `DESTINATION` use literal `ImageSelector` parsing and section 3 naming rules. `--replace` opts in to replacement; `--notes STRING` overrides inherited notes. Existing global `--skopeo` and `--json` apply. Reject explicit global `--platform` with copy before any store changes; no platform selection is supported. The existing global Podman executable option has no role and must not trigger any Podman checks or calls. Preserve existing CLI/path policies for other operations.

```sh
hpc-image-store --store /project/images copy \
    --from-store /scratch/images analysis/tool:release

hpc-image-store --store /project/images copy \
    --from-store /scratch/images analysis/tool:release analysis/tool:stable \
    --replace --notes 'Validated for project use'
```

Return the copy report in existing JSON-output style, and a concise human-readable success message with committed ref and root. Explicitly report ignored destination digests, following import/pull's diagnostic conventions (including when JSON is enabled). Preserve the existing command exit/error conventions, including no success output on failure and contextual reporting of any potentially visible publication.

## 9. Acceptance and validation boundaries

Use the existing synthetic OCI fixtures, real-transfer harnesses, fault injection and bounded subprocess coordination tests. Validate at least:

- Fresh, empty, existing, and interrupted-initialization destinations; reject missing/incompletely initialized source, missing destination parent at Store level, invalid or unexpected store structures and unsupported formats. No source initialization; no retained source lock during destination bootstrap.
- Tag/digest/both source selection, rename, generated tags, ignored destination digest, literal names with registry ports and no normalization. Invalid inputs must not begin a mutation. Unsupported root/staged declarations and preservation failure are rejected before publication.
- Digest/config preservation, fresh metadata and provenance, inherited/overridden notes, independent destination usability after source removal, no source changes apart from prerequisite recovery, no Podman/registry/runtime calls. Verify real Skopeo OCI-to-OCI transfer with both shared-blob options, including an image not matching the host architecture.
- Destination collision including same-content collision, explicit replacement, reuse of destination CAS objects without overwriting, reclamation respecting other refs, and existing post-publication durability failure semantics.
- Same-store rejection by canonical path and lock-file identity; preserve symlink restrictions; exercise both canonical lock orders, concurrent opposite-direction copies, pending source recovery in each ordering, destination recovery, and partial guard acquisition failure. Use deterministic handshakes/bounded waits rather than timing assumptions. Test alias identity checks without requiring privileged mounts where possible; record limits of any real mount tests.
- Verify both relevant lock descriptors are inherited and unrelated ones are not. Interrupt the parent while Skopeo remains alive: source mutation and destination recovery remain excluded appropriately until the child exits. Verify recovery of the destination without source availability, and no new cross-store recovery dependencies.
- Low-level CLI parsing, rejection of `--platform`, notes override, report and ignored-digest notice, and existing error/exit conventions.

Run relevant crate-scoped checks specified by `crates/hpc-image-store/AGENTS.md` (`cargo check/test/clippy/fmt/doc` with the documented options and `git diff --check`). Do not claim distributed filesystem qualification from local tests; Lustre/VAST coordination, visibility and durability require deployment validation. Record any skipped or failed checks. Update the authoritative architecture, library/user/administration guides and development record to reflect verified behaviour, not planned features.

## 10. Integration and deferred work

`ImageService` invokes the same `Store::copy_from()` operation and owns application-level policy (normalization, effective endpoints, provisioner lock, configured Skopeo). `sarusctl` calls the service via its dependency-injection abstraction. The store API must not import these policies or depend on a provisioner lock. The Store plus low-level CLI are an independently testable feature stage.

Defer read-only/shared access improvements: the current shared lock opens its lock file read/write, and prerequisite recovery can need exclusive access. This affects all shared operations and requires a general permission-model decision; do not change it for copy. Also defer any HPC-store `pull` transport, cross-store CAS optimizations, additional provenance lineage, and arbitrary mount alias handling.

## Source anchors

Repository paths at the baseline commit (review again against the implementation branch):

- [`store.rs`: explicit initialization and preparation](https://github.com/sarus-suite/cluster-tooling/blob/39511a332e7bdd35e931b53d072bfb527eea2d6e/crates/hpc-image-store/src/store.rs#L54-L130)
- [`initialization.rs`: existing initialization protocol](https://github.com/sarus-suite/cluster-tooling/blob/39511a332e7bdd35e931b53d072bfb527eea2d6e/crates/hpc-image-store/src/initialization.rs)
- [`locks.rs`](https://github.com/sarus-suite/cluster-tooling/blob/39511a332e7bdd35e931b53d072bfb527eea2d6e/crates/hpc-image-store/src/locks.rs), [`subprocess.rs`](https://github.com/sarus-suite/cluster-tooling/blob/39511a332e7bdd35e931b53d072bfb527eea2d6e/crates/hpc-image-store/src/subprocess.rs)
- [`transfer.rs`: naming, import/export and acquired content](https://github.com/sarus-suite/cluster-tooling/blob/39511a332e7bdd35e931b53d072bfb527eea2d6e/crates/hpc-image-store/src/transfer.rs), [`pull.rs`](https://github.com/sarus-suite/cluster-tooling/blob/39511a332e7bdd35e931b53d072bfb527eea2d6e/crates/hpc-image-store/src/pull.rs)
- [`metadata.rs`](https://github.com/sarus-suite/cluster-tooling/blob/39511a332e7bdd35e931b53d072bfb527eea2d6e/crates/hpc-image-store/src/metadata.rs), [`mutation.rs`](https://github.com/sarus-suite/cluster-tooling/blob/39511a332e7bdd35e931b53d072bfb527eea2d6e/crates/hpc-image-store/src/mutation.rs), [`recovery.rs`](https://github.com/sarus-suite/cluster-tooling/blob/39511a332e7bdd35e931b53d072bfb527eea2d6e/crates/hpc-image-store/src/recovery.rs)
- [`architecture.md`](https://github.com/sarus-suite/cluster-tooling/blob/39511a332e7bdd35e931b53d072bfb527eea2d6e/crates/hpc-image-store/docs/architecture.md), [`development.md`](https://github.com/sarus-suite/cluster-tooling/blob/39511a332e7bdd35e931b53d072bfb527eea2d6e/crates/hpc-image-store/docs/development.md), [`AGENTS.md`](https://github.com/sarus-suite/cluster-tooling/blob/39511a332e7bdd35e931b53d072bfb527eea2d6e/crates/hpc-image-store/AGENTS.md)
