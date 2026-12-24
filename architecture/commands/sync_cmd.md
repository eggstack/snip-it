# sync_cmd — Foreground Sync, Recovery, and Sync Control Commands

[← Back to Overview](../overview.md)

## Overview

`src/commands/sync_cmd.rs` (990 lines) is the foreground sync operator. It
owns the `ExecutionLock` wait, server-library linking (with interactive
conflict triage), direction resolution, durable auto-sync status recording,
pending-clear ordering, and the five sync *control* subcommands (`config`,
`retry`, `clear-failure`, `discard-pending`, `repair`) that sit next to the
default `run` subcommand.

It does **not** own the merge. The wire protocol, the per-library loop, the
counter semantics, and the missing-library recovery live in
`src/sync_commands.rs` (`run_sync` / `run_sync_with_limits` /
`handle_library_not_found`). This module is the locking, status, linking, and
operator-tooling shell around that engine. Auto-sync (the detached worker)
is a separate path documented in [../auto_sync.md](../auto_sync.md); it shares
`src/sync_commands.rs` but not this module.

Related: [../sync.md](../sync.md) (protocol + merge),
[../status.md](../status.md) (the snapshot `snp status` renders),
[mod.md](mod.md) (command-module map).

## CLI surface

`snp sync` (alias `y`) — `src/main.rs:134-139`. The subcommand group is
`Option<SyncCommands>` (`src/main.rs:312-375`), so a bare `snp sync` falls
through to `SyncCommands::Run`.

| Form | Alias | Handler | Flags |
|------|-------|---------|-------|
| `snp sync` / `snp sync run` | `s` | `run(SyncOptions, &RUNTIME)` (`sync_cmd.rs:173`) | `-l/--library <NAME>`, `--servers`, `--push-only` ⊥ `--pull-only`, `--dry-run` |
| `snp sync config` | `c` | `run_config(...)` (`sync_cmd.rs:370`) | `--show`, `--auto-sync <on\|off\|...>`, `--debounce <SECS>`, `--max-delay <SECS>`, `--failure <ignore\|warn\|error>`, `--timeout <SECS>` |
| `snp sync retry` | `r` | `run_retry(library, &RUNTIME)` (`src/commands/sync_cmd.rs:528`) | `-l/--library <NAME>` |
| `snp sync clear-failure` | `f` | `run_clear_failure()` (`sync_cmd.rs:628`) | none |
| `snp sync discard-pending` | `d` | `run_discard_pending(force, generation)` (`src/commands/sync_cmd.rs:653`) | `--force`, `--generation <N>` |
| `snp sync repair` | — | `run_repair(dry_run, apply)` (`src/commands/sync_cmd.rs:731`) | `--dry-run`, `--apply` |

### `SyncOptions` (`src/commands/sync_cmd.rs:162`)

```rust
pub struct SyncOptions {
    pub library: Option<String>,
    pub servers: bool,
    pub push_only: bool,
    pub pull_only: bool,
    pub dry_run: bool,
}
```

The clap surface is declared inline in `src/main.rs:315-328` (not as an
`*Args` struct) and is mapped into `SyncOptions` at `src/main.rs:752-759`.
`--push-only` and `--pull-only` are mutually exclusive
(`conflicts_with = "pull_only"` / `"push_only"`, `src/main.rs:321`).

### `snp sync config` flags (`src/main.rs:331-350`)

| Flag | Type | Default | Behavior |
|------|------|---------|----------|
| `--show` | bool | off | Print the effective auto-sync configuration |
| `--auto-sync` | string | unset | `on/true/1/yes` → enable; `off/false/0/no` → disable; anything else → error |
| `--debounce` | u64 seconds | unset | Clamped to `AUTO_SYNC_DEBOUNCE_MIN..=AUTO_SYNC_DEBOUNCE_MAX` (0–300) |
| `--max-delay` | u64 seconds | unset | Clamped to `AUTO_SYNC_MAX_DELAY_MIN..=AUTO_SYNC_MAX_DELAY_MAX` (0–600); stored as `Some(..)` |
| `--failure` | string | unset | Parsed into `AutoSyncFailureMode` (`ignore`/`warn`/`error`) |
| `--timeout` | u64 seconds | unset | Clamped to `MIN_SYNC_TIMEOUT_SECS..=MAX_SYNC_TIMEOUT_SECS` (5–120); stored as `Some(..)` |

