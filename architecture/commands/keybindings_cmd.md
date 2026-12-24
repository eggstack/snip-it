# keybindings_cmd — TUI Keybindings Reference

[← Back to Overview](../overview.md)

## Overview

`src/commands/keybindings_cmd.rs` (85 lines) prints the static TUI
keybindings reference: 79 `println!` lines covering the Normal-mode,
Insert-mode, theme-picker, and variable-prompt bindings.

It is **documentation-as-code** — a hand-maintained mirror of the
bindings implemented in `src/ui/mod.rs` and `src/ui/variables.rs`. It
reads nothing, writes nothing, and has no flags.

Related: [../tui.md](../tui.md) (the event loop), [../ui.md](../ui.md)
(theme, highlight, variables), [shell_cmd.md](shell_cmd.md) (shell
integration — a different key surface).

## CLI surface

`snp keybindings` (alias `k`) — `src/main.rs:131-133`, dispatched at
`src/main.rs:737-738`.

No flags, no arguments, no JSON mode. `run() -> SnipResult<()>` prints
the 79-line reference to stdout and returns `Ok(())`.

## This reference is hand-maintained and can drift

There is **no compile-time or test-time link** between
`src/commands/keybindings_cmd.rs` and `src/ui/mod.rs`. The command is a
literal `println!` list; the TUI is a `match key.code` tree. Nothing
checks that they agree.

**The command was rewritten upstream (it is now 85 lines, not 80).** The
drifts that an earlier audit of this document recorded — insert-mode
`j/k : alternative navigation`, theme-picker `gg : first theme`, the
"Normal Mode comes first" ordering, and the undocumented `Tab` toggle —
are **all fixed in the current text**: the reference now states that the
selector starts in INSERT mode, prints `(any printable character is typed
into the filter — j/k are literal here)`, prints `Ctrl+g : first theme`,
and lists `Tab : toggle list display mode` in both Normal and Insert
mode.

The divergences that **remain today** are these. They are documented here
because the *source* of truth is the TUI, and the command's own text is
what is wrong:

