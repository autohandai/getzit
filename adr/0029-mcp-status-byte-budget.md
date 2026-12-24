# 29. Byte-bound MCP status and paginate its inventories

## Context

PR #1 bounds the number of conflict reasons shown per change. It does not bound
the total number of changes, workspaces, worktrees or the sizes of other fields.
The MCP transport writes a single newline-delimited JSON-RPC message containing
a pretty JSON string; quotes, escapes, envelope, id and LF count toward its size.

## Decision

Bound standalone status responses by encoded bytes, default 512 KiB, maximum
1 MiB, configurable per call down to 4 KiB. These are policy choices, not
measurements of a particular client's limit. Preserve the preexisting status
shape when it fits. Expose a continuation and total/returned inventory counts
when it does not. Keep the PR #1 reason cap. Cursor order is changes, managed
workspaces, registered worktrees, with their original order within each array.
A SHA-256 fingerprint of the complete ordered overview binds the offset to the
observed snapshot. A different snapshot forces a restart; nothing is pinned
or stored server-side. The cursor is an opaque read-only continuation, not an
authentication token. The byte limit can change between pages.

Each page repeats current; exceptionally large current/rows become explicitly
marked reference previews, not silently dropped rows. A preview's ordinal is
zero-based within its inventory. The full change is available via zit_show;
the complete workspace/worktree inventory via local CLI status --json. The
CLI and other interfaces do not use this new projection.

Reject an entire JSON-RPC batch containing a status request before any member
runs: the alternative would require bounding unrelated replies such as zit_show
or changing batch framing. Echo each request ID in a bounded error array when
possible; if the error array cannot fit, return one null-ID invalid-request
error. Standalone status IDs larger than 512 encoded bytes also get a null-ID
error, since an arbitrarily large caller-controlled ID cannot be echoed under
a fixed cap. Non-status batches retain their existing behavior.

## Trade-offs

Pagination bounds the transport, not the collection. The full inspection,
including overlaps, still happens per page. The streaming size counter avoids
allocating an oversized wire string just to test whether it fits, and measures
the final page again as a guard. No caches or new dependencies are introduced.
Under active edits, users may have to restart scanning; an atomic server-side
snapshot would need additional state and eviction policy. Future work can
project or page at the overview collection layer if measurements justify it.