Range constants: `src/config/sync_settings.rs:27-39`. `--show` and the
setters can be combined; the file is written only when at least one setter
ran (`src/commands/sync_cmd.rs:383-387`, `src/commands/sync_cmd.rs:518-523`).

## Flow: `run()` (`src/commands/sync_cmd.rs:173`)

1. **Load settings.** `load_sync_settings()`; a load error is printed and
   propagated (`src/commands/sync_cmd.rs:174-180`).
2. **Not enabled** → print `Sync is not enabled. Configure sync settings
   first.` **to stderr** and return `Ok(())` — exit 0, not an error
   (`src/commands/sync_cmd.rs:182-185`).
3. **No API key** → print `Sync is enabled but no API key is configured. Run
   'snp register --force'.` **to stderr** and return `Ok(())` — exit 0
   (`src/commands/sync_cmd.rs:186-189`).
4. **Acquire the execution lock.** `wait_acquire(state_dir, 30 s)` where
   `state_dir = auto_sync::notification::derive_state_dir()` (`src/commands/sync_cmd.rs:191-213`).
   `Timeout` / `AlreadyHeld` become `runtime_error("sync already in
   progress")` carrying the owner pid; other errors become
   `runtime_error("failed to acquire sync lock")`.
5. **`--servers`** → create the client, call `list_libraries()`, print
   `Server libraries:` plus `  <name> (<id>)` lines, return `Ok(())`
   (`src/commands/sync_cmd.rs:215-242`). A listing failure becomes
   `sync_failure(SyncRequestFailed)` and the command **exits non-zero**: a
   script polling this command cannot read stderr.
6. **Create the client** (`src/commands/sync_cmd.rs:244-251`); a failure becomes
   `sync_failure(ConnectFailed)`.
7. **`list_libraries()`** (`:253`); a failure becomes
   `sync_failure(ConnectFailed)` (`src/commands/sync_cmd.rs:359-365`).
8. **Initialize the library manager** (`src/commands/sync_cmd.rs:255-260`);
   `sync_failure(LibraryManagerInitFailed)` on failure.
9. **`--dry-run`** → resolve the library via
   `commands::get_library_path(options.library)`, print
   `[DRY RUN] Would sync snippets:`, the effective direction, the snippet
   count, and one `  - <description> (<id-prefix>)` line per non-deleted
   snippet; then return **before any linking** (`src/commands/sync_cmd.rs:262-291`).
10. **Link every server library** via `link_server_library` (`:49-135`).
11. **Resolve direction** (`src/commands/sync_cmd.rs:301-304`): an explicit `--push-only` /
    `--pull-only` wins; otherwise the configured `sync_direction` decides;
    otherwise neither flag is passed and the engine defaults to
    bidirectional.
12. **Observe the pending generation** *before* the sync
    (`auto_sync::observe_pending_generation()`, `:307`) so a mutation that
    races the sync is not swallowed by the later clear.
13. **Run the engine**: `sync_commands::run_sync(&settings, library,
    effective_push, effective_pull, runtime)` (`src/commands/sync_cmd.rs:308-314`).
14. **Record durable status** (`src/commands/sync_cmd.rs:316-345`): `record_success` on `Ok`,
    `record_failure` on `Err` with `FailureClass::from_error(e)` and
    `compute_config_fingerprint(&settings)`. Both writes are best-effort —
    a status-write failure only logs a warning and never masks the sync
    result.
15. **Clear pending** via `auto_sync::clear_pending_after_explicit_sync(
    observed_generation, sync_succeeded)` (`src/commands/sync_cmd.rs:352-355`), then propagate the
    sync result (`src/commands/sync_cmd.rs:348`).

### Linking (`src/commands/sync_cmd.rs:9-135`)

`server_library_filename` (`:9`) slugs a remote name to
`lowercase + spaces→hyphens`. `link_server_library` (`:49`) then:

