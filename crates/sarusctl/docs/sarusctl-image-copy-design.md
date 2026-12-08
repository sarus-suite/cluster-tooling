# sarusctl: HPC image store copy interface

**Status:** Consolidated CLI design; implementation pending. Supersedes the earlier `oci-cas`-based sarusctl copy design.

**Component:** `crates/sarusctl` — end-user command-line interface and `ImageServiceOps` integration.

**Baseline:** `oci-cas-provisioner`, commit `39511a332e7bdd35e931b53d072bfb527eea2d6e`. The `ImageService` abstraction replaces the former sarusctl storage housekeeping and low-level store operations adapter. Review the actual implementation baseline if the branch evolves.

This document is intended as input to a component-scoped implementation plan. The prerequisite operations are defined separately in `hpc-image-store-copy-design.md` (Store and low-level CLI) and `image-service-copy-design.md` (service policy and orchestration). This CLI specification is independently readable and defines the consumer contract. It does not authorize lower-level storage changes or a redesign of the provisioner.

## 1. Motivation and command scope

Users may need to distribute a locally acquired image to a project store, retrieve an image from another store into their personal store, or copy between two explicitly selected stores. These are filesystem-to-filesystem transfers on the same host. They must not require a registry, Podman storage or preparation of a Parallax image.

Introduce the `image` command group and its first subcommand, `copy`. The group gives persistent image-management commands a clear scope and leaves room for future expansion. Keep existing top-level `pull`, `images`, `rmi`, `run` and other commands unchanged. Do not move commands or add aliases as part of this feature.

`pull` acquires an image from a registry or Podman and makes it available to the Sarus Suite runtime. `image copy` copies already stored content to another persistent HPC store. It does not prepare the runtime image. A separate command expresses the symmetric source/destination relationship and avoids overloading `pull` with store-distribution semantics.

An HPC-store source transport for `pull` may be considered later for acquisition followed by runtime preparation. It is explicitly out of scope, as are same-store tagging, multi-image copy, remote stores, platform selection and other new image-management commands.

## 2. Command syntax

```text
sarusctl [GLOBAL OPTIONS] image copy [OPTIONS] <SOURCE> [DESTINATION]
```

