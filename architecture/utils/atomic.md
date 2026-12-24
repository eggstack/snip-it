# Atomic File Writes

[← Back to Overview](../overview.md)

`src/utils/atomic.rs` provides the repository's write primitives: a simple
atomic write (`write_private_atomic`), a durability-aware atomic replace with
target validation and permission control (`atomic_replace`), a thin
convenience wrapper (`atomic_write_bytes`), and the canonical SHA-256 file
hashing helper (`hash_file`).

The module owns the **durability classes** — the rules that decide whether a
written file is fsynced, whether the parent directory is fsynced, and
whether a symlink target is rejected. It does **not** own the mutation gate,
the transaction journal, the lock hierarchy, or the TOML fidelity rules — see
[persistence.md](../persistence.md) for those.

---

## Module Inventory

| Item | Kind | Line | Role |
|------|------|------|------|
| `Durability` | enum | `src/utils/atomic.rs:23` | The three durability classes |
| `AtomicWriteOptions` | struct | `src/utils/atomic.rs:39` | Durability + permission + symlink policy |
| `AtomicWriteOptions::for_durability` | fn | `src/utils/atomic.rs:54` | Default options for a class |
| `AtomicWriteOptions::preserve_permissions` | fn | `src/utils/atomic.rs:64` | Builder setter |
| `AtomicWriteOptions::reject_symlink` | fn | `src/utils/atomic.rs:70` | Builder setter |
| `AtomicWriteReport` | struct | `src/utils/atomic.rs:78` | What `atomic_replace` actually did |
| `write_private_atomic` | fn | `src/utils/atomic.rs:305` | Simple atomic write of a string |
| `atomic_replace` | fn | `src/utils/atomic.rs:376` | Durability-aware atomic replace |
| `atomic_write_bytes` | fn | `src/utils/atomic.rs:468` | Convenience wrapper over `atomic_replace` |
| `CopySourcePolicy` | enum | `src/utils/atomic.rs` | Source admission: contained or regular-file-only |
| `CopyOptions` | struct | `src/utils/atomic.rs` | Source policy + durability for copies |
| `read_copy_source` | fn | `src/utils/atomic.rs` | Admit and read a copy source (symlink/non-regular refused) |
| `copy_file` | fn | `src/utils/atomic.rs` | Admit source then land via `atomic_replace` |
| `forensic_copy_aside` | fn | `src/utils/atomic.rs` | Best-effort corrupt-file sibling copy |
| `hex_encode` | fn | `src/utils/atomic.rs` | Lowercase hex digest encoding |
| `hash_file` | fn | `src/utils/atomic.rs` | Canonical SHA-256 hex digest of a file |

---

## Durability Classes

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Durability {
    DurableUserData,
    SensitiveConfig,
    RecoverableMetadata,
}
```
— `src/utils/atomic.rs:21-35`

`Durability` is `#[non_exhaustive]`, so a `match` over it must have a
wildcard arm — adding a class later is not a breaking change for downstream
code.

### Class matrix

| Class | File `sync_all` | Parent-dir fsync | Temp-file mode (Unix) | Symlink reject | Dir-fsync failure |
|-------|-----------------|------------------|-----------------------|----------------|-------------------|
| `DurableUserData` | **Yes** (`src/utils/atomic.rs:425-431`) | **Yes**, fail-closed (`:248-255`) | `0o600` (`:407-411`) | No | **Error** |
| `SensitiveConfig` | **Yes** (`src/utils/atomic.rs:425-431`) | **Yes**, fail-closed (`:248-255`) | `0o600` (`:407-411`) | **Yes** (`:55`) | **Error** |
| `RecoverableMetadata` | No | Best-effort, warn (`:258-266`) | `0o600` (`:407-411`) | No | Warning only |

> **Correction — permissions are `0o600` for every class.** The enum-level
> doc comment (`src/utils/atomic.rs:17-20`) states that every variant applies
> `mode(0o600)` to the temp file unconditionally, and the implementation sets
> it that way (`src/utils/atomic.rs:407-411`); the renamed target inherits
> that inode's mode. The per-variant doc comment on `RecoverableMetadata`
> (`src/utils/atomic.rs:32-33`) mentions only fsync and cleanup expectations,
> not permissions. The three classes genuinely differ only in fsync behavior
> (and `SensitiveConfig` in symlink rejection) — **not** in file mode.
>
> The one way to get a non-`0o600` target is `preserve_permissions(true)`,
> which snapshots the pre-existing mode and restores it after the rename
> (`src/utils/atomic.rs:54-61`, `:54-61`). `for_durability` defaults it to
> `false` (`src/utils/atomic.rs:58`).

