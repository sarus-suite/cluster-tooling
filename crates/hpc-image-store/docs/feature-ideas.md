# Feature Ideas

This document contains high-level ideas and concepts for future features
to be considered for design and implementation in the store.

It does not constitute a roadmap nor a commitment about the features
and their timelines.

## Align destination naming across acquisitions

Revisit whether `Store::import()` and `Store::pull()` should follow the
[copy naming policy](hpc-image-store-copy-design.md#3-literal-selector-and-destination-semantics).
Today, import and pull accept an explicit digest-only destination when the
source has an explicit digest and generate a tag from that source digest.
Consider requiring a tag on every explicit destination and generating a tag
only when the caller omits the destination for a digest-only source. Review
library and CLI callers that rely on the current behavior before changing it.

## Align existence with digest-reference resolution

Consider making `Store::exists()` require the same readable identity as
`Store::resolve()`. With that contract, existence could delegate to resolution
and return `self.resolve(selector).map(|reference| reference.is_some())`,
preserving typed errors and returning false only for definite absence.

This would change tag-only existence: a terminal entry would need a canonical
confined pointer and a readable valid root index. Dangling or malformed pointers
and unreadable or invalid indexes would return errors instead of counting as
present. Tagged existence would also read the root index. The silent `exists`
CLI would consequently return operational-error status 125 for these cases,
where it currently returns 0. Digest existence already shares resolution's
identity requirements. The stricter contract would still certify neither image
health nor continued availability and would reserve nothing.

Before implementation,
review callers that rely on terminal-entry presence and update the architecture,
guides, and library/CLI regression tests to describe and verify the stricter
contract. Retain resolution's preparation, recovery, and shared-lock guarantees.

## Initialization policy for all operations

Consider whether every operation should be capable of initializing a store and therefore
recovering failed initialization. Assess filesystem side effects of queries,
prepared-parent permissions, errors, and shared-reader concurrency before
changing that policy. Current implementation deliberately allows initialization
only by import, pull, and list;
remove, exists, export, and check preserve pending setup and return an error,
including after marker publication.

## Guided in-place repair

The motivation is to help users restore a damaged store to working order in
place, preserving healthy images, local names, notes, and provenance instead
of requiring them to discard and recreate the store. Current operational
guidance is in the [user guide](../user-guide.md#recovery-failures-and-manual-resolution).

Image removal records intent, durably unlinks the
target, then proves remaining reachability and removes content. A damaged
remaining ref can block cleanup after the name is gone, leaving a pending record
that prevents ordinary access even to healthy images. If that damage cannot be
resolved, the store provides no built-in recovery path to restore access.
Current implementation has no preflight traversal, diagnostic
bypass, or repair facility.

A future assessment should consider:

- Diagnostics that can inspect a store whose pending recovery is blocked,
  while leaving ordinary operation preparation's recovery requirement intact.
- A proposed repair plan and preview that distinguish verified corrections,
  operator decisions, and irrecoverable losses. Preserve unexpected contents
  and recovery evidence, potentially through a documented quarantine mechanism.
- Targeted restoration of missing or damaged immutable objects from trusted
  backups or explicitly selected sources, with verification against the stored
  digest. Mutable tags and cached display metadata must not establish identity.
- Reconciliation of refs, wrappers, and pending records only where the intended
  identity and state can be established. Preserve healthy shared content and
  operational metadata, and require explicit decisions where evidence conflicts.
- Exclusive coordination through the permanent store lock, respect for
  surviving transfer children, and durable, resumable repair work with a clear
  report of changes and remaining failures.

Before implementation, decide which damage classes are supported, what evidence
authorizes each correction, how replacement sources are selected, how quarantine
and backups are managed, and when operator input is required. Validation should
include interrupted repair, preservation of unaffected refs and shared objects,
and honest reporting when original bytes or metadata cannot be recovered. A
repair facility cannot reconstruct information that has been lost without a
trustworthy source; it must not silently drop damaged refs or metadata to report
a healthy store. No general repair is currently implemented.
