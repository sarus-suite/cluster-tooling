# HPC image store

Persistent, user-owned, filesystem-based OCI container image storage on Linux.
The workspace-private crate provides a synchronous Rust library and the
`hpc-image-store` low-level CLI for debugging and direct interaction.

Import images from local Podman containers-storage, pull one OCI image manifest
directly from a registry, copy an image between stores, and export
stored images back to containers-storage.
The store shares immutable image objects between refs. It also supports inventory,
structural checking, lightweight existence and digest-reference queries, and explicit ref removal
with immediate unused-content reclamation.

## Quick start

Build the CLI from the workspace root:

```sh
cargo build --locked -p hpc-image-store --release
```

Transfers need Skopeo; import also needs Podman. Use the caller's existing local
containers-storage context. Put the executable from Cargo's release output
directory (normally `target/release/`) on your `PATH` and select a store beneath
an already prepared parent directory. See the
[administration guide](docs/administration.md) for installation and preparation.

```sh
hpc-image-store --store /scratch/me/images import localhost/tool:latest analysis/tool:release
hpc-image-store --store /scratch/me/copied-images copy --from-store /scratch/me/images analysis/tool:release
hpc-image-store --store /scratch/me/images list
hpc-image-store --store /scratch/me/images exists analysis/tool:release
hpc-image-store --store /scratch/me/images resolve analysis/tool:release
hpc-image-store --store /scratch/me/images check analysis/tool:release
hpc-image-store --store /scratch/me/images export analysis/tool:release localhost/restored:latest
hpc-image-store --store /scratch/me/images remove analysis/tool:release
```

Import, pull, and list initialize a missing or empty store beneath its prepared parent.
Copy can also initialize its destination and requires an initialized source.
There is no separate `init` command. A failed initialization is recorded and can
be recovered by retrying  with an operation that can initialize the affected store.
Remove requires an initialized store and finishes unused-content reclamation
before success, preserving shared objects and namespace prefixes needed by
other names. Import, pull, copy, and their replacements
also complete their own durable staging cleanup and reclamation. Unrecorded
remnants remain preserved; there is no general reclamation interface.

`exists` is silent; `resolve` prints the stored image's literal repository name and
root digest as `name@sha256:…`, without a tag.
Both commands return status 0 when found, 1 when absent, 125 on an operational error,
and 2 for invalid usage. They require an initialized store and do not establish image
health; use explicit `check` for that.

Cleanup failures are errors recovered during later operation preparation. A
removed name can already be absent when damage elsewhere blocks cleanup and
prevents ordinary store access. See the user guide's
[recovery guidance](docs/user-guide.md#recovery-failures-and-manual-resolution);
the store provides no repair command or recovery bypass.

## Documentation

- [Architecture](docs/architecture.md): authoritative behavior, guarantees, and storage decisions.
- [User guide](docs/user-guide.md): CLI workflows, selection, output, and troubleshooting.
- [Rust library guide](docs/library-guide.md): API usage, reports, errors, and compiled examples.
- [Administration](docs/administration.md): installation, storage preparation, and maintenance.
- [Validation](docs/validation.md) covers checks, test harnesses, and qualification limits.
- [Archive](docs/archive/) contains historical design, plans, and validation records.

The store retains one platform-specific OCI manifest per ref. A registry tag may
select it through an index, but complete-index acquisition, multi-platform stored
images, and index export remain unsupported. Structural checks do not hash blobs
or certify that an image will run. Lustre/VAST cross-node behavior and crash
durability remain unqualified. The current versions are store format 2, ref
metadata schema 4, and mutation snapshot version 2. Unsupported versions are
rejected without migration.
