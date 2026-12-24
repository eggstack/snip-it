# snp doctor

[← Back to Overview](../overview.md) · [Command index](mod.md) · [doctor_report.md](doctor_report.md) · [pet_analysis.md](pet_analysis.md) · [status.md](../status.md)

`snp doctor` audits the installed snp environment and analyses snippet files. It answers two different questions:

- **Environment audit** (`--compatibility`): is this installation healthy — config directory, library directory, primary library, sync config, shells, `snp select`, `snp new` acquisition flags, the choice-variable parser, shell-init syntax, editor configuration, the Pet TOML parser, legacy paths, and the auto-sync state?
- **File analysis** (`--pet-file <PATH>` / `--library <NAME>`): what will this snippet file do when imported — unknown fields, type mismatches, malformed variables, duplicates, and the normalizations that import would apply?

`snp doctor` is **read-only**. It writes nothing to the config directory, takes no lock, and calls no mutation gate.

## CLI arguments

```rust
pub struct DoctorArgs {
    #[arg(long = "pet-file", value_name = "PATH", conflicts_with_all = ["compatibility", "library", "sync"])]
    pub pet_file: Option<PathBuf>,
    #[arg(long, conflicts_with_all = ["pet_file", "library"])]
    pub compatibility: bool,
    #[arg(long, conflicts_with_all = ["pet_file", "library"])]
    pub sync: bool,
    #[arg(long, value_enum)]
    pub check_shell: Option<super::shell_cmd::ShellIntegration>,
    #[arg(long, value_name = "NAME_OR_PATH", conflicts_with_all = ["pet_file", "compatibility", "sync"])]
    pub library: Option<String>,
    #[arg(long)]
    pub strict: bool,
    #[arg(long, value_enum, default_value = "human")]
    pub report: DiagnosticReportFormat,
}
```

(`src/commands/doctor_cmd.rs:18-48`.)

| Flag | Type | Default | Effect |
|---|---|---|---|
| `--pet-file <PATH>` | `Option<PathBuf>` | `None` | Analyse a Pet TOML snippet file. Mutually exclusive with `--compatibility`, `--library`, `--sync`. |
| `--compatibility` | flag | off | Run the environment audit. Mutually exclusive with `--pet-file` and `--library`. |
| `--sync` | flag | off | Focused sync diagnostics from the canonical status snapshot. Mutually exclusive with `--pet-file` and `--library`. |
| `--check-shell <SHELL>` | `Option<ShellIntegration>` | `None` | Validate the shell-init output for `bash`, `zsh`, or `fish`. May be combined with the other modes. |
| `--library <NAME_OR_PATH>` | `Option<String>` | `None` | Analyse an existing library. Accepts a library **name** or a literal file path. Mutually exclusive with `--pet-file`, `--compatibility`, `--sync`. |
| `--strict` | flag | off | Elevate a designated set of warnings to errors. |
| `--report <FORMAT>` | `DiagnosticReportFormat` | `human` | `human` (stderr) or `json` (stdout). |

**A mode is required.** With no mode selected the command errors with "No mode selected" and lists the options (`src/commands/doctor_cmd.rs:1229-1236`). `--check-shell` on its own counts as a mode — the mode check is `has_file_mode || compatibility || sync || check_shell.is_some()` (`src/commands/doctor_cmd.rs:1226-1227`).

### Mode selection order

`run()` (`doctor_cmd.rs:1217-1304`) picks the mode in this precedence: `--pet-file` → `--library` → `--compatibility` → `--sync` → empty report (`:1217-1304`). `--check-shell` is applied **after** whichever mode was selected, on top of the same report (`:1217-1304`).

## Diagnostic model

Doctor uses the `CompatibilityDiagnostic` family from `src/diagnostics.rs`, **not** the `ValidationDiagnostic` family that `snp validate` uses:

```rust
pub enum DiagnosticSeverity { Info, Warning, Error }
pub struct DiagnosticCode(/* validated String */);

pub struct CompatibilityDiagnostic {
    pub code: DiagnosticCode,
    pub severity: DiagnosticSeverity,
    pub message: String,
    pub entry_index: Option<usize>,
    pub field: Option<String>,
    pub suggestion: Option<String>,
    pub span: Option<SourceSpan>,
}
```