### What "fail-closed" means

`sync_parent_dir` (`src/utils/atomic.rs:216-267`) branches on the class:

```rust
if matches!(
    durability,
    Durability::DurableUserData | Durability::SensitiveConfig
) {
    match parent_dir_sync_durable(parent) {
        Ok(()) => return Ok(Some(true)),
        Err(e) if allow_dir_fsync_failure() => { /* warn, Ok(Some(false)) */ }
        Err(e) => return Err(SnipError::io_error("fsync parent directory after atomic write", parent, e)),
    }
}
```
— `src/utils/atomic.rs:221-255`

For the two durable classes a parent-directory fsync failure is an **error**:
the caller is told the write did not achieve its durability contract. The
rename has already happened at that point, so the file content is written —
the error means "this may not survive power loss", not "the write was
rolled back".

`parent_dir_sync_durable` is Unix-only (`src/utils/atomic.rs:162-180`); on
other platforms it returns
`Err(std::io::Error::other("dir fsync unsupported on this platform"))`.

> **Consequence on non-Unix platforms.** Because the durable branch maps that
> `Err` straight to `SnipError::io_error` — and `allow_dir_fsync_failure()` is
> `false` in production builds (`src/utils/atomic.rs:205-214`) — **every**
> `atomic_replace` with `DurableUserData` or `SensitiveConfig` returns an error
> on Windows, after the rename at `src/utils/atomic.rs:434-435` has already
> replaced the target. `write_private_atomic` is unaffected because its
> `sync_parent_dir` call is compiled out entirely (`src/utils/atomic.rs:216-267`).
> Treat the durable classes as Unix-only in practice until this is reconciled.

### The test-only fsync seam

`allow_dir_fsync_failure` (`src/utils/atomic.rs:206-208`) is the only place
the fail-closed behavior can be relaxed:

| Build | Behavior |
|-------|----------|
| `test-support` feature | `true` when `SNP_ALLOW_DIR_FSYNC_FAILURE=1` |
| Production (no `test-support`) | always `false` — production always fails closed |

This seam exists because some filesystems (FUSE, certain container mounts)
reject directory fsync entirely. Like the other test-only seams it must
never be enabled in a production build.

---

## `AtomicWriteOptions`

```rust
pub struct AtomicWriteOptions {
    pub durability: Durability,
    pub preserve_permissions: bool,
    pub reject_symlink: bool,
}
```
— `src/utils/atomic.rs:39-50`

| Field | Default from `for_durability` | Effect |
|-------|-------------------------------|--------|
| `durability` | the class passed in | selects fsync and dir-sync behavior |
| `preserve_permissions` | `false` (`src/utils/atomic.rs:58`) | when `true` **and** the target existed, the original mode is restored after the rename |
| `reject_symlink` | `true` **only** for `SensitiveConfig` (`src/utils/atomic.rs:55`) | when `true`, a symlink at the target path is an error rather than a replacement |

Both setters are consuming builder methods (`src/utils/atomic.rs:64-73`).

---

## `AtomicWriteReport`

```rust
pub struct AtomicWriteReport {
    pub target_existed: bool,
    pub bytes_written: u64,
    pub parent_sync_supported: Option<bool>,
}
```
— `src/utils/atomic.rs:77-86`

| Field | Meaning |
|-------|---------|
| `target_existed` | whether the target path existed before the write (`src/utils/atomic.rs:383`) |
| `bytes_written` | length of the byte slice handed to `atomic_replace` (`src/utils/atomic.rs:457-461`) |
| `parent_sync_supported` | `Some(true)` = dir fsync succeeded; `Some(false)` = failed or unsupported; `None` = not probed (`RecoverableMetadata` skips the dir sync) (`src/utils/atomic.rs:85`, `:454`) |

> **Subtlety.** `target_existed` is computed with `target.exists()`
> (`src/utils/atomic.rs:383`), which **follows** symlinks, while validation
> uses `symlink_metadata` (`src/utils/atomic.rs:103`), which does **not**. For
> a *broken* symlink the directory entry exists but `exists()` returns
> `false`, so `target_existed` reports `false` even though the link was
> replaced.

---

## `write_private_atomic`

```rust
pub fn write_private_atomic(path: &Path, content: &str, temp_prefix: &str) -> SnipResult<()>
```
— `src/utils/atomic.rs:305`