- Remote ID differs from the local `library_id` → print
  `Library '<name>' has different server ID, skipping` and skip (`:55-59`).
- Local library exists but is unlinked, has local content, and the server
  reports snippets → interactive `prompt_conflict` (`:140`) with
  `skip` / `overwrite` / `rename` (`:64-111`):
  - **overwrite** → `clear_library_for_server_pull` (`:27`): link, then
    write an empty library; if the write fails, unlink again so the
    pairing is not half-applied (`:38-43`).
  - **rename** → create `<name>_local`, copy the local snippets into it
    (**fail closed**: a malformed local file aborts the rename rather than
    backing up an empty library over it, `:82-88`), then clear + link the
    original.
  - **skip** → keep the local version, no link.
- Unlinked but otherwise fine → link and print
  `Linked '<file>' to server library '<id>'` (`:113-118`).
- No local library at all → `mgr.add_server_library(name, id)` (`:125`).

## Counter semantics

The engine accumulates a `SyncStatus` (`src/sync_commands.rs:746-751`):

```rust
struct SyncStatus {
    pushed: u32,
    pulled: u32,
    conflicts: u32,
    failed: u32,
}
```

| Counter | Meaning | Incremented at |
|---------|---------|----------------|
| `pushed` | Libraries whose upload/merge leg completed | `src/sync_commands.rs:1103` (push), `src/sync_commands.rs:1256` (pull leg) |
| `pulled` | Snippets received from the server | `add_pulled` (`:763-767`), called at `src/sync_commands.rs:354`, `src/sync_commands.rs:1147`, `src/sync_commands.rs:1257` |
| `conflicts` | Snippets where the merge chose the **remote** copy | `src/sync_commands.rs:1150-1158`, `src/sync_commands.rs:1260-1268` — derived from the merge result, not from "the row has a foreign `device_id`" |
| `failed` | Libraries that did not complete cleanly | pre-flight failures (`src/sync_commands.rs:975-978`), missing file (`src/sync_commands.rs:1019-1027`), unlinked library (`src/sync_commands.rs:1033-1041`), fail-closed `load_library` (`src/sync_commands.rs:1044-1052`), `skipped_count > 0` (`src/sync_commands.rs:1113-1123`, `src/sync_commands.rs:1159-1175`, `src/sync_commands.rs:1269-1281`), recovery failures |

`status.failed > 0` at the end of `run_sync_with_limits` returns
`SnipError::sync_failure(SyncFailureKind::PartialSyncFailure)`
(`src/sync_commands.rs:1335-1342`).

### `skipped_count` — the load-bearing rule

The server reports refused rows in `skipped_count` **without** flipping
`success`. Since commit `1920075`:

- Push direction: `pushed` still increments (the upload reached the
  server), but `failed` also increments and `last_sync` is **not** advanced
  (`src/sync_commands.rs:1091-1124`).
- Bidirectional direction (the default): the merge still runs, but `failed`
  increments and the library result is recorded as *not* successful
  (`src/sync_commands.rs:1159-1176`). Before the fix this branch counted `skipped_count > 0` as
  `conflicts` and recorded the library as *succeeded* — the run exited 0,
  the pending generation was cleared, and the refused records were never
  retried.
- Pull direction: same treatment — merge, `pushed`/`pulled` updated, but
  `failed` increments and `last_sync` is not advanced (`src/sync_commands.rs:1241-1282`).

`last_sync` is only advanced when `skipped_count == 0` in every branch
(`src/sync_commands.rs:1104`, `src/sync_commands.rs:1136`, `src/sync_commands.rs:1244`).

### Server pre-flight failures

Before the per-library loop, `run_sync_with_limits` creates any unlinked
library on the server (`src/sync_commands.rs:930-967`). Each failure is now
recorded instead of silently skipped:

| Pre-flight failure | Recorded at |
|--------------------|-------------|
| `create_library` failed | `src/sync_commands.rs:958-965` → `preflight_failures` |
| `link_server_library` failed after create | `sync_commands.rs:944-950` → `preflight_failures` |
| Library file missing | `src/sync_commands.rs:1019-1027` → `status.failed += 1` |
| Library not linked to a server | `src/sync_commands.rs:1033-1041` → `status.failed += 1` |
| `load_library` failed closed (malformed TOML) | `src/sync_commands.rs:1044-1052` → `status.failed += 1` |

