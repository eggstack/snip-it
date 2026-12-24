# snp backup

[← Back to Overview](../overview.md) · [Command index](mod.md) · [backup_archive.md](backup_archive.md) · [restore_cmd.md](restore_cmd.md)

`snp backup` captures a **point-in-time snapshot** of the local configuration directory into a self-contained backup directory. It is the write-side half of the backup/restore pair: `snp restore` consumes what this command produces.

The command is **read-only with respect to snippet data** — it never modifies a library, the index, or the usage index — but it does **create files** (the backup directory) and it **takes the local-data lock** for the duration of the capture. It does **not** create a transaction journal: a backup is not a mutation of library state, so no rollback is required if the process dies mid-capture (the staging directory is discarded instead).

It does **not** cover: encrypted keychain material, the `snip-sync` server, remote sync state, or the auto-sync pending marker.

## CLI arguments

`snp backup` and `snp data backup` share one argument struct (`src/commands/backup_cmd.rs:21-36`):

```rust
pub struct BackupArgs {
    /// Output directory (default: ~/.config/snp/backups/{timestamp}/)
    #[arg(short, long)]
    pub output: Option<PathBuf>,
    /// Include usage metadata in backup
    #[arg(long)]
    pub include_usage: bool,

    /// Include sync.toml in backup (API key redacted)
    #[arg(long)]
    pub include_sync_state: bool,
    /// Output as JSON
    #[arg(long)]
    pub json: bool,
}
```

| Flag | Type | Default | Effect |
|---|---|---|---|
| `-o`, `--output <PATH>` | `Option<PathBuf>` | `None` | Destination backup directory. When `None`, the command writes to `<config>/backups/<YYYYMMDD_HHMMSS>/` (`src/commands/backup_cmd.rs:55-59`). |
| `--include-usage` | flag | off | Also snapshot `usage.toml` (usage/frequency metadata) into the backup. |
| `--include-sync-state` | flag | off | Also snapshot `sync.toml`. The API key is **redacted before hashing and writing** (`src/commands/backup_cmd.rs:208-211`, `backup_archive.rs:379-395`). |
| `--json` | flag | off | Emit a machine-readable JSON summary on **stdout**. The human summary always goes to **stderr**. |

The `data` spelling is an alias, not a separate command: `DataCommands::Backup(BackupArgs)` in `src/main.rs:297` dispatches to the same `handle_backup` (`src/main.rs:451-459`, `src/main.rs:895-897`).

## Control flow

`run()` (`src/commands/backup_cmd.rs:39-261`) executes in this order:

1. **Config directory must exist.** A missing config directory is a hard error (`src/commands/backup_cmd.rs:45-51`) — backup does not create the config tree.
2. **Canonicalize the config directory** (`:52-54`). This becomes the containment root for every source file.
3. **Compute the timestamp and destination** (`:55-59`): `time::OffsetDateTime::now_utc().format("[year][month][day]_[hour][minute][second]")`.
4. **Build the staging directory** (`:64-71`): `final_backup_dir.with_extension("<existing-extension>.staging.<uuid>")`. Because `with_extension` *replaces* the last extension, `…/20260101_120000` becomes `…/20260101_120000.staging.<uuid>`, while `…/backup.tar.gz` becomes `…/backup.tar.staging.<uuid>`. The final directory only appears via an atomic rename at the end.
5. **Acquire the local-data lock** (`:72-73`):

   ```rust
   let state_dir = crate::local_data::transaction_dir();
   let _local_lock = crate::local_data::acquire_local_data_lock(&state_dir)?;
   ```

   The lock is taken for the whole capture so the snapshot is either the complete before-state or the complete after-state, never a mix. `acquire_local_data_lock` takes the **`.transaction` directory** (not the config root), so the lock file is `<config>/.transaction/local-data.lock` (`src/local_data.rs:131-135`).
6. **Read the library generation** before capture (`:78`) and again after (`:135`). `read_library_generation` parses `libraries.toml` and returns `config.generation`, or `0` when the index does not exist (`backup_archive.rs:240-255`). **If the generation changed, the command aborts** with "Library generation changed during snapshot" (`src/commands/backup_cmd.rs:136-144`) — this is the second consistency barrier behind the lock.
7. **Collect the snapshot set** into memory:
   - every `*.toml` in `<config>/libraries/` that does not start with `.` (`:82-97`);
   - `<config>/libraries.toml` if present (`:98-103`);
   - `<config>/usage.toml` only when `--include-usage` (`:104-110`);
   - `<config>/sync.toml` only when `--include-sync-state` (`:111-124`).