The simple path: write a string to `path` atomically, with a private temp
file. It takes **no `Durability` argument** — its behavior is fixed.

### Algorithm

1. Resolve the parent directory and `create_dir_all` it
   (`src/utils/atomic.rs:306-310`).
2. Compute the temp path in the **same directory**:
   `{temp_prefix}.{uuid}.tmp` (`src/utils/atomic.rs:312`). Same-directory
   placement is what makes the later `rename` atomic.
3. Arm the [`TempFileGuard`](tempfile_guard.md) on that path
   (`src/utils/atomic.rs:313`).
4. Create the temp file with `create_new(true)`:
   - Unix: `mode(0o600)` (`src/utils/atomic.rs:315-319`).
   - Non-Unix: no creation-time permission knob in `std`, so the file
     inherits the parent directory's ACLs (`src/utils/atomic.rs:329-339`).
5. `write_all(content.as_bytes())` (`src/utils/atomic.rs:323-324`, `:340-341`).
6. `sync_all()` — **always**, on every platform
   (`src/utils/atomic.rs:325-326`, `:342-343`).
7. `fs::rename(&tmp_path, path)` (`src/utils/atomic.rs:346`).
8. `guard.persist()` — disarm the cleanup (`src/utils/atomic.rs:347`).
9. **Unix only**: `sync_parent_dir(parent, path, Durability::SensitiveConfig)?`
   (`src/utils/atomic.rs:353-354`).

### Properties

| Property | Value |
|----------|-------|
| File fsync | Always |
| Parent-dir fsync | Unix only, with `SensitiveConfig` semantics (fail-closed) |
| Target validation | **None** — `validate_target` is not called |
| Symlink handling | The rename **replaces** the symlink; it is never followed |
| Permission preservation | Not supported — the target ends up `0o600` on Unix |
| Report | None — the function returns `SnipResult<()>` |

Because step 9 is `#[cfg(unix)]`, **`write_private_atomic` performs no
parent-directory sync on Windows**. Windows installs rely on the
user-private `%APPDATA%` directory ACLs instead of a file-level DACL
(`src/utils/atomic.rs:300-304`).

---

## `atomic_replace`

```rust
pub fn atomic_replace(
    target: &Path,
    bytes: &[u8],
    options: &AtomicWriteOptions,
) -> SnipResult<AtomicWriteReport>
```
— `src/utils/atomic.rs:376`

The full-featured path. Ten steps, in order:

| # | Step | Source |
|---|------|--------|
| 1 | Resolve the parent directory, creating it if missing | `src/utils/atomic.rs:381` |
| 2 | Record whether the target existed | `src/utils/atomic.rs:383` |
| 3 | Validate the existing target (directories, FIFOs, sockets, devices; optionally symlinks) | `src/utils/atomic.rs:384` |
| 4 | Snapshot the original permissions when `preserve_permissions` is set and the target existed | `src/utils/atomic.rs:386-399` |
| 5 | Compute the temp path `{uuid}.tmp` in the same directory and arm the guard | `src/utils/atomic.rs:400-401` |
| 6 | Create the temp file with `create_new(true)`; on Unix `mode(0o600)` | `src/utils/atomic.rs:404-417` |
| 7 | `write_all(bytes)` then `flush()` | `src/utils/atomic.rs:417-421` |
| 8 | `sync_all()` — only for `DurableUserData` and `SensitiveConfig` | `src/utils/atomic.rs:425-431` |
| 9 | `fs::rename` over the target, then `guard.persist()` | `src/utils/atomic.rs:434-436` |
| 10 | Restore the original permissions if requested (best-effort; errors ignored) | `src/utils/atomic.rs:442-457` |

Then the parent directory is synced and the report is returned
(`src/utils/atomic.rs:459-466`).

Note the ordering: **the rename happens before the permission restore and
before the parent-dir sync.** A failure in either of those last two steps
returns an error while the new content is already in place.

---

## Permissions Handling

| Stage | Unix behavior | Source |
|-------|---------------|--------|
| Temp file creation | `mode(0o600)` in `atomic_replace`; `mode(0o600)` in `write_private_atomic` | `src/utils/atomic.rs:407-411`, `:319` |
| After rename | The target inherits the temp inode's mode → `0o600` | — |
| `preserve_permissions(true)` | The pre-existing mode is snapshotted **before** the write and re-applied **after** the rename | `src/utils/atomic.rs:386-399`, `:442-457` |
| Permission restore failure | Ignored — the write is not failed | `src/utils/atomic.rs:443-446` |
| Non-Unix | No creation-time knob; the file inherits the parent directory's ACLs | `src/utils/atomic.rs:300-304`, `:331-334`, `:448-451` |