`preflight_failures` are surfaced before any library work
(`src/sync_commands.rs:975-978`) and the affected library is skipped later so it is not
counted twice (`src/sync_commands.rs:1006-1011`). Before `1920075` these paths left
`status.failed` at zero, so the run exited 0, cleared the pending
generation, and the library was never uploaded or retried.

## Missing-library recovery

When the server reports `SyncFailureKind::LibraryNotFound`, the engine calls
`handle_library_not_found` (`src/sync_commands.rs:79-388`). The state lives
in an atomic per-library marker `<library>.sync_recovery` inside the
libraries directory (`recovery_marker_path`, `sync_commands.rs:50-52`),
written with `atomic_replace` at `Durability::DurableUserData`
(`:54-64`).

Marker shape (`sync_commands.rs:24-40`):

```rust
struct SyncRecoveryMarker {
    schema: 1,
    local_library_name: String,
    local_library_id: String,
    server_library_id: Option<String>,
    created_at_unix_ms: i64,
    phase: RecoveryPhase,   // Creating | RemoteCreated | Linked
}
```

Recovery sequence:

1. Locate the marker; **a corrupt marker is preserved, not overwritten**
   (`:107-116`).
2. Verify marker identity — schema, normalized name, filename stem, and
   library ID must match the current local library (`src/sync_commands.rs:164-178`); a mismatch
   fails closed with `Sync recovery identity mismatch`.
3. Persist the marker before touching the server — "failed to persist
   recovery marker; refusing remote recreation" (`src/sync_commands.rs:207-212`).
4. Resolve the remote library: **exactly one** normalized-name match is
   reused; zero matches → `create_library`; two or more → `Ambiguous remote
   library recovery` and refusal (`src/sync_commands.rs:239-279`).
5. Persist the server ID and phase `RemoteCreated` (`src/sync_commands.rs:282-289`).
6. `relink_server_library(lib_name, id, Some(0))` — linkage and the
   `last_sync` reset happen in one save (`src/sync_commands.rs:291-297`) — then phase `Linked`
   (`src/sync_commands.rs:304-310`).
7. Retry the upload with `last_sync = 0` (`src/sync_commands.rs:316-317`).
8. On a successful retry: **advance `last_sync` and remove the marker only
   when `skipped_count == 0`** (`src/sync_commands.rs:329-353`). If records were skipped, the
   marker stays on disk, `failed` increments, and the result is
   `Re-linked; N snippets skipped (will retry)` (`src/sync_commands.rs:355-364`).

Before `1920075` both the watermark advance and the marker removal were
unconditional: `success` did not imply a clean upload, and a freshly
re-created library returns no server rows at all, so an all-refused retry
still reported success and left no durable trace that records were dropped.

`check_and_complete_recovery_markers` (`sync_commands.rs:390-455`) scans the
libraries directory for `*.sync_recovery` files at the start of every run
and drives the same recovery path. A marker with no local library is
preserved (`src/sync_commands.rs:425-427`); a corrupt marker is preserved (`src/sync_commands.rs:448-450`).

## Manual path vs auto-sync path

| Aspect | `snp sync run` (manual) | Detached auto-sync worker |
|-------|-------------------------|---------------------------|
| Entry | `sync_cmd::run` → `sync_commands::run_sync` | `auto_sync::worker` → `sync_commands::run_sync_with_limits` |
| `SyncRunLimits` | `None` — unbounded (`src/sync_commands.rs:831-838`) | `Some(SyncRunLimits { deadline, request_timeout })` (`src/sync.rs:73-76`) |
| Execution lock | `wait_acquire(state_dir, 30 s)` with a bounded wait | `WorkerLock` (kernel `flock`/`LockFileEx`), blocking |
| Library set | CLI `--library` or the config index | Configured library set |
| Pending clear | `clear_pending_after_explicit_sync(observed_gen, ok)` | Worker clears its own generation |
| Timeout | none (bounded only by the gRPC client defaults) | `AutoSyncPolicy::sync_timeout` (default 30 s, 5–120 s) |

