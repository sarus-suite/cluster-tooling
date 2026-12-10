# Validation

The [architecture](architecture.md) defines the store's guarantees. Run the
checks below from the workspace root. The [archive](archive/) contains
historical plans and results.

## Local checks

```sh
cargo check --locked -p hpc-image-store
cargo test --locked -p hpc-image-store
cargo clippy --locked -p hpc-image-store --all-targets -- -D warnings
cargo fmt -p hpc-image-store -- --check
RUSTDOCFLAGS="-D warnings" cargo doc --locked -p hpc-image-store --no-deps
git diff --check
```

The library guide is included in crate rustdoc, so its examples compile as
doctests. If the full suite stops before reaching them, run
`cargo test --locked -p hpc-image-store --doc` separately. Review relative links
in the repository and API links in the generated documentation.

The ignored worker tests are subprocess entry points invoked by their owning
tests. Run the owning tests through the ordinary runner. The separately ignored
Docker Hub smoke test requires live registry access. Controlled registry fixtures
exercise pull without network access.

## Disposable containers-storage

The real-transfer test needs Podman, Skopeo, tar, sha256sum, and permission to
create rootless user namespaces and use overlay storage. The controlled registry
fixture also needs Python 3. The real-transfer test creates a temporary storage
configuration, verifies Podman's effective graph root, and runs transfers in a
child process against that configuration. The harness resets only storage it
creates. Its OCI fixtures are built locally.

For a focused run, use
`cargo test --locked -p hpc-image-store --test real_transfers -- --nocapture`.
To use an existing test configuration, set `CONTAINERS_STORAGE_CONF` to the
configuration of an **empty disposable** store and set
`HPC_IMAGE_STORE_TEST_DISPOSABLE=1`. Podman and Skopeo must use that same store.
With older rootless Podman, specify `rootless_storage_path` alongside `graphroot`.
The harness leaves caller-supplied storage for the caller to clean up. Cached
images can mask missing-content export failures, so start each run with an empty
store.

Use an isolated, private `XDG_RUNTIME_DIR` if Podman's runtime state is shared
with another boot or runner. The test process needs permission to create the
rootless namespace. Some installations require the caller to enter it with
`podman unshare` before running Cargo. The standalone Skopeo OCI-to-OCI lock and
interruption tests in the library target require neither Podman storage nor
registry access.

## Validation record

### 7 December 2026 — ImageService copy closeout

The full crate suite passed 328 tests on Linux with Rust 1.99.1, Skopeo 1.18.0,
and Podman 5.4.2. The run included the service endpoint, normalization, and
destination lock tests, a disposable rootless Podman/Skopeo round trip, and
nine doctests. The owning tests exercised ten ignored subprocess workers. The
opt-in Docker Hub smoke test remained ignored.

The crate check, format check, strict rustdoc, and diff whitespace check passed.
Dependency-inclusive strict Clippy stopped on existing `raster` lints. Crate-only
strict Clippy passed. The suite needed access to the configured Cargo build cache.
Cross-node locking, namespace visibility, filesystem primitives, and crash
durability on Lustre and VAST still require deployment-site qualification.
See the [archived Stage 4 record](archive/image-service-copy-development-record.md#stage-4--verify-and-close-out-the-crate)
for commands and per-target results.

### 7 December 2026 — Store-to-store copy closeout

The full crate suite passed on Linux with Rust 1.99.1, Skopeo 1.18.0, and
Podman 5.4.2. It ran 312 tests, including 246 library tests, 36 CLI tests,
16 service integration tests, five controlled-registry tests, one disposable
Podman/Skopeo round trip, and eight doctests. The test runners left nine internal
worker entry points and the opt-in Docker Hub smoke test ignored. The owning tests
exercised the worker entry points.

Copy coverage included exact digest preservation, independent use after source
removal, opposite-direction copies, surviving-child lock inheritance,
destination-only recovery, and CLI JSON and error behavior. The alias fixtures
exercise canonical root and hard-linked lock identity equality locally.

The crate check, format check, strict rustdoc, and diff whitespace check passed.
Dependency-inclusive strict Clippy stopped on the existing `raster` warnings.
Crate-only strict Clippy and the focused copy suite passed after correcting one
lint in a copy test. The test suite needed write access to the configured Cargo
build cache. See the [archived Stage 7 record](archive/hpc-image-store-copy-development-record.md#stage-7-verification)
for exact commands and target results.

### 4 December 2026 — Scoped baseline

On 4 December 2026, the scoped runtime suite passed on Linux with Rust 1.99.1,
Podman 5.4.2, and Skopeo 1.18.0. It ran 203 library tests, 31 CLI tests, five
controlled-registry tests, and one real-transfer test. The library and CLI runners
kept six and one internal workers ignored respectively. The scoped run omitted
the separate service integration targets and dedicated digest-reference and
creation-time fallback tests. The live registry smoke test remained ignored.

| Contract | Local evidence |
| --- | --- |
| Initialization and format | Library and CLI tests cover concurrent and interrupted setup, prepared-parent and format rejection, and operations that require completed setup. The real lifecycle starts with an empty format-2 inventory from a missing root. |
| Coordination and recovery | Process tests cover shared readers, writer exclusion across names, lock timeouts, and interrupted mutation recovery. The real export test and standalone Skopeo lock test verify that a surviving child retains the store lock after the parent exits. The interrupted real Skopeo acquisition recovers its staging on list. |
| Acquisition, export, and removal | The real lifecycle imports and replaces a ref, verifies the exported replacement, and checks immediate cleanup, shared object retention, and permanent lock identity. Controlled registry tests cover pull, pinned digests, replacement and export. |
| Safe reclamation and queries | Synthetic fixtures and injected failures exercise publication ordering, shared reachability, namespace syncs, preservation of unexpected content, typed cleanup errors, and retry. Library and CLI tests cover lightweight existence, explicit structural check, and rejection of the retired maintenance command. |

The real-transfer test passed with temporary overlay storage, an isolated
`XDG_RUNTIME_DIR`, and permission for the rootless namespace. An earlier attempt
using the runner's default runtime directory hit Podman's stale boot-ID cache.
The isolated attempt under the restricted sandbox failed at namespace creation.

The crate check, seven doctests, strict rustdoc, relative Markdown links,
generated links for `Store::resolve` and `ContentMetadata::created`, and the diff
whitespace check passed. Strict Clippy stopped on existing warnings in the
`raster` dependency.
At that revision, the crate's format check flagged trailing whitespace in
`src/provisioner.rs`. The Rust files changed here passed an isolated format
check.

## Qualification limits

Local interruption and sync-failure tests establish operation ordering and
recovery behavior. Actual power-loss persistence and cross-node behavior,
including locking, namespace visibility, and required filesystem primitives,
require tests on the deployment filesystem for both Lustre and VAST. Use
consistent canonical store paths across participating clients when qualifying
cross-node copy coordination.

Explicit checking can miss same-size corruption and invalid compressed or tar
data. It checks structure and object availability without hashing blobs or
unpacking layers. Live registry interoperability and deployment-specific
authentication, trust policy, and media-type combinations require separate
environments.