The intent of `0o600` is that newly written config and library files never
briefly exist with broader default permissions
(`src/utils/atomic.rs:297-298`).

Two tests pin this behavior:

| Test | Assertion | Source |
|------|-----------|--------|
| `test_atomic_replace_durable_user_data_syncs` | a `DurableUserData` target is `0o600` — "User data must not be group/world-readable either" | `src/utils/atomic.rs:732-748` |
| `test_atomic_replace_preserves_permissions` | with `preserve_permissions = true` and a pre-existing `0o644` file, the result is `0o644` | `src/utils/atomic.rs:751-768` |

---

## Symlink Rejection Rule

`validate_target` (`src/utils/atomic.rs:102-157`) uses `symlink_metadata`, so
it inspects the **link itself**, never the link target.

```rust
if reject_symlink && meta.file_type().is_symlink() {
    return Err(SnipError::runtime_error(
        "target path is a symlink and reject_symlink is enabled",
        Some(&path.display().to_string()),
    ));
}

// The final rename replaces the destination directory entry itself. An
// allowed symlink must therefore be replaced, never followed; this also
// permits safely replacing broken links and links to special files.
if meta.file_type().is_symlink() {
    return Ok(());
}
```
— `src/utils/atomic.rs:109-121`

| Target at `path` | `reject_symlink = false` | `reject_symlink = true` |
|------------------|--------------------------|-------------------------|
| Missing | allowed | allowed |
| Regular file | allowed | allowed |
| **Symlink** | allowed — the link is **replaced**, never followed | **error** |
| Directory | error (`src/utils/atomic.rs:125-130`) | error |
| FIFO / socket / device node | error (Unix only, `src/utils/atomic.rs:132-154`) | error |

`reject_symlink` defaults to `true` **only** for `SensitiveConfig`
(`src/utils/atomic.rs:55`) — i.e. only API-key / credential style files are
protected by default.

---

## `hash_file` and `hex_encode`

```rust
pub fn hash_file(path: &Path) -> SnipResult<String>
```
— `src/utils/atomic.rs:605`

Computes the SHA-256 hex digest of a file by streaming through a `BufReader`
with an 8 KiB buffer (`src/utils/atomic.rs:610-612`), so arbitrarily large
files never require an in-memory copy. `hex_encode`
(`src/utils/atomic.rs:584-595`) renders the digest as lowercase hex with a
single pre-allocated `String`.

`crate::transaction::hash_file` delegates here
(`src/transaction.rs:2111-2113`) so the two cannot diverge. The digest is
computed **from the live file on disk**, not from a source buffer.

---

## Call Sites

### `write_private_atomic`

| Caller | Content | Temp prefix | Source |
|--------|---------|-------------|--------|
| `write_library_file` | library file content | caller's | `src/library/persistence.rs:17` |
| `save_library_internal` | `toml::to_string_pretty` of the snippet library | library file stem, else `"snippets"` | `src/library/persistence.rs:367` |
| `save_snippets_at` | `toml::to_string_pretty` of the config | config file stem, else `"config"` | `src/commands/mod.rs:331` |
| `LibraryManager::save_config` | `toml::to_string_pretty` of `libraries.toml` | `"libraries"` | `src/library/manager.rs:918` |
| Transaction journals | journal TOML | `"txn"` | `src/transaction.rs:1048`, `:1058` |
| Sync settings | sync settings TOML | `"sync"` | `src/config/sync_settings.rs:573` |
| Import report | JSON report | `"import-report"` | `src/commands/import_cmd.rs:535` |
| Backup manifest | manifest TOML | `"manifest"` | `src/commands/backup_archive.rs:331` |
| Usage index | usage index | `"usage"` | `src/usage.rs:161` |

### `atomic_replace`

| Caller | Class | Source |
|--------|-------|--------|
| Transaction rollback — restore the original file bytes | `DurableUserData` | `src/transaction.rs:1884` |
| `snp select --output` — write the selected command | `DurableUserData` | `src/commands/select_cmd.rs:123-127` |
| Sync recovery marker — record the pending sync intent | `DurableUserData` | `src/sync_commands.rs:61-65` |
| Restore — install a staged library file | `SensitiveConfig` / `DurableUserData` (per target) | `src/commands/restore_cmd.rs:946-951` |
| Restore — install a restored non-library file | `SensitiveConfig` / `DurableUserData` (per target) | `src/commands/restore_cmd.rs:1418-1427`, `src/commands/restore_cmd.rs:1480-1489` |
| Restore — install the restored `sync.toml` | `SensitiveConfig` | `src/commands/restore_cmd.rs:1535-1537` |