`SyncRunLimits::remaining()` (`src/sync.rs:79-82`) yields the remaining
budget for each retry attempt; the retry macro consults it at
`src/sync.rs:263-267`.

## Recovery / control handlers

### `run_config` (`src/commands/sync_cmd.rs:370`)

Loads settings and raises a **usage error** (exit 2) when neither `--show`
nor a setter was given (`src/commands/sync_cmd.rs:389-397`) — the usage line is part of the error
message, so the exit status tells a script that the invocation was wrong.
`--show` prints
`auto_sync`, `auto_sync_debounce_seconds`, `auto_sync_max_delay_seconds`,
`auto_sync_timeout_seconds` (plus the resolved value),
`auto_sync_failure`, and `sync_enabled`, and warns when auto-sync is on
but sync is disabled or no API key is configured (`src/commands/sync_cmd.rs:399-429`).

Setters clamp rather than reject, printing a "clamping" note to stderr
(`src/commands/sync_cmd.rs:431-516`); an invalid `--auto-sync` value is a hard error
(`src/commands/sync_cmd.rs:441-447`) and an invalid `--failure` value is a hard error (`src/commands/sync_cmd.rs:489-494`).
`save_sync_settings` runs only when something changed (`src/commands/sync_cmd.rs:518-523`).

### `run_retry` (`src/commands/sync_cmd.rs:528`)

Same enabled / API-key short-circuits as `run` (`:173-367`), the same
30-second bounded execution-lock wait (`src/commands/sync_cmd.rs:545-565`), then reads the pending
marker: `NotFound` prints `No pending sync work` and returns `Ok(())`;
any other read error is a `runtime_error` (`src/commands/sync_cmd.rs:567-579`). The direction comes
from the configured `sync_direction` only (`src/commands/sync_cmd.rs:581-582`) — there are no
direction flags on `retry`. On success it records status and clears the
marker with `clear_if_generation_matches` (`src/commands/sync_cmd.rs:602-607`); on failure it
records the failure (`src/commands/sync_cmd.rs:608-622`) and propagates the error.

### `run_clear_failure` (`src/commands/sync_cmd.rs:628`)

Reads the durable status file with `read_status_typed`:

- `Corrupt(msg)` → `runtime_error("status file is corrupt")` (exit 1).
- `Missing` → prints `No failure recorded`, exit 0 (`src/commands/sync_cmd.rs:636-639`).
- `Valid(status)` → clears `attention_required`, zeroes
  `consecutive_failures`, zeroes `next_attempt_at_unix_ms`, sets
  `message = "cleared by operator"`, writes it back, prints
  `Failure state cleared` (`src/commands/sync_cmd.rs:640-649`).

It does **not** touch the pending marker — pending intent survives.

### `run_discard_pending` (`src/commands/sync_cmd.rs:653`)

Returns a `CliOutcome` directly (the only sync subcommand that does).

| Situation | Outcome | Exit |
|-----------|---------|------|
| No marker | `Success` (`No pending sync work`) | 0 |
| Marker corrupt (`PendingError::Corrupted`) | `ValidationFailed` | 6 |
| Marker unreadable (other I/O) | `PersistenceFailed` | 1 |
| Non-tty without `--force` | `ConflictOrRefused` | 9 |
| Interactive answer other than `y`/`yes` | `Success` (`Aborted`) | 0 |
| `--generation N` ≠ observed generation | `ConflictOrRefused` | 9 |
| `clear_if_generation_matches` → `Cleared` | `Success` (`Pending intent discarded`) | 0 |
| → `GenerationChanged { current }` | `ConflictOrRefused` | 9 |
| → `Missing` | `Success` | 0 |
| Clear I/O error | `PersistenceFailed` | 1 |

The generation check (`src/commands/sync_cmd.rs:694-702`) is a compare-and-clear guard: a
mutation that bumped the generation between the read and the clear is
refused rather than discarded.

### `run_repair` (`src/commands/sync_cmd.rs:731`)

Scans the auto-sync state directory for repairable artifacts:

