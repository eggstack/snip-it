# snp validate

[← Back to Overview](../overview.md) · [Command index](mod.md) · [repair_cmd.md](repair_cmd.md) · [doctor_cmd.md](doctor_cmd.md)

`snp validate` performs a **read-only health check** of the local snippet data: it parses every visible library, cross-checks the library index, checks for orphaned usage entries, and inspects file permissions. It reports what it finds as structured diagnostics and never changes snippet data.

It does **not** repair anything. It is not *strictly* read-only, though: the read paths it drives can create backup files and can migrate the legacy macOS config directory — see [Mutation vs read-only](#mutation-vs-read-only--not-strictly-read-only).

## CLI arguments

`snp validate` and `snp data validate` share one struct (`src/commands/validate_cmd.rs:21-31`):

```rust
pub struct ValidateArgs {
    /// Validate a specific library
    #[arg(short, long)]
    pub library: Option<String>,
    /// Treat warnings as errors
    #[arg(long, action = clap::ArgAction::SetTrue)]
    pub strict: bool,
    /// Output as JSON
    #[arg(long, action = clap::ArgAction::SetTrue)]
    pub json: bool,
}
```

| Flag | Type | Default | Effect |
|---|---|---|---|
| `-l`, `--library <NAME>` | `Option<String>` | `None` | Validate only this library. `None` validates all libraries. |
| `--strict` | flag | off | Elevate a designated set of warnings to errors (see [Strict mode](#strict-mode)). |
| `--json` | flag | off | Emit the `ValidationReport` as JSON on **stdout**. |

## The diagnostic model

```rust
// Shared vocabulary — src/diagnostics.rs
pub enum DiagnosticSeverity { Info, Warning, Error }
pub enum DiagnosticRepairability { Auto, Manual, Unrepairable }
pub struct DiagnosticCode(/* validated String */);

pub struct ValidationDiagnostic {
    pub code: DiagnosticCode,
    pub severity: DiagnosticSeverity,
    pub path: Option<PathBuf>,
    pub library: Option<String>,
    pub snippet_id: Option<String>,
    pub message: String,
    pub repairability: DiagnosticRepairability,
}

pub struct ValidationReport {
    pub schema_version: String,
    pub tool_version: String,
    pub strict_mode: bool,
    pub dry_run: bool,
    pub total_libraries: usize,
    pub total_snippets: usize,
    pub diagnostics: Vec<ValidationDiagnostic>,
}
```

`schema_version` is `"1.0.0"`, `dry_run` is always `true`, and `tool_version`
comes from `crate::diagnostics::version()`. Severity, code, and repairability
are the shared M003 vocabulary in `src/diagnostics.rs`. `validate` still owns
`ValidationDiagnostic` / `ValidationReport` (its report envelope); `doctor` /
`import` keep `CompatibilityDiagnostic` / `DoctorReport`. Classification and
library enumeration share `LibraryManager::scan_libraries()` → `LibraryScan`
(see [Shared classifiers](#shared-classifiers)).

## Check categories

### a–g. Per-library checks (`validate_library`, `validate_cmd.rs:120-348`)

| Code | Severity | Repairability | Condition |
|---|---|---|---|
| `E-FILE-READ` | Error | Manual | The library file could not be read (`src/commands/validate_cmd.rs:134-143`). |
| `I-FILE-EMPTY` | Info | Auto | The library file is empty — no snippets (`src/commands/validate_cmd.rs:149-158`). |
| `E-TOML-PARSE` | Error | Manual | The raw file is not valid TOML (`src/commands/validate_cmd.rs:165-174`). |
| `E-DUP-ID` | Error | Manual | The same snippet ID appears more than once (`src/commands/validate_cmd.rs:190-199`). |
| `W-ID-EMPTY` | Warning | Manual | A snippet has an empty ID — `load_library` assigns IDs on read (`src/commands/validate_cmd.rs:206-218`). |
| `E-CMD-EMPTY` | Error | Manual | A snippet has an empty command (`src/commands/validate_cmd.rs:224-236`). |
| `W-DESC-EMPTY` | Warning (Error in strict) | Manual | A snippet has an empty description (`src/commands/validate_cmd.rs:244-260`). |
| `W-SAME-ID-DIVERGENT` | Warning | Manual | The same ID appears multiple times with **divergent** description/command (`src/commands/validate_cmd.rs:282-294`). |
| `W-DUP-CHECK-SKIPPED` | Warning | Manual | The raw re-parse failed, so the divergence check was skipped (`src/commands/validate_cmd.rs:299-308`). |
| `W-EXACT-DUP` | Warning | Manual | Two entries share both description and command (`src/commands/validate_cmd.rs:315-328`). |
| `W-CORRUPT-BAK` | Warning | Manual | A `<library>.toml.corrupt.bak` file exists, indicating a previous parse failure (`src/commands/validate_cmd.rs:334-346`). |

### h–j. Index cross-references (`validate_index`, `validate_cmd.rs:356-433`)

| Code | Severity | Repairability | Condition |
|---|---|---|---|
| `E-INDEX-MISSING-FILE` | Error | Manual | A library is registered in the index but its file does not exist (`src/commands/validate_cmd.rs:360-372`). |
| `W-ORPHAN-FILE` | Warning | Auto | A file exists in `libraries/` but is not registered in the index (`src/commands/validate_cmd.rs:380-392`). |
| `E-PRIMARY-MISSING` | Error | Manual | The primary library's file does not exist (`src/commands/validate_cmd.rs:397-409`). |
| `W-NO-PRIMARY` | Warning | Manual | Libraries exist but no primary is set (`src/commands/validate_cmd.rs:419-428`). |

### k. Orphaned usage entries (`validate_usage`, `validate_cmd.rs:440-493`)

| Code | Severity | Repairability | Condition |
|---|---|---|---|
| `W-LIB-UNREADABLE` | Warning | Manual | A library could not be read, so it was excluded from the orphan computation (`src/commands/validate_cmd.rs:457-469`). |
| `W-USAGE-ORPHAN` | Warning | Auto | A usage entry references a snippet ID that exists in no library (`src/commands/validate_cmd.rs:480-491`). |

### l. File permissions (`validate_permissions`, `validate_cmd.rs:496-535`)

Unix only. Checks `snippets.toml`, `libraries.toml`, `sync.toml`, and `usage.toml` in the config directory.

| Code | Severity | Repairability | Condition |
|---|---|---|---|
| `W-INSECURE-PERMS` | Warning | Manual | The file's mode has any group- or world-accessible bit (`mode & 0o077 != 0`); recommended mode is `0600` (`src/commands/validate_cmd.rs:516-529`). |

## Strict mode

`--strict` has two distinct effects.

### 1. Global warning elevation

After all checks run, the following warning codes are rewritten to `DiagnosticSeverity::Error`:

```rust
const STRICT_CODES: &[&str] = &[
    "W-ID-EMPTY",
    "W-DESC-EMPTY",
    "W-SAME-ID-DIVERGENT",
    "W-EXACT-DUP",
];
```

### 2. Per-check severity selection

`W-DESC-EMPTY` is emitted as `Error` directly when `strict` is true, and as `Warning` otherwise (`src/commands/validate_cmd.rs:238-243`). The elevation pass then catches it regardless.

Strict mode therefore changes the **exit code**: warnings in the elevated set turn a passing run into a failing one.

## Shared classifiers

`validate` deliberately does **not** re-implement index or usage semantics. It consumes the same shared views that `repair`, `doctor`, and `status` use:

| Shared input | Used by | Where |
|---|---|---|
| `LibraryManager::scan_libraries()` → `LibraryScan` (sources ∪ missing ∪ orphans ∪ primary) | `validate`, `repair` | `validate_cmd.rs` (full scan); `repair_cmd.rs` (full scan) |
| `LibraryManager::inspect_library_index()` → `LibraryIndexInspection` (subset: missing/orphan/primary) | `doctor`, `status` | `doctor_cmd.rs` (primary only); status snapshot |
| `crate::library::find_orphaned_ids(active_ids, usage_ids)` | `validate`, `repair` | `src/commands/validate_cmd.rs:479`, `src/commands/repair_cmd.rs:504` |
| `LibraryManager::resolve_readonly_sources(...)` | `validate` | `validate_cmd.rs:639-646`, `src/commands/validate_cmd.rs:639-646` |

Rendering into `ValidationDiagnostic` stays local to `validate`, which preserves its pass/fail-plus-warnings semantics without dragging in the doctor/import diagnostic families.

## Mutation vs read-only — not strictly read-only

`run()` (`validate_cmd.rs:631-694`) carries this doc comment:

> Read-only: uses `LibraryManager::new` plus the canonical read-only resolver. Never migrates legacy state and never creates files.

The second sentence is **aspirational, not actual** — `LibraryManager::new()`
(`src/commands/validate_cmd.rs:632`) runs the macOS config-directory migration
(`src/library/manager.rs:44` → `src/utils/config.rs:165-204`) and creates
`libraries.toml.corrupt` when the index fails to parse
(`src/library/manager.rs:61-76`). See the side-effect table below.

Concretely, for snippet data:

- Library discovery goes through `LibraryManager::resolve_readonly_sources(...)` (`src/commands/validate_cmd.rs:639-646`), **not** `resolve_selector`. The mutating resolver runs `ensure_library_mode()`, which can migrate and rewrite metadata — using it here would reintroduce recovery side effects into a read-only command.
- The index cross-check uses `LibraryManager::scan_libraries()`, a read-only
  scan that includes index sources and on-disk orphan files.
- `UsageIndex::load()` is a read.
- The report declares `dry_run: true` unconditionally (`src/commands/validate_cmd.rs:63`).
- The command **never** calls `gate_mutation_on_interrupted_transactions()` and never takes the local-data or transaction lock — it does not mutate, so it needs neither.

The one nuance: `validate_usage` calls `crate::library::load_library(&source.path)` (`src/commands/validate_cmd.rs:450`), and `load_library` assigns deterministic IDs to snippets that lack them. `validate_library` therefore reads through the raw file (`std::fs::read_to_string`) for its own structural checks (`validate_cmd.rs:131`) precisely so it can observe pre-normalization state without writing anything back. The `W-ID-EMPTY` message states this explicitly ("load_library assigns IDs on read").

### Side effects of a read-only `validate`

| Side effect | Trigger | Site |
|-------------|---------|------|
| `libraries.toml.corrupt` | `libraries.toml` exists but does not parse — the file is copied to a backup and the constructor returns an error | `src/library/manager.rs:61` (reached via `LibraryManager::new()`, `src/commands/validate_cmd.rs:632`) |
| `<library>.toml.corrupt.bak` | A library file fails to parse — `load_library` copies it to `<name>.toml.corrupt.bak` before returning the parse error | `src/library/persistence.rs:215-216` (reached via `load_library`, `src/commands/validate_cmd.rs:450`) |
| Config-directory migration | The legacy macOS config directory is moved into the XDG location | `src/library/manager.rs:44` → `src/utils/config.rs:165-204` |

All three are **best-effort diagnostics / one-time migration**: no snippet data
is modified, and the original files are left in place.

## Output and exit codes

| Mode | Stream | Content |
|---|---|---|
| `--json` | stdout | the serialized `ValidationReport` (type at `src/commands/validate_cmd.rs:47`, serialized at `:679-683`) |
| default | stderr | header (version, strict mode, library/snippet counts), then Errors / Warnings / Info sections, each line as `[CODE] library [snippet:id]: message (auto-repairable \| manual fix required \| unrepairable)` (`src/commands/validate_cmd.rs:538-587`) |

Exit outcome (`src/commands/validate_cmd.rs:688-693`):

| Condition | Outcome | Exit code |
|---|---|---|
| No `DiagnosticSeverity::Error` diagnostics | `CliOutcome::Success` | `0` |
| At least one `DiagnosticSeverity::Error` diagnostic | `CliOutcome::ValidationFailed` | `6` (`VALIDATION_FAILED`, `src/outcome.rs:62`) |

Because `--strict` elevates warnings to errors, `--strict` can turn exit `0` into exit `6`.

## Interaction with the transaction journal and locks

| Concern | Behavior |
|---|---|
| Mutation gate | **Not called.** `validate` does not mutate. |
| Local-data lock | **Not taken.** |
| Transaction lock | **Not taken.** |
| Journal | Read-only: none. |
| Side effects | Bounded and non-mutating: `libraries.toml.corrupt`, `<library>.toml.corrupt.bak`, and the macOS config migration (see [Mutation vs read-only](#mutation-vs-read-only--not-strictly-read-only)). No snippet data is written. |

## Key Files

| Path | Role |
|---|---|
| `src/commands/validate_cmd.rs` | This command: check implementations, report model, exit mapping. |
| `src/library/manager.rs` | `LibraryManager::scan_libraries` — the shared library scan. |
| `src/diagnostics.rs` | Shared `DiagnosticSeverity` / `DiagnosticCode` / `DiagnosticRepairability`. |
| `src/library/mod.rs` | `readonly_library_sources`, `find_orphaned_ids`. |
| `src/usage.rs` | `UsageIndex::load` — the usage index read. |
| `src/commands/repair_cmd.md` | The command that acts on some of these findings. |
| `architecture/library.md` | Library layout, index, primary state. |
| `architecture/persistence.md` | Durability classes and the read-only-vs-mutating resolver rule. |

## Invariants

- `snp validate` never writes, migrates, or creates files *for snippet data*. The only disk side effects are the best-effort corrupt-file backups and the macOS config migration listed above.
- Every diagnostic carries a stable `code`, a severity, a repairability class, and — where applicable — a path, library, and snippet ID.
- The index and usage classifications are shared with `repair` and `doctor`, so the commands never disagree about what "orphaned" or "no primary" means.
- The exit code is `6` if and only if the report contains at least one `Error` diagnostic.
- The report schema is versioned (`schema_version: "1.0.0"`).

## Gotchas

- `snp validate` and `snp data validate` are the same command (`src/main.rs:176`, `src/main.rs:874-876`).
- `--library` takes a library **name**, resolved by `LibraryManager::resolve_readonly_sources`. An unknown name surfaces as "Library not found" (`src/commands/validate_cmd.rs:641-646`).
- **`snp validate` is not strictly read-only.** It can create `libraries.toml.corrupt` and `<library>.toml.corrupt.bak`, and it migrates the legacy macOS config directory (via `LibraryManager::new()`). See [Mutation vs read-only](#mutation-vs-read-only--not-strictly-read-only).
- `W-CORRUPT-BAK` is reported for a **leftover** `.toml.corrupt.bak` file. It is a historical signal, not a live parse failure — the live failure would be `E-TOML-PARSE`.
- `W-LIB-UNREADABLE` means the orphan-usage check was **partially skipped**: a library that could not be read was excluded from the active-ID set. The report does not record "check skipped" as a separate flag; the diagnostic *is* the signal.
- `W-SAME-ID-DIVERGENT` and `W-DUP-CHECK-SKIPPED` are mutually exclusive: if the raw re-parse fails you get the latter instead of the former.
- `DiagnosticSeverity::Error` is what drives exit `6`; `DiagnosticRepairability::Auto` does **not** mean `snp repair --apply` will fix it — see `repair_cmd.md` for the cases where a safe-marked item still fails to apply.
- The permission check only looks at **four specific files** in the config directory. Library files under `libraries/` are not permission-checked.
