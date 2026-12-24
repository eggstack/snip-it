# Commands Module (`src/commands/mod.rs`)

[← Back to Overview](../overview.md)

## Overview

`src/commands/mod.rs` (641 lines) is the shared foundation for all 25 CLI
command submodules. It declares every `pub mod` (`backup_archive`,
`backup_cmd`, `clip_cmd`, `cron_cmd`, `doctor_cmd`, `doctor_report`,
`edit_cmd`, `get_cmd`, `import_cmd`, `keybindings_cmd`, `library_cmd`,
`list_cmd`, `new_cmd`, `pet_analysis`, `premade_cmd`, `register_cmd`,
`repair_cmd`, `restore_cmd`, `run_cmd`, `search_cmd`, `select_cmd`,
`shell_cmd`, `status_cmd`, `sync_cmd`, `validate_cmd`) and provides the
helpers every command builds on: config/library path resolution, legacy
TOML load/save, TUI data extraction, variable expansion, the shared
TUI selection loop, and the canonical explicit-sync path.

This module does **not** define CLI flags. The canonical `*Args` structs live
beside each handler (`NewArgs`, `RunArgs`, `ClipArgs`, `GetArgs`, …) and
`src/main.rs` dispatches into them.

## Shared plumbing types

- `ExpandedCommand` (`src/commands/mod.rs:44`) — `Cancel` / `Skip` / `Expanded(String)`,
  returned by `expand_snippet_command`.
- `run_snippet_selection` (`src/commands/mod.rs:486-511`) accepts a
  `process_fn: FnMut(&Snippet, Option<String>) -> SnipResult<ProcessResult>`;
  the `Option<String>` is the TUI copy flag.

## The mutating / read-only split

This is the single most important invariant in the module. Two families of
path resolution exist and they are **not** interchangeable.

| Helper | Mutating? | Mechanism |
|--------|-----------|-----------|
| `get_library_path` (`src/commands/mod.rs:93`) | **Yes** | calls `LibraryManager::ensure_library_mode()` (`src/commands/mod.rs:98`), which migrates a legacy single-file checkout |
| `init_library_manager` (`src/commands/mod.rs:194`) | **Yes** | `new()` + `ensure_library_mode()` (`src/commands/mod.rs:195-196`) |
| `resolve_selector` (`src/selector.rs:732`) | **Yes** | `ensure_library_mode()` at `src/selector.rs:734` |
| `load_readonly_snippets` (`src/commands/mod.rs:171`) | No | `library::readonly_library_sources` — no migration, no file creation |
| `resolve_selector_readonly` (`src/selector.rs:674`) | No | `library::readonly_library_sources` (`src/selector.rs:674-680`) |

`ensure_library_mode()` on a legacy single-file checkout creates `libraries/`,
copies the legacy `snippets.toml` (leaving the original behind as a second,
now-inert copy), writes `libraries.toml`, and bumps the generation. A
read-only path must therefore never route through `get_library_path`,
`init_library_manager`, or `resolve_selector`.

## Path resolution

### `get_config_path` (`src/commands/mod.rs:54`)

Resolves the legacy single-file config path from the `--config` CLI
argument or the XDG default (`utils::config::get_snippets_path`).
A single `fs::metadata` call classifies the path: regular file → use it;
`NotFound` → create parents + `create_new` (tolerates a concurrent
`AlreadyExists` that is a file); directory/other → `runtime_error`;
other I/O errors → `io_error`.

Note that this helper **creates** a missing file, so it is not side-effect
free even though it looks like a pure resolver.

### `get_library_path` (`src/commands/mod.rs:93`)

```rust
pub fn get_library_path(library_name: Option<String>) -> SnipResult<Option<PathBuf>>
```

Builds a `LibraryManager`, calls `ensure_library_mode()` (`src/commands/mod.rs:98`), then
maps a filename to `<libraries_dir>/<filename>.toml` (`src/commands/mod.rs:100-107`), or
returns the primary library path for `None` (`src/commands/mod.rs:110-113`). An unknown
name yields `library_not_found(&name)` (`src/commands/mod.rs:100-104`).

### `init_library_manager` (`src/commands/mod.rs:194`)

The two-line `new()` + `ensure_library_mode()` constructor used by sync,
new, and library commands. Also mutating.

### `load_readonly_snippets` (`src/commands/mod.rs:171`)

```rust
pub fn load_readonly_snippets(
    library: Option<&str>,
) -> SnipResult<(
    Vec<crate::library::ResolvedLibrarySource>,
    crate::library::Snippets,
)>
```