| Artifact | Detection | Action |
|----------|-----------|--------|
| Corrupt status file | `read_status_typed` → `Corrupt` (`src/commands/sync_cmd.rs:737-758`) | Quarantine (copy + dir-fsync + remove), and recreate an empty status file **only when a pending marker exists** |
| Orphaned temp/quarantine files | Directory scan for `snp-sync-tmp.*` / `.quarantine.*` (`src/commands/sync_cmd.rs:760-785`) | Remove the file |
| Non-`0o600` status file | `stat` mode check on Unix (`src/commands/sync_cmd.rs:789-820`) | `chmod 0o600` |

`--dry-run` **or** the absence of `--apply` prints
`[dry-run] <artifact> <action>: <reason>` and changes nothing
(`src/commands/sync_cmd.rs:827-833`). With `--apply` (and no `--dry-run`) each action is applied
and printed as `apply <artifact> <action>: <reason>`, followed by
`N repair actions applied` (`src/commands/sync_cmd.rs:834-848`).

`apply_repair_action` (`:854-930`) quarantines the corrupt status file
before removing it (copy → `fsync` the quarantine directory → remove the
original, `src/commands/sync_cmd.rs:861-891`) and only recreates an empty status file when the
action string contains `recreate` (`src/commands/sync_cmd.rs:892-897`).

#### Lock files are never repaired

The permission scan deliberately inspects **only** the status file
(`for path in [&status_path]`, `src/commands/sync_cmd.rs:789`): kernel lock files are expected
artifacts whose metadata is diagnostic only.

