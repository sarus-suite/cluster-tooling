# sarusctl image copy development record

This record follows the [implementation plan](sarusctl-image-copy-implementation-plan.md)
and the [CLI design](sarusctl-image-copy-design.md).

## Stage 0 — Establish the development record and baseline

Started on branch `sarusctl-image-copy` at
`498f5bcae890f9b6d85d70fcde7fd530cc4f4764`. The gate was rerun at the same
revision with the pull test assertion fixed in the working tree.

### Baseline gate

| Command | Exit code | Outcome |
| --- | ---: | --- |
| `cargo test --locked -p hpc-image-store --test image_service_provisioning copy` | 0 | 13 passed, 1 ignored, 11 filtered out |
| `cargo test --locked -p sarusctl --no-fail-fast` | 0 | 98 passed, 3 ignored |
| `cargo fmt -p sarusctl -- --check` | 0 | Passed |
| `git diff --check` | 0 | Passed |

Both test commands ran with write access to the configured Cargo cache, which
was read-only in the sandbox during the initial baseline run.

The service runner ignored `copy_lock_worker` during ordinary discovery. The
owning tests invoked it as a subprocess. The three `sarusctl` runtime smoke
tests were ignored by design because they require Podman, Parallax, and host
configuration.

**Status.** Stage 0 is complete. Next is Stage 1, implementing copy dispatch
through `ImageService`.

## Stage 1 — Implement copy dispatch through ImageService

Implemented and verified in the working tree on `sarusctl-image-copy` at
`ea660792f2691e997b486d1aa7cb7655cf56be5a`.

`CommandSpec::ImageCopy` loads configuration and invokes the copy handler.
The handler validates explicit endpoints, fills an omitted endpoint from the
effective configured HPC store, and forwards both paths and the raw references
to the adapter. The adapter passes both paths as explicit endpoints to
`ImageService`. The success summary uses the committed reference and digest
from the service report. The real adapter converts typed service errors to
`AppError` with the original diagnostic, including warnings that publication
may already be visible.

| Command | Exit code | Outcome |
| --- | ---: | --- |
| `cargo test --locked -p sarusctl --lib` | 0 | 65 passed, 0 ignored |
| `cargo test --locked -p sarusctl --no-fail-fast` | 0 | 101 passed, 3 ignored |
| `cargo fmt -p sarusctl -- --check` | 0 | Passed |
| `git diff --check` | 0 | Passed |

The three runtime smoke tests were ignored by design because they require
Podman, Parallax, and host configuration.

After the adapter refactor, `cargo test --locked -p sarusctl --lib` passed all
66 tests. Formatting and diff checks passed.

**Status.** Stage 1 is complete with no unresolved issues at this gate.
Stage 2 adds and verifies the Clap command.

## Stage 2 — Expose and verify the CLI syntax

Implemented and verified in the working tree on `sarusctl-image-copy` at
`8455dab8e7472d7c0fd2f7119267442b0929614d`.

Clap exposes `sarusctl image copy` with a required source, optional
destination, one or both endpoint flags, and `--replace`. Copy help explains
the default for an omitted endpoint and the top-level `--hpc-image-store`
override. Parser and binary tests verify argument forwarding, usage errors
with exit 2, and endpoint validation errors with exit 1.

| Command | Exit code | Outcome |
| --- | ---: | --- |
| `cargo test --locked -p sarusctl --test cli` | 0 | 18 passed, 0 ignored |
| `cargo test --locked -p sarusctl --no-fail-fast` | 0 | 107 passed, 3 ignored |
| `cargo fmt -p sarusctl -- --check` | 0 | Passed |
| `git diff --check` | 0 | Passed |

Both test commands ran with write access to the configured Cargo target
directory after the first CLI gate attempt exited 101 because that directory
was read-only in the sandbox. The three runtime smoke tests were ignored by
design because they require Podman, Parallax, and host configuration.

**Status.** Stage 2 is complete with no unresolved issues at this gate.
Stage 3 verifies the command against real local stores.

## Stage 3 — Verify the command against real local stores

Implemented and verified in the working tree on `sarusctl-image-copy` at
`16c1276ce28855a58449a8632a6b6c2a818ffd84`.

Four integration tests run the `sarusctl` binary against real local HPC stores
with the controlled Skopeo fixture. They cover the overridden default source,
two explicit endpoints, the ignored destination digest warning, identical-content
collision, replacement with a different manifest, and same-store alias
rejection. They resolve committed refs through `Store`, check the fixture log
for local OCI transfers, and verify that the runtime directory stays empty and
the Parallax store stays absent.

| Command | Exit code | Outcome |
| --- | ---: | --- |
| `cargo test --locked -p sarusctl --test image_copy` | 0 | 4 passed, 0 ignored |
| `cargo fmt -p sarusctl -- --check` | 0 | Passed |
| `git diff --check` | 0 | Passed |

**Status.** Stage 3 is complete with all checks run and no unresolved issues.
Stage 4 runs the final gate and archives the feature documents.

## Stage 4 — Verify and archive

Ran the final gate on `sarusctl-image-copy` at
`e2e32d6a7e17e8a964fa8abfd6538344a7a5f16f`, with only closeout documentation edits
in the working tree. The revised closeout leaves the README untouched and
archives the three feature documents together.

| Command | Exit code | Outcome |
| --- | ---: | --- |
| `cargo check --locked -p sarusctl` | 0 | Passed |
| `cargo test --locked -p sarusctl --no-fail-fast` | 0 | 111 passed (including 4 local-store copy tests), 3 ignored |
| `cargo clippy --locked -p sarusctl --all-targets --no-deps -- -D warnings` | 0 | Passed |
| `cargo fmt -p sarusctl -- --check` | 0 | Passed |
| `git diff --check` | 0 | Passed |
| `cargo test --locked -p hpc-image-store --test image_service_provisioning copy` | 0 | 13 passed, 1 ignored, 11 filtered out |
| `cargo run --locked -p sarusctl -- image copy --help` | 0 | Confirmed arguments, flags, and endpoint defaults |

The initial `sarusctl` test and Clippy runs exited 101 because the configured
Cargo target directory was read-only in the sandbox. Both passed with write
access to that directory. The three runtime smoke tests require Podman,
Parallax, and host configuration and remain ignored by design. The ImageService
suite exercised the ignored `copy_lock_worker` helper in subprocesses.

Checked the design examples against CLI help and the passing dispatch,
CLI, local-store, and ImageService tests. Dispatch covers both default-store
directions. The local-store tests cover the top-level override, two explicit
endpoints, renaming, digest preservation, and replacement. The ImageService
tests cover digest selection and destination naming.

**Status.** Stage 4 is complete. The pull validation test passed against the
corrected Stage 0 baseline. All required checks passed and no new regressions
were observed.