| The command prints | What the TUI actually does | Site |
|--------------------|---------------------------|------|
| `Normal Mode:` → `y : copy and quit (copies without quitting in search mode)` | **Incomplete.** The reference documents only the normal-mode copy. In **visual mode** `y` copies the *commands of every row in the range*, `strip_escape_sequences`-processed and joined with `\n`, and leaves visual mode. The reference never mentions the range copy. | `src/ui/mod.rs:1704-1754` |
| `Normal Mode:` — no `Ctrl+C` line | **Missing.** `Ctrl+C` exits the snippet selector (it is only listed under the *Variable Prompt*'s normal mode). | `src/ui/mod.rs:1647-1650` |
| `Normal Mode:` — no `Enter` line | **Missing.** `Enter` in normal mode runs the selected snippet. | `src/ui/mod.rs:1867-1883` |
| `Theme Picker` → `e/q : cancel & revert to previous theme` and `Esc : leave filter (back to picker normal mode)` | **Incomplete.** `Esc` cancels the picker **when the picker is already in normal mode** — it is bound together with `q`. The reference's `Esc` line describes only the filter-mode behaviour. | `src/ui/mod.rs:1519-1530` (`q`/`Esc`), `:1452-1456` (filter-mode `Esc`) |
| `Insert Mode:` → `/ : start search` | **Wrong.** The insert-mode match has no `/` arm: `/` is an ordinary printable character typed into the filter. `/` is a **normal-mode** key. | `src/ui/mod.rs:1777-1857`, normal-mode `/` at `:2007-2013` |

Treat the table above as the authority. When the TUI changes, this
command's text must change with it — and until it does, `snp keybindings`
is wrong.

## The actual bindings

### Normal mode (`src/ui/mod.rs:1863-2024`)

| Key | Action | Site |
|-----|--------|------|
| `h` / `←` | move up | `:1950-1952` |
| `j` / `↓` | move down | `:1953-1957` |
| `k` / `↑` | move up | `:1958-1960` |
| `l` / `→` | move down | `:1961-1965` |
| `Ctrl+g` | jump to top | `:1925-1928` |
| `g` `g` | jump to top (500 ms window) | `:1929-1944`, `GG_TIMEOUT_MS` at `:732` |
| `G` | jump to bottom | `:1949` |
| `Ctrl+f` / `Ctrl+d` / `PageDown` | page down (10 rows) | `:1761-1767` |
| `Ctrl+b` / `Ctrl+u` / `PageUp` | page up (10 rows) | `:1769-1774` |
| `v` | visual mode (character) | `:1655-1664` |
| `V` | visual mode (line — to the end of the list) | `:1666-1676` |
| `y` | copy and quit (in visual mode: copy the range) | `:1888-1914` (single) / `:1704-1754` (visual range) |
| `d` | delete the selected snippet (confirmed with `y`) | `:1915-1921`, confirmation at `:1638-1645` |
| `i` | insert mode | `:1884-1887` |
| `e` | open the theme picker | `:2017-2021` |
| `q` | quit | `:1863-1866` |
| `Esc` | **no-op** — quitting uses `q` | `:2014-2016` |
| `/` | search (enters insert mode) | `:2007-2013` |
| `t` | toggle the tag filter | `:1999-2006` |
| `n` / `o` / `a` / `z` | sort newest / oldest / a-z / z-a | `:1966-1991` |
| `x` / `c` | clear the filter and the tag filter | `:1992-1998` |
| `Tab` | toggle the list display mode | `:1922-1924` |
| `Ctrl+c` | exit | `:1647-1650` |

`v` and `V` are ignored when the list is empty, and they are **normal
-mode only** — in insert mode `v` and `V` are ordinary printable
characters (`src/ui/mod.rs:1652-1664`).

### Insert mode (`src/ui/mod.rs:1777-1857`)

The insert-mode match has exactly these arms:

| Key | Action | Site |
|-----|--------|------|
| `Esc` | leave insert mode (commits the typed text as the filter, or clears it when empty) | `:1778-1795` |
| `↓` | move down | `:1796-1798` |
| `↑` | move up | `:1799` |
| `Enter` | accept the selection | `:1800-1816` |
| `Backspace` | delete the last character | `:1817-1831` |
| any printable character | insert it into the filter | `:1832-1852` |
| `Tab` | toggle the list display mode | `:1853-1855` |

**There is no `j` / `k` navigation in insert mode** — they are inserted
as text. The current reference says so explicitly:
`(any printable character is typed into the filter — j/k are literal here)`.
There is likewise **no `/` arm in insert mode** — `/` is typed into the
filter like any other printable character.

### List display mode

`list_display_mode` starts at `0` (`src/ui/mod.rs:723`) and is toggled by
`Tab` in both normal and insert mode.

| Mode | Rendering | Site |
|------|-----------|------|
| `0` (default) | the highlighted command only | `src/ui/mod.rs:1191-1198` |
| `1` | `[description] ` prepended to the highlighted command | `src/ui/mod.rs:1174-1190` |

### Theme picker (`src/ui/mod.rs:1514-1635`)

Opened with `e` in normal mode.

| Key | Action | Site |
|-----|--------|------|
| `i` | enter the filter (insert mode) | `:1515-1518` |
| `j` / `↓` | next theme (live preview) | `:1559-1571` |
| `k` / `↑` | previous theme (live preview) | `:1572-1582` |
| **`Ctrl+g`** | **first theme** | `:1583-1593` |
| `G` | last theme | `:1594-1604` |
| `Ctrl+d` / `PageDown` | page down (10 themes) | `:1605-1618` |
| `Ctrl+u` / `PageUp` | page up (10 themes) | `:1619-1631` |
| `Enter` | save & apply the theme | `:1543-1558` (and `:1495-1510` in filter mode) |
| `e` / `q` | cancel & revert to the previous theme | `:1519-1542` |
| `Esc` | leave the filter (back to picker normal mode) | `:1452-1456` |

**`gg` is not bound in the theme picker** — only `Ctrl+g` is, and the
current reference now prints `Ctrl+g : first theme` correctly. Note that
`Esc` is bound **twice**: in the picker's *filter* mode it leaves the
filter (`:1452-1456`), but in the picker's *normal* mode it cancels the
whole picker and reverts the theme, exactly like `q` (`:1519-1530`).

In the picker's *filter* (insert) mode, `Esc` commits the typed filter
and returns to picker normal mode (`:1452-1456`), `j`/`k` still move
between themes (`:1457-1480`), `Backspace` edits the filter
(`:1481-1488`), printable characters append to it (`:1489-1494`), and
`Enter` saves and applies the theme (`:1495-1510`).

### Variable prompt (`src/ui/variables.rs`)

A separate modal (declared at `src/ui/mod.rs:12`, re-exported at `:17`)
that opens after a snippet with variables is selected. It is modal with
INS/NOR modes and **starts in INS** (`src/ui/variables.rs:261`).

Insert mode (`handle_insert_key`, `src/ui/variables.rs:505-591`):

| Key | Action | Site |
|-----|--------|------|
| printable characters | insert at the cursor | `:576-586` |
| `←` / `→` | move the cursor within the field | `:561-570` |
| `↑` / `↓` | move between variables | `:517-543` |
| `Tab` | next variable (wraps) | `:544-550` |
| `Ctrl+d` | next variable (clamps) | `:551-555` |
| `Ctrl+u` | previous variable (clamps) | `:556-560` |
| `Backspace` | delete the character before the cursor | `:571-575` |
| `Enter` | save the values | `:587` |
| `Esc` | switch to normal mode | `:514-516` |

Normal mode (`handle_normal_key`, `src/ui/variables.rs:593+`):

| Key | Action | Site |
|-----|--------|------|
| `h` / `←` | move the cursor left | `:625-629` |
| `l` / `→` | move the cursor right | `:630-634` |
| `0` / `$` | move to the start / end of the field | `:635-644` |
| `j` / `↓` | next variable | `:655-669` |
| `k` / `↑` | previous variable | `:670-681` |
| `Tab` | next variable (wraps) | `:682` |
| `x` / `Delete` | delete the character at the cursor | `:645-649` |
| `Backspace` | delete the character before the cursor | `:650-654` |
| `a` / `A` / `I` | insert mode (after / at end / at start) | `:607-624` |
| `d` | toggle the default-value hint | `:689-691` |
| `Enter` | save the values | `:692` (the loop breaks at `:467-469`) |
| `q` | back to the snippet selector (**not** quit) | `:603` |
| `Ctrl+c` | exit the program | `:449-452` |

## The visual-range multi-select copy is not fully audited

When `y` is pressed in visual mode, the TUI copies the **commands** of
every row in the range — each passed through `strip_escape_sequences` —
joined with `\n` (`src/ui/mod.rs:1717-1723`).

The copy goes through a **direct `clipboard::copy_to_clipboard_auto`
call** (`src/ui/mod.rs:1723`), which **bypasses
`commands::clip_cmd::copy_to_clipboard`** — the single implementation for
snippet copies that additionally:

- writes an audit-log entry via `crate::logging::audit_log("copy", snippet, None)`, and
- updates the usage index via `UsageIndex::record_use(&snippet.id)`.

Two consequences:

1. **No usage-index entry** is recorded for a visual-range copy.
2. **Only the first row of the range is audit-logged** — the audit call
   targets `filtered.get(start)` (`src/ui/mod.rs:1739-1750`), so the
   remaining rows in the range are copied without an audit entry.

This is the same wording used in [cron_cmd.md](cron_cmd.md), which
documents the other direct `copy_to_clipboard_auto` call site
(`src/commands/cron_cmd.rs:88`) — that one has **no** snippet to
attribute an audit entry to and therefore logs nothing at all.

## Mutation vs read-only

Read-only (trivially): stdout only. No gate, no lock, no state.

## Tokio runtime

None. `snp keybindings` never touches the global `RUNTIME`
(`src/main.rs:29-35`).

Startup policy: `Commands::Keybindings` uses
`StartupRecoveryPolicy::SuppressConfiguration` with
`StartupServices::Logging` (`src/main.rs:1067-1071`).

## Auto-sync trigger

None. No runtime, no sync, no notification.

## Error / exit mapping

Infallible `Ok(())`. The only failure mode is a broken stdout pipe
(`println!` panic semantics, as for all print-only commands). Exit 0 on
success.

## Key Files

| Path | Role |
|------|------|
| `src/commands/keybindings_cmd.rs` | The 79-line reference text |
| `src/ui/mod.rs` | The snippet-list TUI — normal/insert/theme-picker bindings |
| `src/ui/variables.rs` | The variable prompt — its own INS/NOR bindings |
| `src/clipboard.rs` | `copy_to_clipboard_auto` — the direct copy path |
| `src/commands/clip_cmd.rs:40-49` | `copy_to_clipboard` — the auditing path that is bypassed |
| `src/logging.rs` | `audit_log` |
| `src/main.rs:131-133`, `:737-738` | Clap wiring and dispatch |

## Invariants

- **This file is a manual mirror of `src/ui/`** — any TUI binding change
  must update both, or the reference lies. There is no compile-time
  check linking them, and real drift has been found (see above).
- **`Esc` is explicitly a no-op at the top level** — quitting uses `q`.
- **`q` inside the variable prompt returns to the selector**, it does not
  quit.
- **Keep the output stable and greppable** — tests and users match on the
  listed keys.
- **`v` / `V` are normal-mode only**, and are ignored on an empty list.

## Maintenance contract

When a binding changes in `src/ui/mod.rs` or `src/ui/variables.rs`,
update this command in the same PR:

1. Add/remove the line under the matching mode heading, keeping the
   `key : action` two-space format so the output stays greppable.
2. Keep the four headings (Normal / Insert / Theme Picker / Variable
   Prompt) in this order — onboarding docs link to them positionally.
3. If a new modal is added to the TUI, add a fifth section rather than
   folding its keys into an existing one.
4. **Re-read the `match key.code` arms in the TUI rather than editing
   from memory** — the drift above came from editing from memory.

## Gotchas

- **Five divergences between the printed text and the TUI are live right
  now** (visual-mode range copy, missing normal-mode `Ctrl+C`, missing
  normal-mode `Enter`, the theme picker's `Esc`-cancels, and insert-mode
  `/`). The TUI is the source of truth — see the table above.
- **`snp keybindings` is not a machine-readable contract** — it is prose
  in `println!` form, so it cannot be validated automatically.
- **This is the only place the full interactive binding set is
  enumerated.** `architecture/tui.md` and `architecture/ui.md` describe
  the event loop and rendering and defer the key tables here — which is
  exactly why the drift went unnoticed.
