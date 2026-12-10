# sarusctl image copy implementation plan

## Summary

Introduce `sarusctl image copy [OPTIONS] <SOURCE> [DESTINATION]` for copying one
stored image between distinct local HPC stores while preserving its manifest
digest. Keep existing commands and behavior. `sarusctl` handles argument
parsing, configuration overrides, and presentation. ImageService and Store
handle normalization, endpoint resolution, locking, transfer, publication, and
recovery.

Run the commands in each gate from the workspace root.

The [sarusctl image copy design](sarusctl-image-copy-design.md) defines the CLI
contract and its [naming rules](sarusctl-image-copy-design.md#4-image-reference-handling-and-destination-semantics).
The [ImageService development record](../../../hpc-image-store/docs/archive/image-service-copy-development-record.md)
documents the implemented service contract and its validation.

## Stage 0. Establish the development record and baseline

Create `sarusctl-image-copy-development-record.md` next to this plan when feature
development starts. Link it to this plan and the CLI design. At each gate record
the revision, stage status, exact commands and outcomes, any skipped checks and
their reasons, unresolved issues, and the next stage. Advance once the current
stage's checks pass. Record reproduced baseline failures separately so they can
be distinguished from regressions.

Run the baseline gate:

```sh
cargo test --locked -p hpc-image-store --test image_service_provisioning copy
cargo test --locked -p sarusctl --no-fail-fast
cargo fmt -p sarusctl -- --check
git diff --check
```

At `4665fcf`, the service copy filter passed 13 tests and ignored one subprocess
helper. Formatting, diff validation, and crate-scoped Clippy passed. The
`sarusctl` suite had one existing failure,
`pull_validates_syntax_before_setup_and_rejects_invalid_store_paths`. It expects
`failed to open provisioner lock`. The current provisioner reports that the
HPC store parent exists and is not a directory. Three runtime smoke tests were
ignored by design. Recheck the baseline when development starts.

## Stage 1. Implement copy dispatch through ImageService

- Add `CommandSpec::ImageCopy` with a raw `String` source, an optional `String`
  destination, optional `PathBuf` endpoints, and a `replace` flag. Extend
  `ImageServiceOps` with the method below. The real adapter constructs
  `ImageService` from the effective configuration and calls its existing
  `copy_image` method with both endpoint paths wrapped in `Some`.

  ```rust
  fn copy_image(
      &self,
      config: &Config,
      source: &str,
      destination: Option<&str>,
      from_store: &Path,
      to_store: &Path,
      options: &CopyOptions,
  ) -> Result<CopyReport, AppError>;
  ```

- Load configuration through `load_config_with_overrides`. In the copy
  handler, require at least one explicit endpoint, including for direct
  `CommandSpec` calls. Share the nonempty, absolute, UTF-8 path validation
  used by `--hpc-image-store` for supplied paths and preserve that option's
  diagnostics. Fill an omitted endpoint from the effective configured HPC
  store. Pass both resulting paths and the raw reference strings to the
  adapter with `CopyOptions { replace, notes: None }`.
  Filesystem identity checks remain with Store. Copy requires no runtime setup.
- On success, display `CopyReport.local_ref` and `stored_root` on stdout with
  the effective input paths as supplied or configured. Send the ignored
  destination digest from the report to stderr when present. In the real
  adapter, match typed service errors before mapping invalid references and
  invalid destination naming to `AppError::UnsupportedInput` and operational failures to
  `AppError::Runtime`. Include endpoint and reference context and retain the
  underlying diagnostic, including any warning that publication may already
  be visible. Emit the success summary only when the service returns a report.

**Gate.** Run `cargo test --locked -p sarusctl --lib`. Extend the existing fake
to capture both resolved endpoint paths and return a report or application
error. Cover both default-store directions, two explicit endpoints, the global
override, and rejection of empty, relative, and non-UTF-8 endpoint paths.
Verify unchanged raw references including
bare names, registry ports, and tag-plus-digest forms. Check omitted destination,
replacement, inherited notes, and report-driven output. Exercise invalid
references, missing sources, aliases, collisions, and potentially visible
publication. Assert that dispatch invokes copy without provisioning or runtime
calls.

## Stage 2. Expose and verify the CLI syntax

Add the nested Clap `image copy` command. Require `SOURCE`, accept optional
`DESTINATION`, and put `--from-store` and `--to-store` in a required group that
permits both flags. Parse paths as `PathBuf` and expose `--replace` as a switch.
Keep `--hpc-image-store` in its existing top-level position. Document the
endpoint requirement and defaults in copy help.

**Gate.** Run `cargo test --locked -p sarusctl --test cli`. Verify top-level,
group, and copy help, required arguments, acceptance of both endpoint flags
together, and rejection of unsupported copy options. Check that Clap usage
errors exit 2, application errors exit 1, and existing command invocations
still parse.

## Stage 3. Verify the command against real local stores

Add `tests/image_copy.rs`. Use the existing
[controlled Skopeo fixture](../../../hpc-image-store/tests/fixtures/image-service-tools.py)
and public Store APIs to seed and inspect temporary stores. Run the actual
`sarusctl` binary against ImageService and Store. Clear the fixture call log
after seeding so assertions cover the copy invocation.

**Gate.** Run `cargo test --locked -p sarusctl --test image_copy`.

- Verify that a copy with an omitted endpoint uses the overridden default,
  preserves the manifest digest, and commits the expected normalized reference.
  Exercise two explicit stores and confirm that the unrelated default and its
  provisioner lock remain absent.
- Verify collision failure with identical content, explicit replacement with a
  different root, same-store alias rejection, and an ignored destination digest
  on stderr. Verify committed refs and digests through Store.
- Check the fixture log for the Skopeo capability probe and local OCI transfer.
  Verify that the command leaves the runtime directory empty and creates no
  Parallax store. Use the existing Store and ImageService suites for durability,
  recovery, and concurrency coverage.

## Stage 4. Verify and archive

Leave the sarusctl README untouched. Verify the [design examples](sarusctl-image-copy-design.md#5-examples)
against `sarusctl image copy --help` and the existing dispatch, CLI, and local-store
tests. Check both default-store directions, two explicit endpoints, the top-level
override, renaming, replacement, and digest naming.

Run and record the final gate:

```sh
cargo check --locked -p sarusctl
cargo test --locked -p sarusctl --no-fail-fast
cargo clippy --locked -p sarusctl --all-targets --no-deps -- -D warnings
cargo fmt -p sarusctl -- --check
git diff --check
cargo test --locked -p hpc-image-store --test image_service_provisioning copy
```

Require the copy gates to pass and resolve new regressions. Record the tested
revision, exact commands, outcomes, and any reproduced baseline exception or
unavailable check in the development record. Compare with the corrected Stage 0
baseline. Once the gate passes, move the design, this plan, and the development
record together into `crates/sarusctl/docs/archive/`. Verify the archived links
and formatting, and confirm the README has no diff.
