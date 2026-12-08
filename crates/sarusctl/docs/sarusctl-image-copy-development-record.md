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