(`src/diagnostics.rs`.) Severity and code are the shared M003 vocabulary;
`validate` also uses `DiagnosticRepairability`. Each surface still keeps its
own report type and pass/fail semantics. Classification inputs are shared —
`LibraryManager::inspect_library_index()` / `scan_libraries()` and
`crate::library::find_orphaned_ids` — so the commands never disagree about
the underlying state.

Doctor's report is `DoctorReport` (`src/diagnostics.rs:223-239`), documented in `doctor_report.md`.

## Environment audit (`--compatibility`)

`build_compatibility_report(strict)` (`src/commands/doctor_cmd.rs:456-1030`) emits these diagnostic families:

| Code family | What it checks | Severity |
|---|---|---|
| `compat.binary_version` | The running binary's version and path | Info |
| `compat.config_dir.ok` / `.readonly` / `.missing` | Config directory exists and is writable | Info / Warning / Warning |
| `compat.libraries_dir.ok` / `.missing` | Library directory exists (missing = single-file mode, not an error) | Info |
| `compat.primary_library.ok` / `.missing` | Primary library resolved via `inspect_library_index()` | Info / Warning |
| `compat.library_manager.error` | `LibraryManager::new()` failed | Warning |
| `compat.sync.enabled` / `.disabled` / `.config_error` / `.absent` | `sync.toml` presence, parseability, and enablement | Info / Info / Warning / Info |
| `compat.shell.<name>.ok` / `.missing` | `bash`, `zsh`, `fish` on `PATH` | Info |
| `compat.select.ok` / `.missing` | `snp select --help` succeeds | Info / Warning |
| `compat.acquire.command_stdin` / `.from_file` / `.editor` | `snp new --help` advertises the acquisition flags | Info / Warning |
| `compat.choice_parser.ok` / `.missing` | The choice-variable parser is functional | Info / Warning |
| `compat.shell_syntax.<name>.ok` / `.invalid` / `.init_failed` / `.unavailable` | `snp shell init <shell>` piped through the shell's syntax checker | Info / Warning / Warning / Info |
| `compat.shell_init.<name>.ok` / `.invalid` / `.error` / `.unavailable` / `.unknown` | The `--check-shell` path: generate the init output and syntax-check it | Info / Warning\* / Warning / Warning\* / Warning |
| `compat.editor.ok` / `.unset` | `$EDITOR` / `$VISUAL` | Info |
| `compat.pet_toml.ok` / `.error` | The Pet TOML parser works on a canonical sample | Info / **Error** |
| `compat.legacy.single_file` / `.config_dir` | Legacy `~/.config/snippets.toml` and `~/.snip-it` are present | Info |
| `compat.sync.checked` | Always emitted — records that sync was inspected | Info |

Notes on the trickier ones:

- **Shell syntax** (`src/commands/doctor_cmd.rs:818-917`): for each of `bash`, `zsh`, `fish` the command shells out to `snp shell init <shell>` and pipes the output into `<shell> -n` (bash/zsh) or `fish --no-execute`. A missing shell produces `.unavailable` (Info); a non-zero syntax check produces `.invalid` (Warning); a failed `snp shell init` produces `.init_failed` (Warning).
- **Choice parser** (`src/commands/doctor_cmd.rs:787-816`): parses the literal string `echo <color=|_red_||_green_||_blue_||>` and checks that a `VariableKind::Choices` variable comes out.
- **Primary library** (`src/commands/doctor_cmd.rs:545-594`): uses `LibraryManager::new()` then `&mgr.inspect_library_index().primary`. `PrimaryState::Present` and `PrimaryState::FileMissing` are both reported as `compat.primary_library.ok` with the snippet count (0 for a missing file); `NoPrimary` and `NoLibraries` produce `compat.primary_library.missing`.
- **`--check-shell` shell-init family** (`check_shell_init`, `:1070-1214`): a different code family from the audit's `compat.shell_syntax.*` one. `.unavailable` (`src/commands/doctor_cmd.rs:1110-1121`) and `.invalid` (`src/commands/doctor_cmd.rs:1183-1200`) become **Error** under `--strict` and Warning otherwise; `.error` (`src/commands/doctor_cmd.rs:1128-1137`, `src/commands/doctor_cmd.rs:1141-1153`, `src/commands/doctor_cmd.rs:1201-1212`) means the init generation or the syntax check itself failed; `.unknown` (`src/commands/doctor_cmd.rs:1075-1087`) means the shell name is not one of the three.