8. **Validate every collected file**: canonical containment under the config root (`:102`, `:109`, `:116`, `:124` — `backup_archive.rs:258-281`), symlink/non-regular-file rejection (`backup_archive.rs:193-216`), and TOML well-formedness for library files (`src/commands/backup_cmd.rs:145-151`) and for the index (`src/commands/backup_cmd.rs:152-156`) (`backup_archive.rs:284-292`).
9. **Build the manifest entries** (`:145-223`) and sort the file list by path (`:224`) so the manifest is deterministic.
10. **Write atomically and durably** (`backup_archive.rs:296`): `atomic_write_backup` writes every file plus `manifest.toml` into the staging directory and then renames staging → final (`backup_archive.rs:296-354`). Every body goes through the sanctioned atomic/durable path (`atomic_replace` with `DurableUserData`: file fsync + parent-dir fsync), the staging directory is fsynced before the publish, and the final parent directory is fsynced after the rename — so a power loss cannot leave a backup whose bodies are truncated or whose directory entry never landed. On any error the staging directory is removed (`backup_archive.rs:339-341`), so a failed backup never leaves a half-written final directory.
11. **Emit the report** (`:230-261`).

### What is included and excluded by default

| Path | Included by default | Flag to include |
|---|---|---|
| `<config>/libraries/*.toml` | yes | — |
| `<config>/libraries.toml` (index) | yes | — |
| `<config>/usage.toml` | no | `--include-usage` |
| `<config>/sync.toml` | no | `--include-sync-state` (API key redacted) |
| Keychain / OS credential store | never | — |
| `<config>/.transaction/` (journals, locks, artifacts) | never | — |
| Auto-sync pending marker | never | — |

### Secret redaction

When `--include-sync-state` is used, `redact_sync_config` (`backup_archive.rs:379-395`) rewrites the file **line by line** before it is hashed or written. Any line whose trimmed, lowercased form contains `api_key`, `apikey`, or `api-key` **and** contains an `=` is replaced with `<prefix> = "<redacted>"`. Every other line is copied verbatim.

The redaction is **line-based, not schema-based**: a key stored in a nested table is still redacted (the prefix is everything before the `=`), but a secret under a name that does not contain one of the three tokens is copied as-is. The redacted text is what the manifest's `sha256` covers, so restore verifies the redacted bytes — the original key is never written to disk.

## Manifest format

The manifest is written to `<backup>/manifest.toml` and is the authoritative description of the snapshot.

```rust
pub struct BackupManifest {
    pub schema: u32,
    pub created_at_unix_ms: i64,
    pub snip_it_version: String,
    pub layout: String,
    pub files: Vec<BackupManifestEntry>,
}

pub struct BackupManifestEntry {
    pub path: String,
    pub kind: BackupEntryKind,
    pub size: u64,
    pub sha256: String,
}
```

(`backup_archive.rs:339-348`.)

| Field | Meaning |
|---|---|
| `schema` | Always `1` for this layout. `restore` rejects anything else (`restore_cmd.rs:240-245`). |
| `created_at_unix_ms` | Wall-clock creation time of the snapshot. |
| `snip_it_version` | The `snp` version that produced the backup (`crate::diagnostics::version()`). |
| `layout` | Always `"directory"`. `restore` rejects anything else (`restore_cmd.rs:247-252`). |
| `files[].path` | Backup-relative path, e.g. `libraries/work.toml`. |
| `files[].kind` | `library`, `index`, `usage`, or `sync_config` (`BackupEntryKind`, `backup_archive.rs:16-21`). Unknown kinds fail deserialization. |
| `files[].size` | Exact byte length of the stored artifact. |
| `files[].sha256` | Lowercase hex SHA-256 of the stored bytes (`sha256_hex`, `backup_archive.rs:227-237`). |

### SHA-256 integrity

`sha256_hex` (`backup_archive.rs:227-237`) is a plain SHA-256 over the exact bytes that are stored. It is **not** the snippet-identity hash — snippet IDs are deterministic `legacy-<sha256 hex>` values over content plus occurrence index (see `docs/IDENTITY_CONTRACT.md`); the manifest digest is a separate, whole-file integrity digest used only by backup/restore.

## Directory layout

```
<backup>/
  manifest.toml            # authoritative manifest (schema 1, layout "directory")
  libraries/
    <name>.toml           # one file per library
  libraries.toml          # index
  usage.toml              # only with --include-usage
  sync.toml               # only with --include-sync-state (redacted)
```

