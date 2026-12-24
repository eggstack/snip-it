# TUI Selector (`src/ui/` event loop)

[← Back to Overview](overview.md)

## Overview

The interactive snippet selector is a single-loop, event-driven TUI built on
`ratatui` 0.30 + `crossterm` 0.29 (`src/ui/mod.rs`, `select_snippet_inner`).
It owns fuzzy filtering (`SkimMatcherV2`), keyboard/mouse navigation, sort
mode, the visual-range multi-select, the delete-confirmation dialog, and the
theme-picker overlay. It never touches the library file directly — the only
destructive signal it can emit is `SnippetSelection::Delete`, which the caller
honours through a tombstone.

This doc covers the selector loop only. Appearance and syntax colouring live
in [ui.md](ui.md); the variable-prompt dialog it opens lives in
`src/ui/variables.rs` and is described in [Variable prompt flow](#variable-prompt-flow-srcuivariablesrs)
below; deterministic non-interactive resolution lives in
[selector.md](selector.md); clipboard mechanics in [clipboard.md](clipboard.md).

## Entry points and public surface

| Item | Location | Purpose |
|------|----------|---------|
| `SnippetListParams` | `src/ui/mod.rs:614` | Borrowed view of the library (descriptions, commands, tags, folders, favorites, `snippets`, `original_indices`, `sort_opts`, `usage`, `is_search`, `initial_filter`, `allow_delete`) |
| `SnippetSelection` | `src/ui/mod.rs:631` | `Selected(usize, Option<String>)` / `Copied` / `Delete(usize)` / `Cancelled` |
| `select_snippet` | `src/ui/mod.rs:642` | Public wrapper; tty guard, then `select_snippet_inner` (`src/ui/mod.rs:683`) |
| `run_snippet_selection` | `src/commands/mod.rs:486` | Sole caller of `select_snippet`; loads library + usage, loops the TUI, handles `Delete`/`Copied`/sync |
| Re-exports | `src/ui/mod.rs:16-17` | `pub use theme::get_theme;` and `pub use variables::{VariablePromptResult, prompt_variables};` |

The real signatures:

```rust
// src/ui/mod.rs:642
pub fn select_snippet(params: SnippetListParams) -> io::Result<Option<SnippetSelection>>;

// src/ui/mod.rs:631
pub enum SnippetSelection {
    Selected(usize, Option<String>),
    Copied,
    Delete(usize),
    Cancelled,
}
```

`select_snippet` has exactly one call site (`src/commands/mod.rs:602`). Nothing
else in the tree constructs `SnippetListParams`, so the TUI's inputs are fully
determined by `run_snippet_selection`.

### Re-export contract

`src/ui/mod.rs:16-17` re-exports **exactly two** items: `theme::get_theme` and
`variables::{VariablePromptResult, prompt_variables}`. `src/ui/mod.rs` also
re-exports `get_terminate` (`src/ui/mod.rs:62`) and the `SnippetListParams` /
`SnippetSelection` types.

`src/commands/mod.rs` (`load_snippets` / `save_snippets` /
`run_snippet_selection`) and `src/ui/mod.rs` re-exports affect **all** TUI
commands (`run`, `clip`, `search`, `select`). Widening or renaming this
surface is a breaking change for every caller; extend inside
`theme.rs` / `variables.rs` instead.

## Terminal lifecycle

### Setup

1. **tty guard** (`src/ui/mod.rs:642-657`) — `select_snippet` returns
   `io::ErrorKind::Unsupported` unless *both* stdin and stdout are terminals.
   Without this guard `ratatui::init()` panics and the process aborts with
   `SIGABRT` (exit 134) on piped stdio. The error text points at
   `snp get --query <text> --field command` and `snp list --json` as the
   non-interactive spellings. Added in commit `2aaae33`
   ("Make README quickstart-first and fix what it got wrong"); covered by
   `tests/tui_requires_terminal.rs`.
2. **Mouse capture** (`src/ui/mod.rs:700-707`) — `EnableMouseCapture` is
   best-effort: failure logs a warning and continues without mouse support
   (headless SSH).
3. **`ratatui::init()`** (`src/ui/mod.rs:706`) — in ratatui 0.30.2 this
   enables raw mode, enters the alternate screen buffer, and installs a panic
   hook that chains to the previously installed one.
4. **`TerminalGuard`** (`src/ui/mod.rs:42-53`) — its `Drop` disables mouse
   capture (warn-only) and calls `ratatui::restore()`, which disables raw mode
   and leaves the alternate screen. The guard is bound immediately after
   `init()` (`src/ui/mod.rs:706`), so every early return and every panic
   unwinds through it.

### Teardown

| Path | Behaviour |
|------|-----------|
| Normal exit | `TerminalGuard::drop` → `DisableMouseCapture` + `ratatui::restore()` |
| Panic | The same `Drop` runs during unwind, *and* ratatui's own panic hook restores the terminal before delegating to snip-it's hook |
| Process panic | `src/logging.rs:263-284` `setup_panic_handler` explicitly disables mouse capture and calls `ratatui::restore()` before logging and flushing |
| SIGINT / SIGTERM | `TERMINATE` is set by the `signal_hook` handler registered in `src/main.rs:61-70`; the loop breaks and returns `SnippetSelection::Cancelled` (`src/ui/mod.rs:790-792`, `src/ui/mod.rs:2037-2038`) |

`TERMINATE` is a process-global `LazyLock<Arc<AtomicBool>>`
(`src/ui/mod.rs:62-64`); `get_terminate()` (`src/ui/mod.rs:62`) hands the same
handle to `src/main.rs` and to `src/ui/variables.rs:262`.

## The event loop

`select_snippet_inner` (`src/ui/mod.rs:683-2051`) is a single `loop` whose
body is, in order:

1. **Termination check** (`:790-792`) — `TERMINATE.load(...)` → break.
2. **Copy-message expiry** (`:794-800`) — the "N snippets copied" banner is
   dropped after 3 s and the frame is marked dirty.
3. **Lazy theme-picker init** (`:802-830`) — the picker only builds a
   `ThemeManager` on first use; the snapshot `theme_picker_original` is taken
   here so cancel can restore even when nothing was ever persisted. If init
   fails, the picker is abandoned with a warning and the loop degrades to the
   plain selector (`:808-815`).
4. **Re-highlight on theme change** (`:832-836`) — `pending_rehighlight`
   clears the whole `highlighted_commands` cache (`fill_with(|| None)`).
5. **Theme-filter debounce** (`:719-741`) — 100 ms
   (`THEME_DEBOUNCE_MS`, `:749`); the picker's name filter is fuzzy-matched
   with the same `MATCHER` (`:66`).
6. **Snippet-filter recompute** (`:743-805`) — 35 ms
   (`FILTER_DEBOUNCE_MS`, `:755`). Clearing the filter recomputes
   *immediately* so stale rows never linger (`:864-870`).
7. **Layout computation** (`:893-914`) — terminal size, list area, and the
   visible-row window are recomputed every frame.
8. **Draw** (`:829-1265`) — only when `needs_redraw` is set (`:915-916`).
9. **Highlight warm-up** (`:1357-1368`) — only when no input is pending
   (`event::poll(0)`) and only for the visible rows, under a 2 ms budget
   (`HIGHLIGHT_WARM_BUDGET`, `:756`).
10. **Event poll** (`:1375-1385`) — `event::poll(timeout)` then
    `event::read()` (`:1385`), handling mouse, key, and resize events.

### Redraw strategy

Rendering is **pull-based and dirty-flagged**, not continuous:

- `needs_redraw` (`src/ui/mod.rs:786`) is set by the filter recompute
  (`:888`), theme changes (`:826`, `:828`), copy-message expiry (`:799`),
  mouse events (`:1388`), and terminal resize (`:2027-2028`).
- `terminal.draw(...)` runs only when the flag is set (`:915-937`).
- The draw closure snapshots the theme once via `get_theme()`; the draw path
  performs no I/O and no locking beyond that single read-lock.
- `next_event_poll_timeout` (`src/ui/mod.rs:426-442`) computes the poll
  deadline as the minimum of the pending filter and theme debounce windows,
  falling back to 200 ms when nothing is pending (`src/ui/mod.rs:441`). The loop therefore
  wakes exactly when the next scheduled recompute is due.
- If the terminal is smaller than 10×10 the frame is replaced by an error
  paragraph (`:939-945`).
- Draw errors are logged, not propagated (`:1353-1355`).

### Lazy caches

`highlighted_commands: Vec<Option<Line<'static>>>` and
`snippet_previews: Vec<Option<SnippetPreview>>` are allocated once
(`src/ui/mod.rs:711-712`) and filled on demand, so a large library pays no
syntax-highlighting cost before the first frame. `command_line_for_display`
(`src/ui/mod.rs:444-458`) returns the cached line or falls back to unstyled text;
`warm_visible_highlights` (`:460-486`) fills the cache under the frame
budget.

## Fuzzy matching (`SkimMatcherV2`)

- `MATCHER: LazyLock<SkimMatcherV2>` (`src/ui/mod.rs:66`) — one shared
  matcher, never reconstructed.
- `FilterRequest` (`src/ui/mod.rs:69-73`) carries `text`, `text_lower`, and
  `include_tags`. `current_filter_request` (`:87-111`) picks the main filter
  text or the tag-filter text depending on `tag_filter_mode`, and sets
  `include_tags` when the tag filter is active.
- `rebuild_filter_candidates` (`:138-171`):
  - exact match of the lowercased display string → `Some(i64::MAX)` (`:157-159`);
  - tag substring match → `Some(i64::MAX)` (`:160-163`);
  - otherwise `MATCHER.fuzzy_match(display, &request.text)` (`:167-168`);
  - out-of-range indices are skipped, never panicked on (`:154-156`).
- **Incremental narrowing**: `FilterRequest::can_narrow_from` (`:80-84`)
  requires the previous text to be non-empty, the tag scope to be unchanged,
  and the new text to *extend* the old one. When it holds, the previous
  candidate set is reused as the scan source (`:336-344`); otherwise the
  filter rescans every row (`:345-354`).
- **Debounce helpers**: `debounce_elapsed` (`:293-295`),
  `pending_debounce_timeout` (`:412-424`),
  `filter_request_would_narrow` (`:113-121`),
  `filter_update_deadline_for_insert` (`:123-136`).

### How this differs from `selector::searchable_text`

The TUI does **not** use the canonical search-text builder. The two surfaces
have different corpora and different scoring:

| | TUI filter (`src/ui/mod.rs:762-772`) | `selector::searchable_text` (`src/selector.rs:142`) |
|---|---|---|
| Description | included, as `"[desc]: cmd"` | included, plain |
| Command | included, same string | included, plain |
| Tags | **separate** channel: `tags.join("\n").to_lowercase()`, matched by **substring only**, and only when `include_tags` is set | joined into one string and **fuzzy-scored** when `include_tags` (`SearchFields::fuzzy_default()`, `src/selector.rs:117-119`) |
| Output / notes | never searched | searchable only with `SearchFields::with_output()` (`src/selector.rs:122-127`) |
| Folders, favorite, sync metadata, credentials | never searched | never searched |
| Scoring | `SkimMatcherV2` over the display string; exact display and tag hits are pinned to `i64::MAX` | `SkimMatcherV2` over the canonical text |

Consequences:

- The parity contract that binds `snp get --query`, `snp list --filter`, and
  MCP `snippets_search` to one function does **not** include the TUI. See
  [selector.md](selector.md) and `.skills/selector-and-search-parity.md`.
- `snp search` opens this TUI (`src/commands/search_cmd.rs:58-74`), so its
  `--filter` is a *client-side* filter over the already-loaded library, not
  the canonical query path. The canonical path is `snp get --query`.
- The TUI matches a tag when tag-filter mode is active (`src/ui/mod.rs:109`)
  or any tag-filter text is present; tags are matched by substring rather than
  fuzzy score (`src/ui/mod.rs:160-168`).

### Sort order

`sort_filtered_indices` (`src/ui/mod.rs:173-291`) is a no-op fast path when
the sort mode is `None`, no filter is active, and favorites-first is off
(`src/ui/mod.rs:183-185`). Otherwise the comparator layers:

1. **Favorites group** (`src/ui/mod.rs:189-196`) — an orthogonal grouping
   modifier, not a sort mode; enabled by the `SortOptions` value passed into
   the selector (`src/ui/mod.rs:198-203`).
2. **Fuzzy score** (`src/ui/mod.rs:198-203`) — descending; scored rows sort
   above unscored rows.
3. **Explicit mode** (`src/ui/mod.rs:206-265`) — `Newest` / `Oldest` on
   `updated_at` (descending / ascending, index tiebreak), `LastUsed` on
   `usage.last_used_at` (missing values last), `MostUsed` on `use_count` then
   `last_used_at`.
4. **Secondary key** (`src/ui/mod.rs:267-281`) — `AlphaAsc` / `AlphaDesc` on
   the lowercased display string, `Command` on the lowercased command text.

### `--sort` mapping

| CLI (`crate::sort::SnippetSort`) | `SortMode` | Ordered by |
|---|---|---|
| `Relevance` | `None` (`src/ui/mod.rs:669`) | Fuzzy score only |
| `Recent` | `Newest` (`src/ui/mod.rs:670`) | `updated_at` desc |
| `LastUsed` | `LastUsed` (`src/ui/mod.rs:671`) | `usage.last_used_at` desc, missing last |
| `MostUsed` | `MostUsed` (`src/ui/mod.rs:672`) | `use_count` desc, then `last_used_at` desc |
| `Description` | `AlphaAsc` (`src/ui/mod.rs:673`) | Lowercased `[desc]: cmd` display |
| `Command` | `Command` (`src/ui/mod.rs:674`) | Lowercased command text — **initial-only** |

`SortMode::Command` (`src/ui/state.rs:13-15`) is never produced by the
interactive toggles; it can only arrive via `--sort command`.

## Selection state machine

### Types (`src/ui/state.rs`)

| Type | Location | Notes |
|------|----------|-------|
| `SortMode` | `src/ui/state.rs:4-16` | `None` (default), `Newest`, `Oldest`, `AlphaAsc`, `AlphaDesc`, `LastUsed`, `MostUsed`, `Command` |
| `SelectState` | `src/ui/state.rs:19-22` | `selected` + `scroll_state`; `update` clamps on filter shrink (`src/ui/state.rs:32-42`); `move_up` saturates (`src/ui/state.rs:44-46`), `move_down` bounds-checks (`src/ui/state.rs:48-52`), `move_to_top`/`move_to_bottom` (`src/ui/state.rs:58-60`) |
| `FilterState` | `src/ui/state.rs:63-67` | `sort_mode` + `tag_filter_text`; `toggle_sort_new`/`_old`/`_alpha`/`_alpha_rev` (`src/ui/state.rs:69-98`) each cycle back to `None`; there are no last-used or most-used toggle methods |
| `is_ctrl_key` | `src/ui/state.rs:100-105` | Ctrl-combination predicate used by paging and quit keys |

`SelectState`, `FilterState`, and `SortMode` are `pub(super)` — they are
internal to the `ui` module and are **not** part of the public surface.

### Modes

The loop has five mutually exclusive interaction modes, checked in this order:

| Mode | Flag | Entered by | Left by |
|------|------|-----------|-----------|
| Theme picker | `theme_picker_mode` (`src/ui/mod.rs:734`) | `e` in normal mode (`src/ui/mod.rs:2017-2020`) | `Enter` (commit), `e`/`q`/`Esc` (cancel) |
| Delete confirmation | `delete_confirmation` (`src/ui/mod.rs:726`) | `d` in normal mode when `allow_delete` (`src/ui/mod.rs:1915-1921`) | `y` confirms (`src/ui/mod.rs:1655-1661`); **any other key cancels** |
| Visual range | `visual_mode` (`src/ui/mod.rs:727`) | `v` (`src/ui/mod.rs:1669-1681`) or `V` (`src/ui/mod.rs:1683-1693`) in normal mode | `y` (copy), `Esc` (`src/ui/mod.rs:1678-1680`) |
| Insert | `insert_mode` (`src/ui/mod.rs:721`, **default**) | `i` (`src/ui/mod.rs:1884-1887`), `/` (`src/ui/mod.rs:2007-2013`) | `Esc` (`src/ui/mod.rs:1793-1811`) |
| Normal | `insert_mode == false` | `Esc` from insert mode | `i` / `/` |

The delete-confirmation and theme-picker branches are checked *before* the
visual-mode branch, so they take precedence.

`Esc` in normal mode is a **no-op** (`src/ui/mod.rs:2014-2016`); `q` and
`Ctrl+C` quit.

### Exit mapping

| Condition | Result |
|-----------|--------|
| `TERMINATE` set | `SnippetSelection::Cancelled` (`src/ui/mod.rs:59-60`, `:2037-2038`) |
| `filtered.is_empty()` | `Ok(None)` (`src/ui/mod.rs:2040-2042`) — the caller treats `None` as cancelled (`src/commands/mod.rs:659-662`) |
| `sel.selected < filtered.len()` | `SnippetSelection::Selected(filtered[sel.selected], should_copy)` (`src/ui/mod.rs:2044-2047`) |
| otherwise (`q` / `Ctrl+C` set `selected = filtered.len()`) | `SnippetSelection::Cancelled` (`src/ui/mod.rs:2048-2050`) |

## Keyboard map

Keys are handled in this precedence order: theme picker → delete confirmation
→ `Ctrl+C` → visual-mode entry (`v`/`V`) → visual-mode `Esc` → visual-mode
body → paging → insert mode → normal mode.

### Global

| Key | Action | Location |
|-----|--------|----------|
| `Ctrl+C` | Set `selected = filtered.len()` → cancel | `src/ui/mod.rs:1647-1650` |
| `Ctrl+f` / `Ctrl+d` / `PageDown` | Page down 10 rows | `src/ui/mod.rs:1778-1783` |
| `Ctrl+b` / `Ctrl+u` / `PageUp` | Page up 10 rows | `src/ui/mod.rs:1786-1790` |
| `Tab` | Toggle list display mode (`0` = command only, `1` = `[description]` + command) | `src/ui/mod.rs:1853-1855`, `src/ui/mod.rs:1922-1924` |

Paging is applied **before** the insert/normal split, so it works in both
modes.

### Insert mode (default)

| Key | Action | Location |
|-----|--------|----------|
| printable chars | Append to `input_text` *and* `filter` | `src/ui/mod.rs:1832-1840` |
| `Backspace` | Pop the last char; jump the cursor to the top | `src/ui/mod.rs:1834-1846` |
| `↑` / `↓` | Move the selection | `src/ui/mod.rs:1796-1799` |
| `Enter` | Leave the loop with the current selection | `src/ui/mod.rs:1817-1832` |
| `Esc` | Commit `input_text` to `filter` and switch to normal mode | `src/ui/mod.rs:1778-1794` |
| `Esc` with empty input | Clear the filter and switch to normal mode | `src/ui/mod.rs:1805-1811` |
| `Esc` in tag-filter mode | Leave tag-filter mode | `src/ui/mod.rs:1778-1781` |

In insert mode every printable character is inserted — including `j`, `k`,
`d`, `y`, `v`, `V`, `t`, `n`, `o`, `a`, `z`, `x`, `c`, `e`. The destructive
and mode-switching keys are **normal-mode only**.

### Normal mode

| Key | Action | Location |
|-----|--------|----------|
| `h` / `←` | Move up | `src/ui/mod.rs:1950-1952` |
| `j` / `↓` | Move down | `src/ui/mod.rs:1953-1957` |
| `k` / `↑` | Move up | `src/ui/mod.rs:1958-1960` |
| `l` / `→` | Move down | `src/ui/mod.rs:1961-1965` |
| `Ctrl+g` | Jump to top | `src/ui/mod.rs:1925-1928` |
| `g` `g` | Jump to top, 500 ms window (`GG_TIMEOUT_MS`, `src/ui/mod.rs:732`) | `src/ui/mod.rs:1929-1949` |
| `G` | Jump to bottom | `src/ui/mod.rs:1949` |
| `Enter` | Leave the loop with the current selection | `src/ui/mod.rs:1867-1883` |
| `i` | Enter insert mode (pre-fills `input_text` from `filter`) | `src/ui/mod.rs:1884-1887` |
| `y` | Copy the highlighted snippet's **description** into `should_copy` and leave the loop | `src/ui/mod.rs:1888-1914` |
| `d` | Arm delete confirmation (only when `allow_delete`) | `src/ui/mod.rs:1915-1921` |
| `v` | Enter visual mode at the cursor | `src/ui/mod.rs:1655-1664` |
| `V` | Enter visual mode spanning to the last row | `src/ui/mod.rs:1666-1676` |
| `/` | Enter insert mode with the filter cleared | `src/ui/mod.rs:2007-2013` |
| `t` | Toggle tag-filter mode | `src/ui/mod.rs:2017-2023` |
| `n` / `o` | Sort newest / oldest | `src/ui/mod.rs:1966-1991` |
| `a` / `z` | Sort a-z / z-a | `src/ui/mod.rs:1980-1991` |
| `x` / `c` | Clear filter, tag filter, and tag-filter mode | `src/ui/mod.rs:1992-1998` |
| `e` | Open the theme picker | `src/ui/mod.rs:2017-2021` |
| `q` | Cancel | `src/ui/mod.rs:1863-1866` |
| `Esc` | No-op | `src/ui/mod.rs:2014-2016` |

The four sort keys (`n`, `o`, `a`, `z`) clear `visual_mode` first, because
sorting reindexes `filtered` and a stale visual anchor would select the wrong
range (`src/ui/mod.rs:1966-1991`).

### Visual mode

| Key | Action | Location |
|-----|--------|----------|
| `j` / `↓` | Extend the range downward | `src/ui/mod.rs:1685-1695` |
| `k` / `↑` | Extend the range upward | `src/ui/mod.rs:1696-1703` |
| `y` | Copy the range (see below) | `src/ui/mod.rs:1704-1754` |
| `Esc` | Leave visual mode without copying | `src/ui/mod.rs:1678-1680` |

`v` and `V` are ignored on an empty list (`src/ui/mod.rs:1655-1659`, `src/ui/mod.rs:1666-1670`).

### Theme picker

| Key | Action | Location |
|-----|--------|----------|
| `i` | Filter themes by name (picker insert mode) | `src/ui/mod.rs:1515-1518` |
| `j` / `↓` | Next theme, live preview | `src/ui/mod.rs:1559-1571` |
| `k` / `↑` | Previous theme, live preview | `src/ui/mod.rs:1572-1582` |
| `Ctrl+g` | First theme | `src/ui/mod.rs:1583-1593` |
| `G` | Last theme | `src/ui/mod.rs:1594-1604` |
| `Ctrl+d` / `PageDown` | Page down 10 | `src/ui/mod.rs:1605-1618` |
| `Ctrl+u` / `PageUp` | Page up 10 | `src/ui/mod.rs:1619-1631` |
| `Enter` | Persist the selection to `themes.toml` | `src/ui/mod.rs:1495-1510`, `src/ui/mod.rs:1543-1558` |
| `e` / `q` / `Esc` | Cancel and restore the pre-picker theme | `src/ui/mod.rs:1519-1542`, `src/ui/mod.rs:1452-1456` |

In the picker's **insert** mode `Esc` returns to the picker's normal mode
(`src/ui/mod.rs:1452-1456`); in the picker's **normal** mode `Esc` cancels
the picker entirely (`src/ui/mod.rs:1519-1530`).

### Mouse

| Event | Action | Location |
|-------|--------|----------|
| Scroll down / up | Move the selection | `src/ui/mod.rs:1389-1398` |
| Left click on a row | Select it | `src/ui/mod.rs:1411-1426`, `src/ui/mod.rs:1425-1432` |
| Double click (≤ 500 ms, `DOUBLE_CLICK_DURATION_MS`, `src/ui/mod.rs:760`) | Select and run | `src/ui/mod.rs:1424-1426` |

Clicks outside the list reset the double-click state (`src/ui/mod.rs:1432-1435`).

### Drift with `src/commands/keybindings_cmd.rs`

`src/commands/keybindings_cmd.rs` (85 lines) prints a static reference for the
same keymap. It is **documentation-as-code with no link to the loop** — the
strings are hand-written `println!`s, so the two can and do drift. Known
divergences at the time of writing:

| `keybindings_cmd.rs` claim | Reality |
|---|---|
| `y` : "copy and quit" (`src/commands/keybindings_cmd.rs:23`) | Correct for normal mode (`src/ui/mod.rs:1888-1914`); the separate **visual**-mode `y` (range copy) is undocumented |
| No mention of `Ctrl+C` in the selector's Normal Mode block (`src/commands/keybindings_cmd.rs:10-36`) | `Ctrl+C` cancels (`src/ui/mod.rs:1647-1650`); the file mentions `Ctrl+c` only in the Variable Prompt section (`src/commands/keybindings_cmd.rs:83`) |
| No mention of `Enter` in the selector's Normal Mode block (`src/commands/keybindings_cmd.rs:10-36`) | `Enter` leaves the loop with the current selection (`src/ui/mod.rs:1867-1883`) |
| Theme Picker cancel is `e/q` only (`src/commands/keybindings_cmd.rs:56`) | The picker's **normal** mode also cancels on `Esc` (`src/ui/mod.rs:1519-1530`); the file documents `Esc` only as "leave filter" (`src/commands/keybindings_cmd.rs:57`) |

Earlier divergences have since been fixed upstream: the reference now states
that the selector starts in insert mode (`src/commands/keybindings_cmd.rs:7`),
that `j`/`k` are literal in insert mode (`src/commands/keybindings_cmd.rs:39`),
that `Tab` toggles the list display mode (`src/commands/keybindings_cmd.rs:36`,
`src/commands/keybindings_cmd.rs:44`), and that the picker jumps to the first
theme with `Ctrl+g` (`src/commands/keybindings_cmd.rs:53`).

Also note the theme picker's filter input cannot contain `j` or `k`: the
`Char('j')` / `Char('k')` arms (`src/ui/mod.rs:1457-1480`,
`src/ui/mod.rs:1470-1480`) precede the catch-all `Char(c)` arm
(`src/ui/mod.rs:1489-1494`), so those characters navigate instead of being typed.

When changing the keymap, update both `src/ui/mod.rs` and
`src/commands/keybindings_cmd.rs`; see
[commands/keybindings_cmd.md](commands/keybindings_cmd.md).

## Visual-range multi-select

Entering visual mode records `visual_start` / `visual_end` as indices into
the *filtered* list (`src/ui/mod.rs:1660-1663`, `src/ui/mod.rs:1688-1693`).
`j`/`k` extend the range symmetrically (`src/ui/mod.rs:1685-1702`).

Pressing `y` in visual mode (`src/ui/mod.rs:1704-1754`):

1. Computes `start = min(visual_start, visual_end)` and
   `end = max(visual_start, visual_end)`, both clamped to the list
   (`src/ui/mod.rs:1712-1719`).
2. Collects **`strip_escape_sequences(&commands[*idx])`** for every row in the
   range (`src/ui/mod.rs:1716-1721`) — the copied text is the **command**, not
   the description. Rows are joined with `\n` (`src/ui/mod.rs:1722`).
3. Copies via **`clipboard::copy_to_clipboard_auto`** called **directly**
   (`:1723`) — this bypasses `copy_to_clipboard()` in `src/commands/clip_cmd.rs`,
   which is the documented single funnel for clipboard side effects. This is
   one of exactly **two** direct call sites in the tree; the other is
   `src/commands/cron_cmd.rs:88`.
4. **Audits only the first snippet in the range**: `filtered.get(start)`
   (`src/ui/mod.rs:1738`) is logged with `crate::logging::audit_log("copy", …)` (`src/ui/mod.rs:1741`).
   The remaining rows of the range are copied but never audit-logged.
5. Sets the "N snippets copied" banner (`src/ui/mod.rs:1725-1728`, shown for 3 s).
6. Leaves visual mode and — outside `is_search` — returns
   `SnippetSelection::Copied` directly (`:1751-1753`).

The `Copied` outcome is treated by the caller as "already processed": it ends
the loop without re-invoking `process_fn` (`src/commands/mod.rs:635-638`).

## Variable prompt flow (`src/ui/variables.rs`)

`src/ui/variables.rs` (1579 lines) owns the modal prompt for `<name>` and
`<name=default>` placeholders. It is a **different module** from
`src/utils/variables.rs` (1947 lines), which owns the parser and expander —
the two share names but not responsibilities:

| Module | Owns |
|---|---|
| `src/utils/variables.rs` | `parse_variables()` (`:293`), `parse_variables_diagnostics()` (`:331`), `expand_command()` (`:638`), `strip_escape_sequences()` (`:63`), `extract_variables_for_display()` (`:506`), `has_unmatched_angle_bracket()` (`:521`), and the `Variable` / `VariableKind` types (`:49`, `:35`) |
| `src/ui/variables.rs` | The modal dialog: `prompt_variables()` (`:78`), `prompt_variables_inner()` (`:211`), `Field` (`:88`), `PromptField` (`:156`), `VariablePromptResult` (`:56`) |

### Detection and substitution

1. `expand_snippet_command` (`src/commands/mod.rs:403-422`) calls
   `parse_variables(&snippet.command)` (`:407`).
2. With no variables, the command is returned with escape sequences stripped
   (`src/commands/mod.rs:408-412`) — no prompt is shown.
3. Otherwise `ui::prompt_variables(vars)` runs the modal dialog (`src/commands/mod.rs:414`).
4. On `VariablePromptResult::Values(values)`, `crate::utils::expand_command(&snippet.command, &values)`
   substitutes the values (`src/commands/mod.rs:418-420`).

`expand_command` uses a **second, independent scanner** alongside the token
extractor. If the two ever disagree about one token, the cursor is
**resynchronized** onto the next token with the same content
(`src/utils/variables.rs:714-734`, added in commit `8d5c209`), so a single
disagreement stays local instead of silently breaking every later variable
in the command.

### The dialog

- `prompt_variables` returns `Skip` immediately for an empty variable list
  (`src/ui/variables.rs:79-81`).
- `prompt_variables_inner` refuses to run without a terminal
  (`:211-217`, `io::ErrorKind::NotConnected`).
- Variables are **deduplicated by name**; one field is prompted per unique
  name and the value is reused for every occurrence (`:219-233`).
- `VariableKind::Choices` renders a choice selector; `Required` and
  `DefaultValue` render a text field (`:253-256`).
- The dialog has its own `TerminalGuard` (`:41-52`) mirroring the selector's
  restore guarantee, and its own `ratatui::init()` (`:235`).
- Two editing modes (module docs, `:6-16`): **INS** is the default and
  inserts every printable character literally (so `q` types "queue");
  **NOR** offers `h`/`l` cursor movement, `j`/`k` variable jumps, `d` to
  toggle the default hint, `q` to go back, `i` to return to INS. Only
  `Ctrl+C` (or a signal) exits the program (`:449-452`).
- The cursor is tracked per field as a **byte index on a char boundary**
  (`:191-208`), with dedicated `prev_char_boundary` / `next_char_boundary`
  helpers (`:191`, `:202`).

### Cancel semantics

`VariablePromptResult` (`:56-73`) distinguishes four outcomes, and callers
must not conflate them:

| Variant | Trigger | Caller behaviour |
|---|---|---|
| `Cancel` | `Ctrl+C` (`:449-452`) or the `TERMINATE` flag (`:59-60`) | `ExpandedCommand::Cancel` → the whole command exits (`src/commands/mod.rs:415`) |
| `Back` | `q` in normal mode of the prompt | `ExpandedCommand::Skip` → back to the snippet selector, nothing runs (`src/commands/mod.rs:416-417`) |
| `Skip` | Empty variable list (`:79-81`) | `ExpandedCommand::Skip` (`src/commands/mod.rs:415-417`) |
| `Values` | `Enter` in the prompt | The command is expanded and returned (`src/commands/mod.rs:418-420`) |

## Async integration (`Option<&Runtime>`)

The TUI itself is **synchronous**. Tokio enters only at the caller boundary:

- `run_snippet_selection` takes `runtime: Option<&tokio::runtime::Runtime>`
  (`src/commands/mod.rs:486-494`).
- When `do_sync` is true the runtime is **required**; `None` is a hard error
  ("sync requested but no runtime", `src/commands/mod.rs:543-549`). When
  `do_sync` is false the runtime is discarded and the value is `None`
  (`src/commands/mod.rs:359-365`).
- The CLI wires this through `runtime_for_sync(args.sync)` (`src/main.rs:46-47`;
  called at `src/main.rs:567`, `:592`, `:613`, `:634`, `:649`), so the global `RUNTIME`
  (`src/main.rs:29-35`) is only borrowed when `--sync` was requested.
- `select_cmd` passes `do_sync = false` and `runtime = None`
  (`src/commands/select_cmd.rs:96-99`).

The sync itself runs **after** the TUI has exited:

- After a successful delete (`src/commands/mod.rs:971-976`) or after a successful selection
  (`src/commands/mod.rs:664-670`), `run_explicit_sync(rt)` runs — it acquires the auto-sync
  execution lock, observes the pending generation, runs the default sync,
  and clears the pending marker only on success (`src/commands/mod.rs:430-445`).
- Without `--sync`, the mutation path instead notifies the auto-sync worker
  via `notify_mutation(SnippetDelete, User)` (`src/commands/mod.rs:977-982`).

No async runtime is created inside `src/ui/`. The detached auto-sync worker
uses its own current-thread runtime; see [auto_sync.md](auto_sync.md).

## Deleted-snippet filtering

The TUI never sees deleted snippets. Filtering happens one layer up, in
`get_snippet_data` (`src/commands/mod.rs:372-400`):

```rust
// src/commands/mod.rs:286-292
let filtered: Vec<_> = snippets
    .snippets
    .iter()
    .enumerate()
    .filter(|(_, s)| !s.deleted)
    .collect();
let original_indices: Vec<usize> = filtered.iter().map(|(i, _)| *i).collect();
```

The resulting `original_indices` is the TUI-index → library-index mapping.
`run_snippet_selection` rebuilds it on every loop iteration (`:486-511`) so
that a delete inside the TUI is reflected on the next pass, and it uses it to
translate the TUI's `Delete(idx)` back into a library index (`src/commands/mod.rs:622-628`).

Note that `original_indices` and `folders` are **destructured but unused**
inside the TUI (`src/ui/mod.rs:690`, `:555`); the mapping is maintained by the
caller, not by the selector. The TUI's own row indices are always indices
into the filtered array it was handed.

Deletion itself is a **tombstone**, not a removal: `mark_snippet_deleted`
(`src/commands/mod.rs:1027-1042`) sets `deleted = true` and bumps `updated_at`
past `now` so the tombstone survives a sync round-trip.

## Rendering layout

```text
┌─────────────────────────────────────┐
│ Filter Input Box (3 lines)          │  ← chunks[0], Constraint::Length(3)
├─────────────────────────────────────┤
│ Snippet List (scrollable)           │  ← chunks[1], Constraint::Min(3)
│ ★ ▶ <highlighted command>           │  ← ★ = favorite, ▶ = cursor row
│ ★   [description] <highlighted cmd> │  ← list_display_mode == 1 (Tab)
├─────────────────────────────────────┤
│ Preview Panel (6 lines)             │  ← chunks[2], Constraint::Length(6)
│ Preview: <description>              │
│ <command>                           │
│ Vars: name, host                    │
├─────────────────────────────────────┤
│ Status Bar (1 line)                 │  ← chunks[3], Constraint::Length(1)
│ [NOR] | i: insert | y: copy | ...  │
└─────────────────────────────────────┘
```

- The four-row layout is computed at `src/ui/mod.rs:895-906`.
- The cursor marker is `▶ `, suppressed when `is_search` is true
  (`:1225`); the favorite marker is `★ ` (`:1170-1171`).
- `list_display_mode` (`:723`) selects the row shape: `0` (default) renders
  the highlighted command alone, `1` prepends `[description] `
  (`:1173-1189`). `Tab` cycles between them (`src/ui/mod.rs:1853-1855`, `src/ui/mod.rs:1922-1924`).
- Rows inside an active visual range get the `selected_bg` background
  (`:1207-1213`); the cursor row carries the same background through the
  list's `highlight_style` (`:1220-1224`).
- The preview panel is rendered only when a row is selected (`:1234-1275`).
  `SnippetPreview` (`:499-526`) appends a `Vars: …` line and, when the
  command contains an unmatched `<`, a literal-`<` warning (`:502-510`).
- The status bar is mode-dependent (`:1281-1310`): the `d: delete` hint is
  appended only when `allow_delete` is set (`:1281`).

## `is_search` is currently unreachable

`SnippetListParams.is_search` (`src/ui/mod.rs:618`) selects a search-flavoured
presentation: no `▶ ` row marker (`:1225`), a different status-bar hint line
(`:1292-1299`), and no `Copied` early return (`:1751-1753`, `:1910-1912`). **The only
caller passes `is_search: false`** (`src/commands/mod.rs:606`), so every
`is_search == true` branch in the selector is currently dead code. Treat the
flag as a reserved hook, not a live mode.

## Key Files

| File | Subject |
|------|---------|
| `src/ui/mod.rs` (2077 lines) | Event loop, tty guard, terminal setup/teardown, fuzzy filter, sort, keymap, rendering |
| `src/ui/state.rs` (250 lines) | `SelectState`, `FilterState`, `SortMode`, `is_ctrl_key` |
| `src/ui/variables.rs` (1579 lines) | Modal variable prompt (`<name>` / `<name=default>`) |
| `src/ui/theme.rs` (1063 lines) | `Theme` palette, `ThemeManager`, active-theme resolution — see [ui.md](ui.md) |
| `src/ui/highlight.rs` (248 lines) | `highlight_command()` tokenizer — see [ui.md](ui.md) |
| `src/ui/_generated_bundled_themes.rs` (301 lines) | **Generated** bundled themes — see [ui.md](ui.md) |
| `src/commands/mod.rs:486-511` | `run_snippet_selection` — the bridge from commands to the TUI |
| `src/commands/mod.rs:372-400` | `get_snippet_data` — deleted filtering + index mapping |
| `src/commands/mod.rs:1027-1042` | `mark_snippet_deleted` — tombstone write |
| `src/commands/keybindings_cmd.rs` (85 lines) | Static keybinding reference that mirrors the loop (can drift) |
| `src/selector.rs:142-180` | `searchable_text` — the *canonical* search contract the TUI does **not** use |
| `src/utils/variables.rs` (1947 lines) | Variable parsing / expansion / escape stripping |
| `src/main.rs:55-76` | SIGINT/SIGTERM handler feeding `TERMINATE` |
| `src/logging.rs:264-272` | Panic hook that restores the terminal |

## Invariants

1. **The selector never writes the library file.** The only destructive
   output is `SnippetSelection::Delete`, and it is honoured exclusively
   through `mark_snippet_deleted` (tombstone preserved for sync, never a hard
   remove).
2. **`select_snippet` requires a real tty** (`src/ui/mod.rs:642`). A piped
   invocation must fail with an actionable error, never abort the process.
3. **The terminal is always restored.** `TerminalGuard` is bound directly
   after `ratatui::init()`; the panic hook repeats the restore.
4. **The TUI never mutates a snippet and never expands variables itself.**
   Expansion happens in `expand_snippet_command` after the loop exits.
5. **Deleted snippets are filtered before the TUI sees them**
   (`src/commands/mod.rs:375-378`); the selector has no delete-tombstone concept.
6. **`SortMode::Command` is initial-only.** Interactive toggles never produce
   it.
7. **An empty filter recomputes immediately**; non-empty edits debounce at
   35 ms.
8. **`Copied` is gated on `!is_search`**, so a `y` copy in a search-flavoured
   mode would set `should_copy` and leave the loop via `Selected(idx, Some(_))`
   instead. Delete-confirm is gated on `allow_delete`, not on `is_search`.
9. **`should_copy` carries the description, not the command**
   (`src/ui/mod.rs:1910`); only `copy_flag.is_some()` is meaningful to the
   caller (`src/commands/run_cmd.rs:355`).
10. **Visual-mode `y` copies commands, not descriptions**, and audit-logs only
    the first row of the range.
11. **The TUI is not part of the search-parity triple.** `snp get --query`,
    `snp list --filter`, and MCP `snippets_search` share
    `selector::searchable_text`; the TUI filter is a separate client-side
    corpus with different tag semantics.

## Gotchas

- **Visual-mode `y` bypasses the clipboard funnel.** It calls
  `clipboard::copy_to_clipboard_auto` directly (`src/ui/mod.rs:1723`), so it
  records no usage-index entry and does not go through
  `copy_to_clipboard()` in `src/commands/clip_cmd.rs:40`. Only
  `src/commands/cron_cmd.rs:88` does the same thing.
- **Visual-mode audit logging covers only the first snippet of the range.**
  `filtered.get(start)` (`:src/ui/mod.rs:1738`) is the sole audit-logged row.
- **Sorting invalidates an in-flight visual range.** The sort keys clear
  `visual_mode` for exactly this reason (`src/ui/mod.rs:1966-1991`); if you add a sort
  path, do the same.
- **`original_indices` is not used by the TUI.** It is the *caller's*
  index mapping (`src/commands/mod.rs:372-379`, `src/commands/mod.rs:611`). Reading it as a TUI
  invariant produces off-by-N bugs after a delete.
- **`j` and `k` are literal text in insert mode.** Any doc that claims
  vim-style navigation in insert mode is wrong.
- **The theme-picker filter cannot contain `j` or `k`** — those arms win
  over the catch-all `Char(c)` arm (`src/ui/mod.rs:1832-1842`, `src/ui/mod.rs:1489-1494`, `src/ui/mod.rs:576`).
- **Esc does not quit.** `Esc` in normal mode is a no-op (`src/ui/mod.rs:2014-2016`);
  `q` and `Ctrl+C` do.
- **Ctrl+C in normal mode is a cancel, not a copy.** It sets
  `sel.selected = filtered.len()` (`src/ui/mod.rs:1648`) so the loop exits as
  `Cancelled`.
- **The `y` key means two different things.** In normal mode it copies the
  description of one row and exits; in visual mode it copies the *commands*
  of a range and exits with `SnippetSelection::Copied`.
- **`is_search` is dead code today.** Do not use it to reason about current
  behaviour.
- **`Folder` data is passed in but unused** (`src/ui/mod.rs:690`); the
  selector shows folders nowhere.
- **`keybindings_cmd.rs` can drift from the loop.** It is a static
  `println!` block with no test tying it to `src/ui/mod.rs`.