The canonical read-only loader. It calls
`crate::library::readonly_library_sources(library)` (`src/commands/mod.rs:177`), which
performs no migration and creates no files or directories, then loads each
resolved source with `load_library` and concatenates the snippets
(`src/commands/mod.rs:179-186`). Folders are unioned without duplicates (`src/commands/mod.rs:183-186`).

It delegates the `"all"` scope to
`crate::library::readonly_library_sources` →
`LibraryManager::resolve_readonly_sources`
(`src/library/manager.rs:298-339`), which matches the literal itself and
returns every visible library. `LibraryScope::from_filter_arg`
(`src/selector.rs:65`) is the keyword owner for the *selector* paths
(`snp get`, exact-mode `run`/`clip`/`edit`); both layers agree that `"all"`
means "every visible library", so `--library all` means the same thing here
as on `snp get`, exact-mode `run`/`clip`/`edit`, and MCP.

**Consumers**: `snp list` (`src/commands/list_cmd.rs:73-85`), `snp get` via
`resolve_selector_readonly` (`src/selector.rs:674`), and the MCP
`snippets_list` / `snippets_search` / `snippet_get` tools.

## Legacy single-file TOML

### `load_snippets` (`src/commands/mod.rs:201`)

Missing/empty file → `Snippets::default()` (`src/commands/mod.rs:227-230, 265-268`); otherwise
`fix_invalid_toml_escapes` then `toml::from_str` (`src/commands/mod.rs:270-288`).
Parse failure writes a `.toml.bak` copy (best-effort, warned) and returns a
TOML error. Every outcome goes through `logging::log_config_operation`.

### `save_snippets` (`src/commands/mod.rs:299`)

Legacy single-file save path (used for `--config` flows):

1. `get_config_path` (`src/commands/mod.rs:54`).
2. **Gate** — `gate_mutation_on_interrupted_transactions(&sync_state_dir,
   &transaction_dir)` (`src/commands/mod.rs:302-308`). One journal = auto-rollback;
   multiple/incomplete = refuse and direct the user to `snp repair`.
3. **Lock** — `acquire_local_data_lock(&transaction_dir)` (`src/commands/mod.rs:310-313`),
   which serializes against backup snapshot capture.
4. Best-effort `backup_library` (warn-only on failure, `src/commands/mod.rs:320-322`).
5. `toml::to_string_pretty` with **no post-processing** (the golden corpus
   must survive), written via `write_private_atomic` (`src/commands/mod.rs:320-331`).
6. TOML cache invalidated (`src/commands/mod.rs:333`), operation logged (`src/commands/mod.rs:335-336`).

The same gate → lock → write ordering is used by
`library::save_library` (`src/library/persistence.rs:257-278`), which
`save_snippets` mirrors for the legacy path.

## TUI data and expansion

### `get_snippet_data` (`src/commands/mod.rs:372`)

```rust
pub fn get_snippet_data(snippets: &crate::library::Snippets) -> (crate::SnippetData, Vec<usize>)
```

Filters out `deleted` tombstones (`src/commands/mod.rs:373-379`) and returns parallel
`SnippetData` arrays (descriptions/commands/outputs/tags/folders/favorites)
plus the `original_indices` map back into `snippets.snippets`
(`src/commands/mod.rs:379`). Consumed by the TUI `select_snippet` call inside
`run_snippet_selection`. **Tombstones are invisible to the TUI** — a deleted
snippet is never offered for selection.

### `expand_snippet_command` (`src/commands/mod.rs:403`)

Parses `<name>` / `<name=default>` variables with `parse_variables`; with
none, returns the escape-stripped command (`src/commands/mod.rs:407-412`). Otherwise
delegates to the interactive `ui::prompt_variables` modal and maps
`Cancel → Cancel`, `Back`/`Skip → Skip`, `Values → expand_command`
(`src/commands/mod.rs:414-421`). Never executes anything.

`expand_command` (`src/utils/variables.rs:638`) walks the command and
substitutes each token. Because `extract_variable_tokens`
(`src/utils/variables.rs:177`) and the substitution scanner are two separate
parsers, the scanner resynchronizes its token cursor when they disagree
(`src/utils/variables.rs:712-738`) — a single disagreement stays local
instead of silently failing every later variable in the command.

## Sync

### `run_explicit_sync` (`src/commands/mod.rs:430`)

The single canonical explicit-sync implementation shared by TUI `--sync`
paths and exact-selector `--sync` paths:

1. `observe_pending_generation()` first (`src/commands/mod.rs:432`) — a mutation racing
   the sync is preserved.
2. `wait_acquire` the `SyncExecutionLock` (30 s, `src/commands/mod.rs:433-457`);
   failure → `runtime_error("could not acquire sync lock")`.
3. `sync_commands::run_default_sync(runtime)` (`src/commands/mod.rs:438-444`); warn-only on
   failure.
4. `clear_pending_after_explicit_sync(observed, succeeded)` (`src/commands/mod.rs:443`)
   so a successful foreground sync suppresses a duplicate delayed auto-sync.

Must be called **after** the local mutation has committed.

### `run_snippet_selection` (`src/commands/mod.rs:486`)

```rust
pub fn run_snippet_selection<F>(
    filter: Option<String>,
    library: Option<String>,
    do_sync: bool,
    allow_delete: bool,
    sort_opts: Option<SortOptions>,
    runtime: Option<&tokio::runtime::Runtime>,
    mut process_fn: F,
) -> crate::error::SnipResult<crate::SelectionOutcome>
```

The shared TUI loop behind `snp run`, `snp clip`, `snp search`, and
`snp select`. It requires `runtime.is_some()` when `do_sync` is set, else
it errors before touching disk (`src/commands/mod.rs:543-552`).

`run_snippet_selection` resolves the library with the **mutating** resolver
(`get_library_path`, `src/commands/mod.rs:93`). The read-only sibling is
`run_snippet_selection_with_resolution` (`src/commands/mod.rs:520`), which takes a
`LibraryResolution` (`src/commands/mod.rs:121`) and can resolve through
`readonly_library_path` (`src/commands/mod.rs:146-159`) instead — the canonical read-only
resolver that `snp list`, `snp get`, and `snp validate` use.
`snp select` takes that path, because `command_behavior()` classifies it as
read-only.

1. Resolve `lib_path` — via `get_library_path` (`src/commands/mod.rs:468`) for the
   mutating path, or `readonly_library_path` (`src/commands/mod.rs:146-159`) for the
   read-only path. No library → print a hint and return
   `SelectionOutcome::Cancelled` (`src/commands/mod.rs:563-569`).
2. `load_library` + `UsageIndex::load` (`src/commands/mod.rs:563-572`); build a one-shot
   `usage_map` (O(1) per-snippet lookup, not O(k·m), `src/commands/mod.rs:583-601`).
3. Loop: `get_snippet_data` → `ui::select_snippet` (fuzzy, sort,
   usage-aware, `src/commands/mod.rs:602-615`) → match:
   - `Cancelled` / `None` → `Cancelled` (`src/commands/mod.rs:618-621, 659-662`).
   - `Delete(idx)` with `allow_delete` → `apply_snippet_delete`
     (`src/commands/mod.rs:622-634`), which persists the tombstone and audit
     entry via `delete_snippet` (`src/commands/mod.rs:904-986`); the trigger is
     `delete_snippet` invokes the configured sync trigger after commit
     (`src/commands/mod.rs:970-982`). Without `allow_delete`, `Delete` is
     ignored (`src/commands/mod.rs:634`).
   - `Copied` marks the selection processed and exits the loop
     (`src/commands/mod.rs:635-638`).
   - `Selected(idx, copy_flag)` → `process_fn`; `Cancel → Cancelled`,
     `Continue → loop`, `Done → Selected`,
     `Failed{exit_code} → ExecutionFailed` (`src/commands/mod.rs:639-657`).
4. After the loop, if `do_sync && selected_and_processed`, one trailing
   `run_explicit_sync` (warn-only on failure, `src/commands/mod.rs:664-670`).

`delete_snippet` (`src/commands/mod.rs:904-986`) sets `deleted = true` and bumps
`updated_at` only when the target is live, preserving a tombstone for sync. The
TUI mirrors that mutation through `apply_snippet_delete` (`src/commands/mod.rs:996-1024`).

## Mutation vs read-only

This module writes through `save_snippets` (transaction-gated, local-locked)
and the delete primitive `delete_snippet` (which delegates to
`library::update_library`). Other helpers perform resolution, loading, or TUI
selection.
All other helpers are read-only. Callers decide: `run`/`clip`/`search`/`select`
TUI paths are read-local except the delete shortcut; `new`/`edit`/`import`/
`restore` are mutating.