| Argument or option | Meaning |
| --- | --- |
| `SOURCE` | Required source image reference. |
| `DESTINATION` | Optional destination image reference. When omitted, the [source determines the destination name and tag](#4-image-reference-handling-and-destination-semantics). |
| `--from-store PATH` | Source HPC store; defaults to the effective default store. |
| `--to-store PATH` | Destination HPC store; defaults to the effective default store. |
| `--replace` | Explicitly allow replacement of an existing destination reference. |
| `--hpc-image-store PATH` | Existing top-level option; overrides the effective default store. Does not select a particular copy endpoint. |

At least one of `--from-store` and `--to-store` must be supplied, and the resolved stores must be distinct. Reject same-store copy even if the destination name differs or `--replace` is supplied. The command is not a tag operation or an idempotent same-store no-op.

Separate store paths from image reference arguments to avoid introducing compound reference syntax or ambiguous colon parsing, and to make copy without renaming convenient. Keep the usual positional source-before-destination ordering. No sarusctl-specific `--notes`, `--platform`, `--json`, or `--skopeo` option is introduced; use existing configuration and verbosity conventions. Notes are inherited by default; the lower-level interfaces can supply an override independently.

Suggested help (the exact generated Clap layout is an implementation detail):

```text
Copy an image between two HPC image stores, preserving its manifest digest.

Usage: sarusctl image copy [OPTIONS] <SOURCE> [DESTINATION]

Arguments:
  <SOURCE>       Source image reference (Docker-compatible normalization)
  [DESTINATION]  Destination image reference (defaults to source naming)

Options:
      --from-store <PATH>  Source store (defaults to the effective HPC store)
      --to-store <PATH>    Destination store (defaults to the effective HPC store)
      --replace            Replace an existing destination reference
  -h, --help               Print help
```

Document that at least one endpoint must be explicit. Use Clap constraints where they fit the existing implementation, without relying on the parser to determine filesystem identity.

## 3. Store selection and defaults

The effective default store is the configured HPC image store, overridden by the existing top-level `--hpc-image-store` option when supplied. The two explicit endpoints override that default independently. The CLI loads the configuration and applies its existing override logic, then passes the optional explicit paths to `ImageService` for endpoint resolution. Do not introduce a second interpretation of the global override.

Assuming A is the effective default and A, B, C are distinct stores:

| `--from-store` | `--to-store` | Result |
| --- | --- | --- |
| omitted | B | A → B |
| B | omitted | B → A |
| B | C | B → C |
| omitted | omitted | Error: no explicit endpoint |
| A | omitted | Error: same store |
| omitted | A | Error: same store |
| B | B | Error: same store |

When both endpoint paths are explicit, the effective default is not an endpoint and must not be inspected, initialized or locked for copy. Configuration may still be loaded for tool settings.

Reuse the existing sarusctl policy for explicit HPC store paths: nonempty, absolute, valid UTF-8 (as in `apply_cli_store_overrides()`). The underlying Store maintains its existing path rules and Skopeo OCI transport validation (including the current colon limitation). Do not implement additional filesystem identity or canonicalization logic in sarusctl. Same-store detection, including aliases and permanent lock-file identity, belongs to Store. Preserve the underlying contextual error rather than reporting success for a copy that did not occur.

Concurrent multi-store operations assume consistent canonical naming of stores across processes/hosts; arbitrary mount aliasing is not a supported coordination guarantee. The Store and service documentation define the detailed locking assumptions.

## 4. Image reference handling and destination semantics

**The CLI must pass both original reference strings unchanged to ImageService.** Do not normalize at the CLI boundary, pre-parse with the literal Store `ImageSelector` grammar, insert defaults, strip digests, or perform local lookups. In particular, a bare short name may be accepted by the service even though the literal Store grammar would reject it without a tag or digest.

The service normalizes the source and any explicit destination independently, early in the operation, using its existing private Docker-compatible `normalized_selector()` helper. The normalized values are reused for subsequent calls, Store selection, destination naming and acquisition provenance. When destination is omitted, pass absence through to the service and Store. Do not fabricate a destination from the raw source or from a resolved mutable tag.

Examples of normalized service inputs:

| CLI reference | Normalized reference |
| --- | --- |
| `alpine` | `docker.io/library/alpine:latest` |
| `alpine:3.20` | `docker.io/library/alpine:3.20` |
| `team/tool:release` | `docker.io/team/tool:release` |
| `quay.io/team/tool:release` | `quay.io/team/tool:release` |

The Store API and low-level `hpc-image-store` CLI remain literal; they do not acquire normalization behavior. Consequently, a literal unnormalized ref created using the low-level CLI may be different from the normalized ref used by sarusctl. The service must not fall back to another spelling on lookup failure. Document this boundary where appropriate, rather than offering two implicit resolution policies. Normalization does not involve contacting a registry.

After normalization, Store applies the copy naming rules.

- A source digest takes precedence over a source tag and selects the committed stored root in the indicated repository.
- An explicit destination must have a tag after normalization. A bare name gets `latest`. Store returns `InvalidCopyDestination` for a digest-only destination, even when the source includes a digest.
- When the destination is omitted, use the normalized source name and tag. This retains the tag of a source that includes both a tag and a digest. If the source has only a digest, use its first 12 hexadecimal characters as the tag.
- For an explicit destination with both a tag and a digest, use the tag and report the syntactically valid digest as ignored. The digest places no constraint on the copied root. Use `CopyReport.ignored_destination_digest` to report it.

D and E below denote full 64-character hexadecimal digest values, and `first12(D)` is the generated tag (not literal input).

| Raw SOURCE | Raw DESTINATION | Result |
| --- | --- | --- |
| `alpine` | omitted | `docker.io/library/alpine:latest` |
| `alpine:3.20` | omitted | `docker.io/library/alpine:3.20` |
| `alpine:3.20` | `base:stable` | `docker.io/library/base:stable` |
| `alpine:3.20` | `base` | `docker.io/library/base:latest` |
| `alpine@sha256:D` | omitted | `docker.io/library/alpine:first12(D)` |
| `alpine@sha256:D` | `base@sha256:E` | Error: `InvalidCopyDestination` |
| `alpine:3.20` | `base:stable@sha256:E` | `docker.io/library/base:stable`; ignore E |
| `alpine:3.20` | `base@sha256:E` | Error: `InvalidCopyDestination` |
| `alpine:old@sha256:D` | omitted | `docker.io/library/alpine:old`; select content by D |

The actual resulting reference is provided by `CopyReport.local_ref`; do not duplicate this naming logic in sarusctl. These examples describe the end-to-end user contract, with normalization and naming implemented at their respective lower layers.

## 5. Examples

Copy from the default store to a project store, retaining the normalized reference:

```sh
sarusctl image copy ubuntu:24.04 --to-store /project/images
```

Copy from a project store to the default store:

```sh
sarusctl image copy ubuntu:24.04 --from-store /project/images
```

Copy between two explicit stores:

```sh
sarusctl image copy ubuntu:24.04 \
    --from-store /scratch/images --to-store /project/images
```

Copy and assign a different normalized destination reference:

```sh
sarusctl image copy ubuntu:24.04 base:stable --to-store /project/images
```

Override the default store for this invocation (here the source):

```sh
sarusctl --hpc-image-store /scratch/images \
    image copy ubuntu:24.04 --to-store /project/images
```

Explicitly replace a destination reference:

```sh
sarusctl image copy ubuntu:24.04 --to-store /project/images --replace
```

Copy using the full stored manifest digest, assuming the reference exists:

```sh
sarusctl image copy \
    ubuntu@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa \
    base:stable --to-store /project/images
```

## 6. Integration with ImageService

The baseline sarusctl uses `ImageServiceOps` and `RealImageServiceOps` as its application dependency-injection boundary. Extend this interface rather than calling the storage library directly from the command handler or reviving `HpcStoreOps`/`setup_imagestores()`.

Introduce the nested Clap `image` command group, map `image copy` to a dedicated `CommandSpec`, and dispatch through the existing configuration-loading and override path. The copy command must:

1. Validate the CLI shape and explicit endpoint path options using the existing sarusctl policy.
2. Pass the original `SOURCE` and optional `DESTINATION` strings, optional explicit endpoint paths, effective configuration and copy options through the new `ImageServiceOps` operation. Set `CopyOptions.replace` according to `--replace` and leave `notes: None` to inherit source notes.
3. The real adapter constructs `ImageService` from the supplied config and invokes `ImageService::copy_image()` with those unchanged values. The service owns endpoint resolution, normalization, configured Skopeo and destination provisioner locking; Store owns operational coordination and storage guarantees.
4. Convert the returned report or error into normal sarusctl output and status. No mutable tag re-resolution or extra runtime action is needed.

The prerequisite service contract is conceptually:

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

`CopyReport` contains the committed `local_ref`, `stored_root`, `content` and `ignored_destination_digest`. Adjust adapter signatures to the actual service API without changing these semantics. Extend the existing fake service/test implementation to cover the new operation and propagate its results.

Do not call `pull_command()`, `ensure_image()`, `pull_image()`, `import_image()`, `prepare_runtime_store()` or create a temporary runtime directory. The copy path does not need a Podman context or Parallax migration/cleanup. Do not acquire provisioner/store locks or initialize directories in sarusctl. The service acquires the actual destination's provisioner lock using its existing parent creation and lock policies; the source receives no provisioner lock, and the unrelated configured default is untouched.

## 7. Operation contract and presentation

The user-visible success and failure semantics are inherited from ImageService and Store:

- Require an initialized source with a resolvable image. No fallback registry acquisition, and no source initialization.
- Initialize a missing/empty destination if appropriate under existing provisioning and storage policies. The service preserves the provisioner-lock parent creation behavior; Store requires a prepared immediate parent and creates no missing ancestors. Failed operations can leave legitimate destination preparation/lock bookkeeping, but cannot publish an incomplete ref.
- Copy one supported stored OCI manifest, preserving its exact digest and making the destination independently usable. No Podman, Parallax, platform conversion, or network transfer. The source is unchanged by the copy itself; existing prerequisite recovery may still run.
- Reject collisions unless `--replace` is supplied, including existing refs with identical content. Replacement is not repair. Never interpret a collision as successful cached acquisition.
- Report success only when the copy report confirms durable publication and required cleanup. On failure, retain contextual messages about possibly visible publication rather than asserting that nothing changed. Follow existing success-zero/failure-nonzero CLI conventions.

Suggested human-readable output (not a new stable machine-readable format):

```text
Copied image
  From: /home/user/.local/share/hpc-images
  To:   /project/images
  As:   docker.io/library/ubuntu:24.04
  Digest: sha256:...
```

The path display may use the effective input endpoints (explicit path or configured default); do not represent these as verified canonical paths unless the service actually returns that information. This is presentation only, not a second authoritative endpoint resolution or an identity check. Use the actual `CopyReport.local_ref` and `stored_root` for the result. Do not display an unnormalized raw argument as the committed destination identity. If `ignored_destination_digest` is present, emit a clear diagnostic that the supplied destination digest was ignored, distinct from the actual preserved source root. Follow existing progress, stderr and verbosity conventions; no new structured-output mode is required.

Report invalid selectors, missing images, same-store rejection, collision and operational errors with useful endpoint/reference context. Preserve typed service/store failure information in existing application error mapping. A progress message may include the raw request as such, but references used by the operation or reported as stored identities must reflect the service's normalized values and returned report.

## 8. Acceptance scenarios and documentation

Use existing sarusctl parser/CLI and dependency-injection test patterns. The component tests should establish:

1. The `image copy` command group is visible in help; `SOURCE` is required and `DESTINATION` optional. At least one endpoint flag is required. Reject invalid explicit paths under existing CLI validation. Existing top-level commands and help remain compatible.
2. Both copy directions involving the default, two explicit endpoints, and a top-level default override. Verify the effective configuration and explicit endpoints passed to the service. Do not access a default store unrelated to the transfer.
3. Raw reference strings reach the service unchanged, including bare names, short names, registry ports, tag-plus-digest input and explicit digest destinations. Omitted destination stays `None`. Do not mock normalization into the sarusctl handler; the service tests establish actual normalization/naming. Verify normalized committed ref, manifest digest and ignored-digest diagnostic returned by the service are presented correctly.
4. `--replace` maps to the copy options with notes absent, and errors from the service (invalid normalized input, missing source, same-store alias, collision and post-publication failure) are surfaced without being turned into success. Existing status conventions hold.
5. No Podman, Parallax setup, job-local runtime allocation, pull, runtime cleanup or unrelated store access occurs along the copy command path. Existing `pull`, `images`, `rmi`, `run` behavior is unchanged.

Add a focused end-to-end CLI smoke test using the actual service/store when the prerequisite transfer fixture is available; do not duplicate the Store's detailed concurrency, durability and recovery suites in sarusctl. Run the relevant sarusctl crate checks, tests, formatting and diff validation. Document any unavailable integration harness or skipped check rather than claiming validation.

Update sarusctl's README/user-facing command documentation with syntax, examples, normalization, default endpoint rules, replacement behavior and the distinction from `pull`. Keep future image commands, HPC-store `pull` transport and unrelated changes out of the implementation plan.

## 9. Source anchors

- [`sarusctl/src/main.rs`: Clap and command mapping](https://github.com/sarus-suite/cluster-tooling/blob/39511a332e7bdd35e931b53d072bfb527eea2d6e/crates/sarusctl/src/main.rs).
- [`sarusctl/src/lib.rs`: ImageServiceOps and dispatch](https://github.com/sarus-suite/cluster-tooling/blob/39511a332e7bdd35e931b53d072bfb527eea2d6e/crates/sarusctl/src/lib.rs), especially `ImageServiceOps`, `RealImageServiceOps`, `apply_cli_store_overrides`, `pull_command`.
- [`hpc-image-store/src/provisioner.rs`: service and normalization helper](https://github.com/sarus-suite/cluster-tooling/blob/39511a332e7bdd35e931b53d072bfb527eea2d6e/crates/hpc-image-store/src/provisioner.rs).
- [`sarusctl/README.md`](https://github.com/sarus-suite/cluster-tooling/blob/39511a332e7bdd35e931b53d072bfb527eea2d6e/crates/sarusctl/README.md).
