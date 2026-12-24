# snip-proto — The Sync Wire Protocol

[← Back to Overview](overview.md)

## Overview

`snip-proto` is the smallest workspace crate: the Protobuf schema for the
snip-it sync service and the **checked-in** tonic/prost stubs generated from
it. It is the contract between the `snip-it` client and the `snip-sync`
server.

**Files**:

| File | Lines | Role |
|------|-------|------|
| `snip-proto/proto/sync.proto` | 222 | The schema — the source of truth |
| `snip-proto/src/snip_proto.rs` | 1334 | The **generated** stubs (checked in, never hand-edited) |
| `snip-proto/src/lib.rs` | 5 | The crate root |

**Not covered here:** the client-side gRPC wrapper and retry policy
(`src/sync.rs`), the merge and conflict-resolution rules
(`src/sync_commands.rs`), the server implementation (`snip-sync/src/lib.rs`),
and the encryption of synced payloads (`.skills/encryption-module.md`).

The crate has **no dependencies beyond the tonic/prost stack** and **no
`build.rs`** — see [Code Generation](#code-generation).

## Crate Shape

```rust
// snip-proto/src/lib.rs:1-5
pub mod sync {
    include!("snip_proto.rs");
}

pub use sync::*;
```

The generated file is `include!`d into a `sync` module and then re-exported
flat, so consumers write `snip_proto::Snippet` — not
`snip_proto::sync::Snippet`.

In the client crate the whole crate is aliased:

```rust
// src/lib.rs:43
pub(crate) use snip_proto as proto;
```

so client code uses `crate::proto::Snippet` (usually imported with an alias:
`use crate::proto::Snippet as ProtoSnippet;` — `src/sync_commands.rs:12`).

The server crate depends on `snip-proto` directly by path
(`snip-sync/Cargo.toml:58`).

## The SnippetSync Service

```protobuf
// snip-proto/proto/sync.proto:7
service SnippetSync {
```

The package is `snip_proto` (`snip-proto/proto/sync.proto:3`), so the fully
qualified service name is `snip_proto.SnippetSync`
(`snip-proto/src/snip_proto.rs:1362`).

### The 11 RPCs

| # | RPC | Request | Response | Server impl | Used by the `snip-it` client |
|---|-----|---------|----------|-------------|-------------------------------|
| 1 | `GetSnippets` | `GetSnippetsRequest` | `SnippetList` | `snip-sync/src/lib.rs:1241` | **No** |
| 2 | `PushSnippets` | `PushSnippetsRequest` | `PushSnippetsResponse` | `snip-sync/src/lib.rs:1351` | Yes — `src/sync.rs:994` |
| 3 | `Sync` | `SyncRequest` | `SyncResponse` | `snip-sync/src/lib.rs:1558` | Yes — `src/sync.rs:1070` |
| 4 | `Health` | `HealthRequest` | `HealthResponse` | `snip-sync/src/lib.rs:1117` | Yes — `src/sync.rs:1103` |
| 5 | `Register` | `RegisterRequest` | `RegisterResponse` | `snip-sync/src/lib.rs:1134` | Yes — `src/sync.rs:1142` |
| 6 | `CreateLibrary` | `CreateLibraryRequest` | `CreateLibraryResponse` | `snip-sync/src/lib.rs:1878` | Yes — `src/sync.rs:1242` |
| 7 | `ListLibraries` | `ListLibrariesRequest` | `ListLibrariesResponse` | `snip-sync/src/lib.rs:1939` | Yes — `src/sync.rs:1188` |
| 8 | `DeleteLibrary` | `DeleteLibraryRequest` | `DeleteLibraryResponse` | `snip-sync/src/lib.rs:2000` | **No** |
| 9 | `ListPremadeLibraries` | `ListPremadeLibrariesRequest` | `ListPremadeLibrariesResponse` | `snip-sync/src/lib.rs:2060` | Yes — `src/sync.rs:1321` |
| 10 | `GetPremadeLibrary` | `GetPremadeLibraryRequest` | `GetPremadeLibraryResponse` | `snip-sync/src/lib.rs:2112` | Yes — `src/sync.rs:1354` |
| 11 | `SearchPremadeLibraries` | `SearchPremadeLibrariesRequest` | `SearchPremadeLibrariesResponse` | `snip-sync/src/lib.rs:2184` | Yes — `src/sync.rs:1398` |

The server implements all 11. The client calls **9** — it never calls
`GetSnippets` (it always uses the bidirectional `Sync`) and never calls
`DeleteLibrary` (the client's `delete_library` at `src/library/manager.rs:496`
is a *local* library delete, unrelated to the RPC).

### Generated Rust surface

| Symbol | Location |
|--------|----------|
| `SnippetSyncClient<T>` | `snip-proto/src/snip_proto.rs:285` (module `snippet_sync_client` at `:285`) |
| `SnippetSync` server trait | `snip-proto/src/snip_proto.rs:665` (module `snippet_sync_server` at `:654`) |
| `SnippetSyncServer<T>` | `snip-proto/src/snip_proto.rs:753` |
| `SERVICE_NAME` | `snip-proto/src/snip_proto.rs:1362` — `"snip_proto.SnippetSync"` |

Every RPC becomes an `async fn` on the trait and a method on the client, with
the RPC name converted to `snake_case` (`GetSnippets` → `get_snippets`).

## The `Snippet` Message

```protobuf
// snip-proto/proto/sync.proto:99-118
message Snippet {
    string id = 1;
    string description = 2;
    string command = 3;
    repeated string tags = 4;
    int64 created_at = 5;
    int64 updated_at = 6;
    string device_id = 7;
    bool deleted = 8;
    bool encrypted = 9;
}
```

**9 fields.** The wire struct is `snip_proto::Snippet`; client code aliases
it to `ProtoSnippet` to distinguish it from the local model
`crate::library::Snippet`.

| # | Field | Type | Semantics |
|---|-------|------|-----------|
| 1 | `id` | `string` | Client-generated stable identifier (required, non-empty) |
| 2 | `description` | `string` | Plaintext when `encrypted` is false; **empty** for encrypted records |
| 3 | `command` | `string` | Plaintext command when `encrypted` is false; the **encrypted payload** otherwise |
| 4 | `tags` | `repeated string` | Plaintext when `encrypted` is false; **empty** for encrypted records |
| 5 | `created_at` | `int64` | Unix timestamp of creation |
| 6 | `updated_at` | `int64` | Unix timestamp used for last-write-wins conflict resolution |
| 7 | `device_id` | `string` | Client/device identifier — the deterministic tie-breaker |
| 8 | `deleted` | `bool` | Deletion tombstone |
| 9 | `encrypted` | `bool` | `command` holds a client-encrypted payload |

### `output` Is Not a Wire Field

**`output` is a local-only field and is not on the wire.** It is not part of
`ProtoSnippet`, and the client's conversion sets it to nothing at all:

```rust
// src/sync_commands.rs:423-437
impl From<&Snippet> for ProtoSnippet {
    fn from(s: &Snippet) -> Self {
        ProtoSnippet {
            id: s.id.clone(),
            description: s.description.clone(),
            command: s.command.clone(),
            tags: s.tags.clone(),
            created_at: s.created_at,
            updated_at: s.updated_at,
            device_id: s.device_id.clone(),
            deleted: s.deleted,
            encrypted: false,
        }
    }
}
```

`output`, `folders`, and `favorite` are local-only and are excluded from the
conflict fingerprint (see [sync.md](sync.md)). This is why
`snp edit --output` requires `--filter` unless an exact selector is given —
an exact selector is the only way to name a snippet that is not otherwise
searchable by its `output` value.

### The `deleted` Tombstone

`deleted = true` marks a **deletion tombstone**: the snippet's content is
gone, but the record must survive so that other devices learn about the
deletion instead of resurrecting the old content.

Tombstone visibility differs by RPC:

| RPC | `include_deleted` | Tombstones returned? | Site |
|-----|-------------------|----------------------|------|
| `GetSnippets` | `false` | **No** | `snip-sync/src/lib.rs:1241` |
| `Sync` | `true` | **Yes** | `snip-sync/src/lib.rs:1558` |

The schema comment states this directly: *"Deletion tombstone. Tombstones are
returned by Sync, not GetSnippets."*
(`snip-proto/proto/sync.proto:131`.)

Deletion beats live content even when the tombstone carries an older
timestamp — there is no resurrection. See [sync.md](sync.md).

### The `encrypted` Flag

`encrypted = true` means the `command` field carries a **client-encrypted
payload** rather than a plaintext command. The server stores and relays the
payload opaquely; it has no built-in way to decrypt it (the key is derived
from the API key, which the server also receives as a bearer token — see
[encryption.md](encryption.md) for the trust boundary).

When the client encrypts a snippet it blanks the other plaintext fields:

```rust
// src/sync.rs:1408-1418
Ok(crate::proto::Snippet {
    id: snippet.id.clone(),
    description: String::new(),
    command: encrypted,
    tags: vec![],
    created_at: snippet.created_at,
    updated_at: snippet.updated_at,
    device_id: snippet.device_id.clone(),
    deleted: snippet.deleted,
    encrypted: true,
})
```

The server validates the two shapes separately
(`snip-sync/src/lib.rs:1003-1114`):

| Condition | Limit applied |
|-----------|---------------|
| `!encrypted` | `command` length ≤ `max_command_length` (default 1024) and must be non-blank |
| `encrypted` | `command` length ≤ `max_encrypted_payload_length` and must be non-blank |
| either | `description` ≤ `max_description_length` (default 1024), `tags.len()` ≤ `max_tags` (default 50), each tag ≤ `max_tag_length` |
| either | `id` non-empty and ≤ `max_id_length` (default 128); `device_id` non-empty and ≤ `max_device_id_length` (default 128) |

An encrypted snippet is therefore stored as **opaque bytes with an empty
description and no tags** — the server can merge it (by `id`,
`updated_at`, `device_id`) but cannot search or display it.

## Library Messages

### Library

```protobuf
// snip-proto/proto/sync.proto:177-182
message Library {
    string id = 1;
    string name = 2;
    int64 created_at = 3;
    int64 snippet_count = 4;
}
```

Library IDs are **scoped to the authenticated account**
(`snip-proto/proto/sync.proto:31`); an unowned library ID yields
`Status::not_found("Library not found")`, not a permission error
(`snip-sync/src/lib.rs:1115`).

### PremadeLibrary

```protobuf
// snip-proto/proto/sync.proto:194-200
message PremadeLibrary {
    string name = 1;
    string filename = 2;
    string description = 3;
    int32 snippet_count = 4;
    repeated string tags = 5;
}
```

Premade libraries are **server-to-client only** — there is no way to push a
premade library back. `GetPremadeLibraryResponse` returns the library as a
**TOML string** in `content` (`snip-proto/proto/sync.proto:207-212`), not as
a `Snippet` list; the client parses it with the same TOML helpers it uses
for local libraries.

## Paging and Incremental Sync

### Paging fields

| Field | Messages | Meaning |
|-------|----------|---------|
| `limit` | `GetSnippetsRequest`, `SyncRequest` | Maximum records to return; `0` selects the server default |
| `offset` | `GetSnippetsRequest`, `SyncRequest` | Records to skip |
| `has_more` | `SnippetList`, `SyncResponse`, `ListLibrariesResponse`, `ListPremadeLibrariesResponse` | More pages remain |
| `total_count` | `SnippetList`, `SyncResponse`, `ListLibrariesResponse`, `ListPremadeLibrariesResponse`, `SearchPremadeLibrariesResponse` | Total matching records |

Server defaults and clamps:

| RPC | `limit = 0` default | Clamp | Site |
|-----|---------------------|-------|------|
| `GetSnippets` | 100 | `clamp(1, MAX_REQUEST_LIMIT)` | `snip-sync/src/lib.rs:1299-1303` |
| `Sync` | 1000 | `clamp(1, MAX_REQUEST_LIMIT)` | `snip-sync/src/lib.rs:1734-1738` |

`MAX_REQUEST_LIMIT = 1000` (`snip-sync/src/lib.rs:143`).

`has_more` is computed as `offset + page_len < total` **OR** the page was
byte-truncated (`snip-sync/src/lib.rs:1317`, `:1794`) — a page that had
rows dropped for size still reports `has_more`, so the client does not stop
early and lose data.

### `since`, `last_sync_timestamp`, and `last_sync_sequence`

Three different fields carry the incremental-sync watermark, and they are
**not** interchangeable:

| Field | Message | Used for |
|-------|---------|----------|
| `since` | `GetSnippetsRequest` (`:49`) | The download filter of the read-only `GetSnippets` RPC |
| `last_sync_timestamp` | `SyncRequest` (`:81`) | The timestamp download filter **and** the watermark the client stores after a completed `Sync` |
| `last_sync_sequence` | `SyncRequest` (`:96`) | The write-sequence download filter; zero means "no sequence cursor" |

**The download filter is inclusive (`>=`), not exclusive (`>`).** The server
SQL is:

```sql
-- snip-sync/src/db.rs:fetch_snippets
WHERE user_id = ?
  AND library_id = ?
  AND visible_at >= ?      -- the timestamp cursor
  AND (? OR deleted = 0)
```

or, on the sequence path:

```sql
WHERE user_id = ?
  AND library_id = ?
  AND sequence >= ?        -- the write-sequence cursor
  AND (? OR deleted = 0)
```

The predicate is chosen by the request: a **non-zero `last_sync_sequence`
selects the sequence form**, anything else falls back to the timestamp form.
There is no separate negotiation round trip — the cursor in the request *is*
the negotiation. `snip-sync/src/db.rs:DeltaCursor` holds the two forms and
`count_snippets`/`fetch_snippets` bind the matching predicate.

The filter is on `visible_at`, the **server-assigned** cursor position of a
row, not on the client-chosen `updated_at`: a row pushed with an
`updated_at` below the library maximum (clock skew on one device) would
otherwise be stored below the watermark and never delivered again.
`visible_at` is clamped to the library watermark on every write, so it is
monotone by construction; `updated_at` keeps the client's logical
modification time and is what the server's last-write-wins rule and the
client's merge order compare.

The filter is inclusive (`>=`), not exclusive (`>`): timestamps have **second
granularity** and the watermark returned to the client is `MAX(visible_at)`.
With `>`, a row written in the same second as the previous sync's watermark
would be skipped by every future incremental sync. Re-delivering boundary
rows is safe because merges are idempotent by snippet identity.

> **Resolved.** The schema comment at `snip-proto/proto/sync.proto`
> said *"Results are filtered to records with updated_at strictly greater than
> since"* — that was **wrong**. The behaviour is `>=`. The `.proto` comments
> have now been corrected to state `>=` (and to explain the second-granularity
> reason), and the `SyncRequest.local_snippets` comment was corrected to say
> that every local record is merged rather than only those newer than
> `last_sync_timestamp`. The **generated** stub was regenerated and now
> carries the same wording.

**`last_sync_timestamp` does not gate the upload.** It selects the page of
*returned* records; every record in `SyncRequest.local_snippets` is merged
regardless of the watermark, using that record's own `updated_at` for
conflict resolution (`snip-sync/src/lib.rs:1639-1724`,
`snip-sync/src/db.rs:1031-1045`).

> The `.proto` schema comment is **correct**: *"Every local record is considered
> for insertion or conflict resolution; `last_sync_timestamp` only selects the
> page of server rows returned in the response."*
> (`snip-proto/proto/sync.proto:74-76`). The older wording — *"Only records
> newer than last_sync_timestamp are considered for insertion or conflict
> resolution"* — is gone from the generated stub as well.

### The watermark does not advance while paginating

When `has_more` is true the server returns the **incoming**
`last_sync_timestamp` as `server_timestamp`, not a fresh watermark:

```rust
// snip-sync/src/lib.rs:1596-1609 (shape)
let timestamp = if has_more {
    // Don't advance timestamp when paginating — client needs to fetch remaining pages
    req.last_sync_timestamp
} else {
    self.db.get_latest_timestamp(&user_id, &library_id).await ...
};
```

`get_latest_timestamp` is `MAX(visible_at)` over the library
(`snip-sync/src/db.rs:1087-1092`). Advancing the watermark while records
remain would silently skip them on the next incremental sync.

## Authentication

Every request message except `RegisterRequest` carries an `api_key` field. On
the three sync-path messages it is explicitly deprecated in the schema:

> *"Deprecated compatibility field. New clients should send the API key in
> the authorization metadata as `Bearer <api-key>`."*
> (`snip-proto/proto/sync.proto:45-46` — `GetSnippetsRequest`;
> `snip-proto/proto/sync.proto:59` and `:74` carry the shorter *"Deprecated
> compatibility field. Prefer authorization metadata."* wording)

The remaining request messages (`CreateLibraryRequest`, `ListLibrariesRequest`,
`DeleteLibraryRequest`, and the three premade-library requests) keep a bare
`api_key` field with no schema comment.

The server accepts the key from the authorization metadata first and falls
back to the message field on every authenticated RPC — e.g.
`snip-sync/src/lib.rs:1250` for `GetSnippets`, `:1360` for `PushSnippets`,
`:1564` for `Sync`.

`RegisterResponse.api_key` (`snip-proto/proto/sync.proto:139`) is the **one
exception** — that is where the key is *issued*.

## Message and Size Limits

| Limit | Value | Where |
|-------|-------|-------|
| gRPC max message size (server) | 4 MiB | `snip-sync/src/lib.rs:139` — `DEFAULT_GRPC_MAX_MESSAGE_SIZE` |
| Client request ceiling | 3.5 MiB (`3_584 * 1024`) | `src/sync.rs:55` — `DEFAULT_CLIENT_REQUEST_CEILING` |
| Max records per page | 1000 | `snip-sync/src/lib.rs:143` — `MAX_REQUEST_LIMIT` |
| Max command length (plaintext) | 1024 | `snip-sync/src/lib.rs:107` |
| Max description length | 1024 | `snip-sync/src/lib.rs:115` |
| Max tags | 50 | `snip-sync/src/lib.rs:116` |
| Max tag length | 100 | `snip-sync/src/lib.rs:117` |
| Max snippets per request | 10 000 | `snip-sync/src/lib.rs:121` — `DEFAULT_MAX_SYNC_SNIPPETS` (checked at `:1574` and `:1574`) |
| Max snippet ID length | 128 | `snip-sync/src/lib.rs:118` |
| Max device ID length | 128 | `snip-sync/src/lib.rs:119` |
| Max API key length | 512 | `snip-sync/src/lib.rs:120` |

The client ceiling is deliberately **below** the server's 4 MiB limit. The
client measures its request with Prost's `encoded_len()` — not a character
count — so the encoded size is what it bounds
(`src/sync.rs:1667-1683`).

## Code Generation

**`protoc` is needed only for an explicit, manual regen.** The generated file
is checked in and the crate has no `build.rs`:

```
snip-proto/
├── Cargo.toml
├── README.md
├── proto/
│   └── sync.proto
└── src/
    ├── lib.rs
    └── snip_proto.rs      ← checked in
```

The workflow:

1. Edit `snip-proto/proto/sync.proto`.
2. Run `protoc` manually with the tonic/prost plugins to regenerate
   `snip-proto/src/snip_proto.rs`.
3. Commit **both** files.

**`snip-proto/src/snip_proto.rs` must never be hand-edited.** It is
generated output; an edit there is lost on the next regen and will not match
the schema.

### Known drift between the proto and the generated stubs

The stub was **newer than the schema** for two comments: the generated file
was regenerated in commit `9d35dc1` ("Fix reported repository bugs"), but the
matching `.proto` comments were not updated at the time. The `.proto`
comments were corrected afterwards, and the stub was regenerated when the
write-sequence cursor was added. Both sides now carry the same wording.

| Topic | `snip-proto/proto/sync.proto` | `snip-proto/src/snip_proto.rs` | Reality |
|-------|--------------------|---------------------|---------|
| `since` filter | *"…the records the server delivers at or after the cursor `since` (>=)"* | the same wording | **`>=` on the server-assigned cursor** — `snip-sync/src/db.rs:fetch_snippets` |
| `last_sync_timestamp` | *"Every local record is considered for insertion or conflict resolution; `last_sync_timestamp` only selects the page of server rows returned."* | the same wording | Both correct |

Doc comments do not affect the wire format, so the drift was harmless to
compatibility — but it was a trap for anyone reading the schema as the
specification. The `.proto` file is the schema and the **implementation** is
the behavioural truth. Regenerate the stub whenever the `.proto` comments
change; a `protoc` + `tonic-prost-build` run reproduces the checked-in file
byte for byte.

## Publishing

The publish order is fixed, because each crate depends on the previous one:

```
snip-format  →  snip-proto  →  snip-sync  →  snip-it
```

| Crate | Version | Path dependency |
|-------|---------|-----------------|
| `snip-format` | 0.1.0 | — |
| `snip-proto` | 0.1.4 | — |
| `snip-sync` | 0.2.1 | `snip-proto = { version = "0.1.4", path = "../snip-proto" }` (`snip-sync/Cargo.toml:58`) |
| `snip-it` | 1.5.0 | `snip-proto = { version = "0.1.4", path = "snip-proto" }` (`Cargo.toml:151`) |

**A proto change requires bumping `snip-proto`'s version in both
dependents.** `snip-sync/Cargo.toml:58` and `Cargo.toml:151` both pin
`version = "0.1.4"`; after a proto change both must be updated to the new
version, or `crates.io` will resolve the old published `snip-proto`.

Publishing is manual and local — there is no CI token or workflow that
publishes. See `RELEASING.md` and `CONTRIBUTING.md`.

## Key Files

| File | Role |
|------|------|
| `snip-proto/proto/sync.proto` | The schema — service, 11 RPCs, all messages |
| `snip-proto/src/snip_proto.rs` | The checked-in generated stubs — **never hand-edit** |
| `snip-proto/src/lib.rs` | `include!` + flat re-export |
| `snip-proto/Cargo.toml` | Crate manifest; **no** `build.rs`, no `protoc` in the build |
| `src/lib.rs:43` | `pub(crate) use snip_proto as proto;` — the client's alias |
| `src/sync.rs` | The client: 9 RPCs, the retry macro, the byte ceiling |
| `src/sync_commands.rs:462-474` | `From<&Snippet> for ProtoSnippet` — what reaches the wire |
| `snip-sync/src/lib.rs` | The server: all 11 RPCs, validation, paging |
| `snip-sync/src/db.rs:121-139` | The `>=` download filter |

## Invariants

- **`snip_proto.rs` is generated output.** Never edit it by hand; regenerate
  with `protoc`.
- **A proto change bumps `snip-proto`'s version in both dependents** before
  publishing.
- **The publish order is `snip-proto` → `snip-sync` → `snip-it`.**
- **`output` is not on the wire.** It is local-only, and `folders` and
  `favorite` are too.
- **`deleted` tombstones are returned by `Sync`, never by `GetSnippets`.**
- **The download filter is `visible_at >= since`.** The watermark is
  inclusive by design (second-granularity timestamps). `visible_at` is the
  server-assigned cursor position; `updated_at` stays the client's logical
  modification time.
- **A non-zero `last_sync_sequence` selects the sequence filter**
  (`sequence >= ?`); a non-zero `last_sync_timestamp` selects the timestamp
  filter; **a request that carries neither cursor is the bootstrap** and is
  served by the timestamp filter with no lower bound, so it delivers the
  complete library. The server returns `server_sequence` in exactly two
  cases — the request carried a sequence cursor, or the request carried no
  cursor at all (the bootstrap) — and answers zero for a timestamp-only
  request, because a delta does not deliver the library's whole history and
  its watermark is therefore not adoptable by that client. A client that
  never sends a sequence cursor never receives a value it cannot
  interpret.
- **`last_sync_timestamp` does not gate uploads.** It selects the returned
  page; merges use each record's own `updated_at`.
- **The watermark does not advance while `has_more` is true.**
- **The client's 3.5 MiB ceiling is below the server's 4 MiB limit**, and is
  measured with Prost's `encoded_len()`.
- **Field numbers are permanent.** Never renumber or reuse a field number —
  it is a wire-format break.

## Gotchas

- **`GetSnippets` and `DeleteLibrary` are implemented but unused by the
  client.** A change to their semantics affects the server and any other
  client, not `snp-it`.
- **`GetSnippetsRequest.since` and `SyncRequest.last_sync_timestamp` are
  different fields** with different meanings. Do not substitute one for the
  other.
- **The `since` filter is `>=` and runs on `visible_at`.** A client that assumes `>` will
  double-deliver boundary rows (harmless — merges are idempotent) and one
  that assumes `>=` on a `>` server would skip rows.
- **The schema's comments are not authoritative** for the two items listed
  under [Known drift](#known-drift-between-the-proto-and-the-generated-stubs).
  The implementation is.
- **`api_key` in a request message is deprecated on the three sync-path
  messages** (`GetSnippetsRequest`, `PushSnippetsRequest`, `SyncRequest`). New
  clients must use the `Bearer <api-key>` authorization metadata; the server
  accepts the message field only as a fallback. See
  [Authentication](#authentication).
- **`has_more` can be true even when the row count fits the page**, because
  the page was byte-truncated. Never stop paginating on the row count alone.
- **Encrypted snippets carry no `description` and no `tags`.** A consumer
  that assumes those fields are populated will show an empty row.
- **`total_count` counts *matching* rows, including tombstones** for `Sync`
  and excluding them for `GetSnippets`.
- **The `encrypted` flag is not set by the generic conversion.**
  `From<&Snippet> for ProtoSnippet` always sets `encrypted: false`
  (`src/sync_commands.rs:462`); the encrypted form is built explicitly in
  `src/sync.rs:1566-1576`.