**`gate_mutation_on_interrupted_transactions()`** is called by
`save_snippets` (`src/commands/mod.rs:299-314`) and by `library::save_library`
(`src/library/persistence.rs:265`) — never by a read path.

## Auto-sync trigger

- `run_snippet_selection` delete branch: `delete_snippet` notifies
  `MutationKind::SnippetDelete` / `MutationOrigin::User` after durable
  deletion (`src/commands/mod.rs:977-982`); when `--sync` is requested, the
  primitive invokes `run_explicit_sync` instead (`src/commands/mod.rs:430-457`).
- `run_explicit_sync`: no `notify_mutation` — it *is* the sync
  (plus pending-clear). SyncMerge origin never re-triggers by policy.

## Error / exit mapping

Helpers return `SnipResult`; exit mapping lives in `src/outcome.rs` via the
caller: `SelectionOutcome::Cancelled → Success` (for `run`) or
`Cancelled` (exit 4, for `select`); `ExecutionFailed{exit_code} →
CliOutcome::ExecutionFailed` (exit 8, or the child code via
`src/main.rs:544-551` / `src/main.rs:571`). Missing runtime with `do_sync` is a
`runtime_error("sync requested but no runtime")` is returned at
`src/commands/mod.rs:543-552`.

## Key invariants

- `run_snippet_selection` takes `Option<&Runtime>` — `None` whenever
  `do_sync` is false. Local-only commands never init the global Tokio
  runtime.
- Read-only callers use `load_readonly_snippets` / `resolve_selector_readonly`,
  never `get_library_path` / `init_library_manager` / `resolve_selector`.
- The retry/explicit-sync path never uses a closure-based generic retry
  helper (borrow rules); `sync.rs` keeps the inline `retry_grpc_unified!`
  macro for the same reason.
- Tombstones are preserved on delete; `updated_at` strictly increases.
- Save path never post-processes `toml::to_string_pretty`.
- `Drop` releases kernel locks without unlinking; lock files may hold
  stale metadata.

## Gotchas

- `get_config_path` creates a missing file, so "read the config" is not
  always free of side effects on the legacy path.
- `run_snippet_selection` uses the *mutating* resolver. The TUI commands
  `run`, `clip`, and `search` can still migrate a legacy single-file
  checkout even though they never write a snippet. `snp select` does not:
  it is classified read-only and goes through
  `run_snippet_selection_with_resolution` with
  `LibraryResolution::ReadOnly` (`src/commands/select_cmd.rs:85-107`).
- `get_snippet_data` silently drops tombstones, so a TUI index never
  matches the on-disk snippet count.
- The delete shortcut is a real library mutation hidden inside a
  "read-only-looking" TUI command.

## Key Files

- `src/commands/mod.rs` — this module: shared helpers, the shared TUI
  selection loop, and the canonical explicit-sync path.
- `src/selector.rs` — `LibraryScope`, `searchable_text`, `exact_selector`,
  `resolve_selector` (mutating) vs `resolve_selector_readonly`.
- `src/library/manager.rs` — `ensure_library_mode` (mutating, `src/library/manager.rs:168`) and
  `readonly_library_sources` (read-only, `src/library/manager.rs:930`) behind both resolvers.
- `src/library/persistence.rs` — `load_library` / `save_library`, the
  gate → lock → atomic-write persistence path.
- `src/utils/variables.rs` — `parse_variables`, `expand_command`,
  `strip_escape_sequences`.
- `src/outcome.rs` — `CliOutcome` and the exit-code table.
- `src/main.rs` — dispatch into the per-command `run()` functions.

## File / line references

- Module decls: `src/commands/mod.rs:8-34`
- `ExpandedCommand`: `src/commands/mod.rs:44`; `get_config_path`: `src/commands/mod.rs:54`
- `get_library_path`: `src/commands/mod.rs:93`; `load_readonly_snippets`: `src/commands/mod.rs:171`
- `init_library_manager`: `src/commands/mod.rs:194`; `load_snippets`: `src/commands/mod.rs:201`
- `save_snippets`: `src/commands/mod.rs:299` (gate `src/commands/mod.rs:305-308`, lock `src/commands/mod.rs:311`)
- `get_snippet_data`: `src/commands/mod.rs:372`; `expand_snippet_command`: `src/commands/mod.rs:403`
- `run_explicit_sync`: `src/commands/mod.rs:430`; `run_snippet_selection`: `src/commands/mod.rs:486`
- `delete_snippet`: `src/commands/mod.rs:904`; TUI wrapper: `src/commands/mod.rs:996`