> **Dead branch.** `apply_repair_action` still maps the artifact names
> `execution_lock` (`src/commands/sync_cmd.rs:915-916`) and `worker_lock` (`:917`) to
> `auto_sync::execution_lock::execution_lock_path` and
> `auto_sync::lock::lock_path`. Because the scan never produces those
> artifact names (the permission scan emits the status file's basename),
> the branches are unreachable in production. The worker-lock path is
> otherwise reached through `auto_sync::paths::worker_lock`
> (`src/auto_sync/mod.rs:43-45`).

## Mutation vs read-only

| Subcommand | Class | Notes |
|------------|-------|-------|
| `sync run` | mutating | Writes merged libraries, `libraries.toml` (`last_sync`, linkage), the auto-sync status file, and the pending marker |
| `sync run --dry-run` | read-only | Prints only; returns before linking |
| `sync run --servers` | read-only (remote) | Lists server libraries; no snippet data written — but the execution lock file is still taken (`src/commands/sync_cmd.rs:193-213`) |
| `sync config --show` | read-only | Prints only |
| `sync config` (setters) | mutating | Writes `sync.toml` |
| `sync retry` | mutating | Same as `run` plus a generation-matched pending clear |
| `sync clear-failure` | mutating (sync state only) | Rewrites the status file; no snippet data |
| `sync discard-pending` | mutating (sync state only) | Removes the pending marker |
| `sync repair` (no `--apply`) | read-only | Prints the action list |
| `sync repair --apply` | mutating | Quarantines/removes/chmods artifacts |

None of these call
`gate_mutation_on_interrupted_transactions()` directly. The library writes
go through `LibraryManager`, whose mutators call `gate_mutation()` →
`transaction::gate_mutation_on_interrupted_transactions`
(`src/library/manager.rs:665-671`).

## Tokio runtime

`RUNTIME` is a `LazyLock<tokio::runtime::Runtime>` in `src/main.rs:29-35`.
`sync run` and `sync retry` touch it (`src/main.rs:759`, `src/main.rs:774`); the
control subcommands (`config`, `clear-failure`, `discard-pending`,
`repair`) do not, so they never construct a runtime.

Startup policy: `Commands::Sync { .. }` uses
`StartupRecoveryPolicy::SuppressExplicitSync` and
`StartupServices::Logging` (`src/main.rs:1046-1054`), i.e. pending auto-sync
is not auto-rescheduled before an explicit sync.

## Auto-sync interaction

Foreground sync never calls `notify_mutation` — it *is* the sync. It
observes the pending generation, runs, records durable status, and clears
the pending marker. The `SyncMerge` origin never re-triggers, so there is
no feedback loop.

The pending marker itself is owned by the auto-sync module. `startup_recover`
reschedules **any** marker regardless of age — the old
`STALE_PENDING_THRESHOLD_MS` age threshold was removed
(`src/auto_sync/worker.rs:584-600`). Scheduling errors are typed:
`preflight_check` returns `PreflightError` (`src/auto_sync/worker.rs:333-341`)
instead of collapsing a corrupt or unreadable marker into `NothingToDo`
(exit 0); corrupt and unreadable markers now reach `record_sync_failure`
(`src/auto_sync/worker.rs:131-144`, pending-read path `:87-104`).

## Error / exit mapping

- `SnipResult<()>` handlers: **every** `Err` reaches `main` as
  `eprintln!("error: {e}")` + `std::process::exit(1)`
  (`src/main.rs:1104-1115`). Despite `docs/EXIT_CODES.md` listing 7
  (`SYNC_FAILED`) and `CliOutcome::SyncFailed` mapping to it
  (`src/outcome.rs:84`), **no `snp sync` path produces exit 7** —
  `CliOutcome::SyncFailed` is never constructed anywhere in `src/`.
  Sync failures (including `SyncFailureKind::PartialSyncFailure`) exit **1**.
- `run_discard_pending` returns `CliOutcome` directly: `Success` (0),
  `ConflictOrRefused` (9), `ValidationFailed` (6), `PersistenceFailed`
  (1) — `src/outcome.rs:76-93`.
- Disabled sync, missing API key, and "no pending sync work" are exit-0
  messages, not errors.

## Key Files

| Path | Role |
|------|------|
| `src/commands/sync_cmd.rs` | CLI handlers for the whole `snp sync` group |
| `src/main.rs:312-375` | `SyncCommands` clap definitions |
| `src/sync_commands.rs` | The sync engine: library loop, counters, recovery markers |
| `src/sync.rs` | gRPC client, `SyncRunLimits`, `require_api_key`, retry macro |
| `src/auto_sync/execution_lock.rs` | Foreground/worker execution lock (`wait_acquire`) |
| `src/auto_sync/status.rs` | Durable `auto-sync-status.toml` read/write |
| `src/auto_sync/pending.rs` | Pending marker read/conditional-clear |
| `src/auto_sync/policy.rs` | `AutoSyncPolicy`, `FailureClass` |
| `src/config/sync_settings.rs` | `SyncSettings` + auto-sync setting ranges |
| `src/library/manager.rs` | Library index, linkage, `last_sync`, mutation gate |
| `src/outcome.rs` | `CliOutcome` → exit-code mapping |

## Invariants

- **Observe → run → clear.** The pending generation is captured *before*
  the sync so a concurrent mutation is preserved
  (`src/commands/sync_cmd.rs:305-307`, `src/commands/sync_cmd.rs:352-355`).
- **`skipped_count == 0` gates both the watermark and the marker.** A
  refused record must leave a durable trace so it is retried.
- **Status writes never mask the sync result.** They are best-effort and
  warn-only.
- **Recovery fails closed.** Corrupt markers, identity mismatches, and
  ambiguous remote matches are refused, not repaired by guesswork.
- **Linking fails closed.** A malformed local library is never replaced by
  an empty backup.
- **Repair quarantines before deleting**, and never touches kernel lock
  files.
- **Generation compare-and-clear.** `discard-pending` and `retry` only
  clear the marker they observed.

## Gotchas

- **`success` does not mean "everything uploaded".** The server reports
  refused rows in `skipped_count` without flipping `success`; a freshly
  re-created library returns no server rows at all.
- **Bidirectional is the default direction**, and it is the branch that
  used to report dropped records as a success.
- **`--servers` reports its own failure** — a `list_libraries` error is
  surfaced as `sync_failure(SyncRequestFailed)` and the command exits
  non-zero.
- **The library list comes from the config index, not the filesystem**
  (`src/sync_commands.rs:893-903`), so an orphan file left by a crash during
  delete is not resurrected as a sync candidate.
- **Conflicts are merge-derived.** A row touched by another device is not
  an overwrite; the superseded `sync::detect_device_conflict` was removed.
- **`sync repair` cannot currently repair lock-file permissions** — the
  scan only inspects the status file.