Paths inside the manifest are validated against absolute paths, `..` traversal, NUL bytes, and reserved Windows device names — by `restore`'s own `validate_backup_path` (`restore_cmd.rs:614-731`). The shared `BackupRelativePath::parse` (`backup_archive.rs:50-178`) implements the same rules but is **not called** by either command — it is only `pub use`-re-exported by `backup_cmd.rs:5-7`.

### Archive destinations

The destination is always a **directory**. `--output` names the final directory; the intermediate `<dest>.staging.<uuid>` directory is created and removed by `atomic_write_backup`. There is currently **no single-file tarball/zip archive format**. The `--format` flag was removed: it had exactly one legal value (`directory`), which was already the default.

## Output and exit codes

| Mode | Stream | Content |
|---|---|---|
| `--json` | stdout | `{"backup_dir", "schema", "version", "file_count", "total_bytes"}` (`src/commands/backup_cmd.rs:224-236`). |
| default | stderr | `Backup created: <dir>`, schema, version, file count, total size, then one line per manifest entry: `<kind> (<path>): <size> bytes, sha256:<first 16 hex chars>` (`:237-253`). The digest is **truncated to 16 hex characters** in the human output; the full digest is in the manifest. |

`snp backup` returns `CliOutcome::Success` (exit `0`) on success (`src/main.rs:441-449`). Any failure surfaces as a `SnipError`, which the CLI maps to the canonical exit codes in `src/outcome.rs:53-77` — in practice `1` (`GENERAL_ERROR`) for I/O and runtime failures, `2` (`USAGE_ERROR`) for clap argument errors.

## Interaction with the transaction journal and locks

- **Transaction journal:** none. `snp backup` never calls `begin_transaction`, so it creates no journal and needs no rollback.
- **Mutation gate:** not called. The gate (`gate_mutation_on_interrupted_transactions`) protects *mutations*; backup does not mutate library state.
- **Local-data lock:** acquired for the whole capture (`src/commands/backup_cmd.rs:73-77`). This is the same lock `save_library` takes (`src/library/persistence.rs:257`), which is what makes the snapshot atomic with respect to library writes.
- **Lock hierarchy position:** the local-data lock only. No transaction lock is taken, because there is no journal to protect.

## Key Files

| Path | Role |
|---|---|
| `src/commands/backup_cmd.rs` | CLI args, snapshot collection, manifest build, report emission. |
| `src/commands/backup_archive.rs` | Manifest types, path validation, hashing, redaction, atomic write. |
| `src/commands/restore_cmd.rs` | The consumer of this manifest (validation + install). |
| `src/local_data.rs` | `acquire_local_data_lock`, `transaction_dir`. |
| `src/library/persistence.rs` | `save_library` — takes the same local-data lock. |
| `architecture/persistence.md` | Journal, lock hierarchy, durability classes. |
| `architecture/commands/restore_cmd.md` | Restore-side contract for the same manifest. |

## Invariants

- The final backup directory appears only via an atomic rename of a fully-written staging directory; a failed backup leaves no partial final directory (`backup_archive.rs:296-354`).
- **The backup is durable, not just atomic.** Bodies are fsynced through `atomic_replace` (`DurableUserData`), the staging directory is fsynced before the publish, and the final parent directory is fsynced after the rename. A plain `fs::write` body would leave a truncated file after a crash while the manifest still looked correct.
- The manifest always lists every file present in the backup, with the exact size and SHA-256 of the stored bytes.
- The snapshot is consistent: the local-data lock is held across capture, and the library generation is compared before and after (`:77`, `:135-144`).
- Symlinks and non-regular files are never backed up (`backup_archive.rs:193-216`).
- The API key is redacted before the bytes are hashed, written, or manifested.

## Gotchas

- There is **no `--format` flag** any more. The backup snapshot is always a directory layout; do not reintroduce a single-variant format flag.
- `usage.toml` and `sync.toml` are **opt-in**. A backup without those flags will restore without them.
- `sync.toml` in a backup is **redacted**; restoring it over a live `sync.toml` replaces the real API key with `<redacted>`.
- The backup includes the `libraries.toml` index, so restoring into a directory with a different index can rewrite library registration — see `restore_cmd.md` for the merge/replace semantics.
- The local-data lock has a 30 s acquisition deadline (`src/local_data.rs:156`) and a bounded ladder for empty/malformed lock records (`src/record_lock.rs:538-581`). A backup that cannot take the lock fails with an error rather than hanging.