## Sync diagnostics (`--sync` and the tail of `--compatibility`)

`append_sync_diagnostics(report, compat_mode)` (`src/commands/doctor_cmd.rs:167-186`) calls `status_snapshot::capture_snapshot()` and maps every `StatusDiagnostic` into a `CompatibilityDiagnostic` via `map_snapshot_diagnostic` (`:70-161`).

- `--sync` alone uses `compat_mode = false`: the snapshot's native severities are preserved, including `Error` (`src/commands/doctor_cmd.rs:1265-1271`).
- `--compatibility` uses `compat_mode = true`: the `CONFIG_LOAD_FAILED` severity is downgraded from Error to Warning for backward compatibility (`doctor_cmd.rs:68-70`).

A summary diagnostic `compat.sync.checked` is always pushed first so the report shows that sync was inspected (`src/commands/doctor_cmd.rs:171-179`).

## File analysis (`--pet-file`, `--library`)

`build_pet_report(source_path, content, strict, existing_library_names)` (`src/commands/doctor_cmd.rs:203-360`):

1. `detect_unknown_fields(content)` on the raw TOML (`src/commands/doctor_cmd.rs:212-213`).
2. `parse_pet_toml(content)`; a parse failure sets `has_toml_error` / `toml_error_detail` and **returns early** (`src/commands/doctor_cmd.rs:215-222`).
3. `analyze_entry(i, pet)` per entry (`src/commands/doctor_cmd.rs:226-229`).
4. `detect_unsupported_concepts(&pet_snippets, &mut report)` (`src/commands/doctor_cmd.rs:231`) — unmatched `<` / `>` in a command produce `W-MALFORMED-VAR`, and a non-empty `folders` field produces `I-FIELD-FOLDERS` (`src/commands/doctor_cmd.rs:363-420`). The angle-bracket scan skips escaped characters (`\`) (`src/commands/doctor_cmd.rs:369-372`).
5. **Destination conflict** (`:423-453`): the source file stem is sanitized with `sanitize_library_name` (`:423-453` — lowercase, non-alphanumerics → `-`, collapse runs, trim hyphens, fallback `"imported"`). If a library with that name already exists, `W-DEST-CONFLICT` warns that the import will need `--merge` or `--replace`.
6. **Within-source duplicates** via `detect_duplicates` (`src/commands/doctor_cmd.rs:253-255`).
7. **Normalization preview** (`src/commands/doctor_cmd.rs:257-293`): zero timestamps, a non-empty `device_id` / `deleted` flag, and a pre-existing `id` — each recorded as a `NormalizationRecord` describing what import *would* do.
8. **Detected capabilities** (`src/commands/doctor_cmd.rs:295-335`): `toml_format`, `snippet_count=<N>`, and conditionally `variables`, `choice_variables`, `output_fields`, `tags`.
9. **Recommended import command** (`src/commands/doctor_cmd.rs:337-348`): `snp import pet <path>`, or a commented-out version prefixed with "# Resolve errors first, then run:" when the report contains errors.
10. A default suggestion "Fix this entry before importing" is attached to every error diagnostic that lacks one (`src/commands/doctor_cmd.rs:350-354`).

`--library <NAME_OR_PATH>` resolves the target with `resolve_library_path` (`:1035-1055`): a literal file path wins; otherwise `<config>/libraries/<name>.toml`; otherwise "Library not found". The file is then read through the same `read_source_file` path and analysed identically to a Pet file.

## Strict mode

`--strict` elevates the following warning codes to errors (`doctor_cmd.rs:189-200`, applied by `apply_strict_elevation` at `:189-200`):

```rust
const STRICT_WARNING_CODES: &[&str] = &[
    "W-MALFORMED-VAR", "W-DUP-CMD", "W-DUP-DESC", "W-DEST-CONFLICT",
    "W-DESC-MISSING", "W-CMD-MISSING", "W-DESC-EMPTY",
    "W-TYPE-MISMATCH", "W-TAG-EMPTY",
];
```

Note this list is **doctor's own** and differs from `validate`'s `STRICT_CODES` (`src/commands/validate_cmd.rs:664-677`).

`check_shell_init` also uses `strict` to choose Error over Warning for an unavailable shell or an invalid syntax check (`doctor_cmd.rs:1070-1214`, `src/commands/doctor_cmd.rs:1185-1189`).

## Output and exit codes

| Mode | Stream | Content |
|---|---|---|
| `--report json` | stdout | the serialized `DoctorReport` (`src/commands/doctor_cmd.rs:1280-1290`) |
| `--report human` (default) | stderr | the rendered report — see `doctor_report.md` |

Exit outcome (`src/commands/doctor_cmd.rs:1292-1303`):

| Condition | Outcome | Exit code |
|---|---|---|
| No `DiagnosticSeverity::Error` diagnostic | `CliOutcome::Success` | `0` |
| At least one `DiagnosticSeverity::Error` diagnostic | `CliOutcome::ValidationFailed` | `6` (`VALIDATION_FAILED`) |

`--strict` can turn exit `0` into exit `6` by elevating warnings.

## Interaction with the transaction journal and locks

| Concern | Behavior |
|---|---|
| Mutation gate | **Not called.** |
| Local-data lock | **Not taken.** |
| Transaction lock | **Not taken.** |
| Journal | None. |
| Writes | None. The only side effects are reading files and spawning helper processes (`which`, `snp select --help`, `snp new --help`, `snp shell init`, the shell syntax checker). |

The only temp file doctor creates is the shell-init syntax-check fixture, which `tempfile::NamedTempFile` removes on drop (`doctor_cmd.rs:1125-1139`).

## Key Files

| Path | Role |
|---|---|
| `src/commands/doctor_cmd.rs` | This command: modes, the environment audit, file analysis, strict elevation. |
| `src/commands/doctor_report.rs` | Report rendering (`DiagnosticReportFormat`, `emit_human_report`). |
| `src/diagnostics.rs` | `DoctorReport`, `CompatibilityDiagnostic`, `DiagnosticSeverity`, `DiagnosticCode`. |
| `src/commands/pet_analysis.rs` | `read_source_file`, `parse_pet_toml`, `detect_unknown_fields`, `analyze_entry`, `detect_duplicates`. |
| `src/status_snapshot.rs` | `capture_snapshot` — the canonical sync status view. |
| `src/library/manager.rs` | `inspect_library_index` / `scan_libraries` — shared index and scan views. |
| `src/commands/shell_cmd.rs` | `generate_bash` / `generate_zsh` / `generate_fish`. |
| `architecture/commands/doctor_report.md` | The rendering layer. |
| `architecture/diagnostics.md` | The shared diagnostic model. |

## Invariants

- Doctor is read-only: it never writes to the config directory, never creates a journal, never takes a lock.
- Every diagnostic carries a stable dotted or dashed `code`, a severity, a message, and (where applicable) an entry index, field, and suggestion.
- The primary-library classification comes from the shared `inspect_library_index()`, so `doctor`, `validate`, and `repair` agree.
- The sync view comes from the canonical `status_snapshot::capture_snapshot()`, so doctor does not re-implement sync state.
- `--check-shell` is additive: it augments whichever mode was selected rather than replacing it.
- A file-analysis report is produced even when the file does not parse — `has_toml_error` / `toml_error_detail` carry the failure instead of aborting.

## Gotchas

- **A mode is mandatory.** `snp doctor` with no flags is an error, not an environment audit.
- `--compatibility` **downgrades** `CONFIG_LOAD_FAILED` from Error to Warning, while `--sync` keeps the snapshot's native severity (`doctor_cmd.rs:68-70`, `src/commands/doctor_cmd.rs:1265-1271`). The same underlying condition therefore yields different exit codes in the two modes.
- The environment audit spawns **child processes** (`which`, `snp select --help`, `snp new --help`, `snp shell init`). In an environment where `snp` is not on `PATH`, the acquisition-flag checks will report "missing" even though the running binary supports them.
- `compat.pet_toml.error` is the only `Error` severity produced by the environment audit itself; every other environment problem is a Warning.
- `--library` accepts a **path or a name**. A relative path that happens to exist on disk wins over the name lookup (`src/commands/doctor_cmd.rs:1036-1039`).
- The doctor strict-code list and the validate strict-code list are **different**. A code elevated by one is not necessarily elevated by the other.
- `W-DEST-CONFLICT` compares against existing library **names** using doctor's `sanitize_library_name`, which is a separate implementation from the import layer's `derive_library_name` (`import_cmd.rs:48-87`). The two sanitizers agree today but are not shared code.