### `atomic_write_bytes`

| Caller | Class | Source |
|--------|-------|--------|
| Theme config save | `SensitiveConfig` | `src/ui/theme.rs:557-561` |
| Auto-sync status file | `DurableUserData` | `src/auto_sync/status.rs:168-173` |
| Auto-sync pending marker | `DurableUserData` | `src/auto_sync/pending.rs:393-398` |

> **Gap worth noting.** `RecoverableMetadata` has **no production call sites**
> today — every production caller uses one of the two durable classes
> (`DurableUserData` or `SensitiveConfig`). The class exists for the durability
> taxonomy, not because the current writers need it.

---

## Key Files

| Path | Role |
|------|------|
| `src/utils/atomic.rs` | The write primitives, the durability classes, target validation, and file hashing |
| `src/utils/tempfile_guard.rs` | RAII cleanup for the temp file the write helpers create |
| `src/utils/mod.rs` | Declares `pub mod atomic` (`src/utils/mod.rs:11`) |
| `src/library/persistence.rs` | Library / config saves through `write_private_atomic` |
| `src/transaction.rs` | Journal writes and rollback restore; delegates `hash_file` here |
| `src/config/sync_settings.rs` | Sync settings writes |
| `architecture/persistence.md` | The mutation gate, the lock hierarchy, and the transaction state machine that surround these writes |
| `.skills/persistence-and-toml-fidelity.md` | The durability-class rules and the save-path fidelity contract |

---

## Invariants

1. **Every write goes through a same-directory temp file and a rename.**
   The temp file is never partially visible at the target path.
2. **The temp file is `0o600` on Unix for every durability class**
   (`src/utils/atomic.rs:407-411`, `:319`).
3. **`DurableUserData` and `SensitiveConfig` fail closed** when the parent
   directory cannot be fsynced (`src/utils/atomic.rs:248-255`).
4. **`RecoverableMetadata` never fsyncs the file** and only best-effort
   fsyncs the directory (`src/utils/atomic.rs:258-266`, `:425-431`).
5. **A symlink at the target is replaced, never followed**
   (`src/utils/atomic.rs:119-121`).
6. **`reject_symlink` defaults to `true` only for `SensitiveConfig`**
   (`src/utils/atomic.rs:55`).
7. **The temp file is cleaned up on every failure path** — see
   [tempfile_guard.md](tempfile_guard.md).
8. **`hash_file` hashes the live file**, not a source buffer
   (`src/utils/atomic.rs:597-623`).

---

## Gotchas

- **Do not rely on `Durability` to change the file mode.** It does not — the
  mode is always `0o600` on Unix (`src/utils/atomic.rs:407-411`). The
  `Durability` doc comments at `src/utils/atomic.rs:23-35` say otherwise and
  are stale.
- **Do not use `write_private_atomic` where target validation matters.** It
  never calls `validate_target`; use `atomic_replace` when the target must be
  checked for directories, devices, or symlinks.
- **Do not expect `write_private_atomic` to preserve permissions.** There is
  no `preserve_permissions` path; the target ends up `0o600` on Unix.
- **Do not expect a parent-directory sync from `write_private_atomic` on
  Windows.** The call is `#[cfg(unix)]` (`src/utils/atomic.rs:353-354`).
- **Do not treat an error from `atomic_replace` after the rename as a
  rollback.** The rename is step 9 of 10; the permission restore and the
  parent-dir sync come after it (`src/utils/atomic.rs:434-454`).
- **Do not enable `SNP_ALLOW_DIR_FSYNC_FAILURE` outside a
  `test-support` build.** The production implementation ignores it entirely
  (`src/utils/atomic.rs:210-214`).
- **Do not match on `Durability` without a wildcard arm.** The enum is
  `#[non_exhaustive]` (`src/utils/atomic.rs:22`).
- **Do not post-process the written TOML.** The save path writes the
  serializer output verbatim — see
  [.skills/persistence-and-toml-fidelity.md](../../.skills/persistence-and-toml-fidelity.md)
  and [persistence.md](../persistence.md).
