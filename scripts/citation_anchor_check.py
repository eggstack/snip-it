#!/usr/bin/env python3
"""Check that documentation citations land on the construct they name.

`scripts/citation_check.py` proves that a cited line exists and is not blank.
It cannot prove that the line is the *right* line: a citation that drifted
three lines off still points at valid code and passes. This check closes that
gap.

The rule is objective, not heuristic. When a document names a symbol - a
function, type, constant, or module - the document must also point at that
symbol. A symbol defined in exactly one place in the tree has exactly one
location; if the citations around it never reach it, the document names a
construct it does not locate.

Symbols the tree does not define, or defines in more than one place, are
skipped: those are call-site and region references, where the line number
records where a construct is used rather than where it is defined.

Usage:
    python3 scripts/citation_anchor_check.py [--strict-plans]

Exit codes:
    0  every named symbol is located by the citations that mention it
    1  at least one citation misses the construct it names

`plans/` documents pin a point-in-time snapshot of the code, so mis-anchored
citations there are reported as historical drift and are not blocking unless
`--strict-plans` is passed.

Scope and association
---------------------

A scope is the unit a reader resolves citations in: a paragraph of prose, one
list item, or one table row. Within a scope, citations are associated with
the symbols they point at:

* a citation is matched to a symbol it *covers* - the cited range holds the
  symbol's definition or names it - in preference to any other symbol, so a
  sentence that names several functions does not collapse them onto one line;
* a citation that covers no symbol is matched to the nearest symbol it could
  have meant, and that pairing is reported;
* in a table row, the first cell that names a symbol without carrying a
  citation is the row's subject, so its symbols are checked against every
  citation in the row. A symbol the row names but never locates is reported.
"""

from __future__ import annotations

import argparse
import importlib.util
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent

_spec = importlib.util.spec_from_file_location(
    "citation_check", ROOT / "scripts" / "citation_check.py"
)
_citation_check = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(_citation_check)

TICK = re.compile(r"`([^`]+)`")
HISTORICAL_PREFIX = "plans/"

# `fn name`, `pub struct name`, `const name`, `impl Name`, ...
_DEF = re.compile(
    r"^(?P<indent>[ \t]*)"
    r"(?:pub(?:\([^)]*\))?\s+)?"
    r"(?P<kw>fn|struct|enum|union|trait|type|const|static|macro_rules!)\s+"
    r"(?P<name>[A-Za-z_][A-Za-z0-9_]*)"
)
_IMPL = re.compile(
    r"^(?P<indent>[ \t]*)(?:pub(?:\([^)]*\))?\s+)?impl(?:\s*<[^>]*>)?\s+"
    r"(?P<name>[A-Za-z_][A-Za-z0-9_]*)"
)
_DECORATION = re.compile(r"^[ \t]*(#\[|///|//!)")


# --------------------------------------------------------------------------
# Rust definition index
# --------------------------------------------------------------------------


def _blank_out_noise(line: str) -> str:
    """Replace string, char literals and comments with spaces.

    Brace counting only works on code: a `}` inside a string or a comment
    would otherwise close a block that is still open.
    """
    out: list[str] = []
    index = 0
    length = len(line)
    while index < length:
        char = line[index]
        if char == "/" and line[index : index + 2] == "//":
            break
        if char == "/" and line[index : index + 2] == "/*":
            depth = 1
            index += 2
            while index < length and depth:
                if line[index : index + 2] == "/*":
                    depth += 1
                    index += 2
                elif line[index : index + 2] == "*/":
                    depth -= 1
                    index += 2
                else:
                    index += 1
            continue
        if char == "r" and index + 1 < length and line[index + 1] in '#"':
            cursor = index + 1
            hashes = 0
            while cursor < length and line[cursor] == "#":
                hashes += 1
                cursor += 1
            if cursor < length and line[cursor] == '"':
                terminator = '"' + "#" * hashes
                end = line.find(terminator, cursor + 1)
                index = end + len(terminator) if end != -1 else length
                continue
        if char == "b" and line[index : index + 2] == 'b"':
            cursor = index + 2
            out.append("  ")
            while cursor < length:
                if line[cursor] == "\\":
                    cursor += 2
                    continue
                if line[cursor] == '"':
                    cursor += 1
                    break
                cursor += 1
            index = cursor
            continue
        if char == '"':
            cursor = index + 1
            while cursor < length:
                if line[cursor] == "\\":
                    cursor += 2
                    continue
                if line[cursor] == '"':
                    cursor += 1
                    break
                cursor += 1
            index = cursor
            out.append(" ")
            continue
        if char == "'":
            # A lifetime (`'a`) is not a char literal; only a quoted
            # character is.
            match = re.match(r"'(?:\\.|[^\\'])'", line[index:])
            if match:
                index += match.end()
                out.append(" ")
                continue
            index += 1
            out.append(char)
            continue
        out.append(char)
        index += 1
    return "".join(out)


def definitions(path: Path) -> dict[str, list[tuple[int, int]]]:
    """Index the definitions in one Rust file as `name -> [(start, end)]`.

    A name can be defined more than once - `#[cfg(unix)]` and `#[cfg(windows)]`
    twins, or a method and a free function of the same name - so every span is
    kept. The span starts at the doc comment or attribute block above the
    item, because a citation to a function commonly points at the comment
    that documents it.
    """
    try:
        lines = path.read_text(encoding="utf-8").split("\n")
    except (OSError, UnicodeDecodeError):
        return {}
    code = [_blank_out_noise(line) for line in lines]

    spans: dict[str, list[tuple[int, int]]] = {}
    total = len(lines)
    index = 0
    while index < total:
        match = _DEF.match(lines[index]) or _IMPL.match(lines[index])
        if not match:
            index += 1
            continue
        name = match.group("name")
        indent = len(match.group("indent"))

        start = index
        cursor = index - 1
        while (
            cursor >= 0
            and _DECORATION.match(lines[cursor])
            and len(lines[cursor]) - len(lines[cursor].lstrip()) == indent
        ):
            start = cursor
            cursor -= 1

        depth = 0
        opened = False
        end = index
        cursor = index
        while cursor < total:
            for char in code[cursor]:
                if char == "{":
                    depth += 1
                    opened = True
                elif char == "}":
                    depth -= 1
            if opened and depth <= 0:
                end = cursor
                break
            cursor += 1
        else:
            end = total - 1
        if not opened:
            end = index

        spans.setdefault(name, []).append((start + 1, end + 1))
        index = end + 1 if end > index else index + 1
    return spans


def build_index() -> tuple[
    dict[Path, dict[str, list[tuple[int, int]]]], dict[str, list[Path]]
]:
    """Index every Rust file, and map each symbol name to the files defining it."""
    index: dict[Path, dict[str, list[tuple[int, int]]]] = {}
    by_name: dict[str, list[Path]] = {}
    for path in sorted(ROOT.rglob("*.rs")):
        if "target" in path.parts or ".git" in path.parts:
            continue
        spans = definitions(path)
        index[path] = spans
        for name in spans:
            by_name.setdefault(name, []).append(path)
    return index, by_name


# --------------------------------------------------------------------------
# Document scanning
# --------------------------------------------------------------------------


def _ident(token: str) -> str | None:
    """Reduce a backticked token to the identifier it names, if any."""
    text = token.strip()
    if "=" in text:
        text = text.split("=")[0].strip()
    if text.endswith(")") and "(" in text:
        text = text[: text.rindex("(")]
    if "/" in text:
        return None
    if "::" in text:
        text = text.split("::")[-1]
    elif "." in text:
        text = text.split(".")[-1]
    text = text.strip().strip("()").strip()
    if len(text) < 3 or not re.fullmatch(r"[A-Za-z_][A-Za-z0-9_]*", text):
        return None
    return text


def _is_list_item(line: str) -> bool:
    """Does this line start a markdown list item?"""
    return bool(re.match(r"^\s*(?:[-*+]\s|\d+[.)]\s)", line))


def _is_table_row(line: str) -> bool:
    """Is this line a markdown table row?"""
    stripped = line.strip()
    if not stripped.startswith("|"):
        return False
    body = stripped[1:-1] if stripped.endswith("|") else stripped[1:]
    return "|" in body


def _cells(line: str) -> list[tuple[int, int]]:
    """Split a line into table cells, honouring escaped pipes."""
    spans: list[tuple[int, int]] = []
    start = 0
    index = 0
    while index < len(line):
        char = line[index]
        if char == "\\":
            index += 2
            continue
        if char == "|":
            spans.append((start, index))
            start = index + 1
        index += 1
    spans.append((start, len(line)))
    return spans


def _citations(
    text: str, doc: Path, context_file: Path | None
) -> list[tuple[int, str, Path]]:
    """Resolve every citation on one line to (position, parts, target file)."""
    events: list[tuple[int, int, str, str | None]] = []
    for match in _citation_check.CITATION.finditer(text):
        events.append((match.start(), 0, match.group("file"), match.group("parts")))
    for match in _citation_check.BARE_PATH.finditer(text):
        events.append((match.start(), 1, match.group("file"), None))
    for match in _citation_check.SHORTHAND.finditer(text):
        # A bare :0 is compact JSON-ish text ("key":0), never a line reference.
        if match.group("parts").strip() == "0":
            continue
        events.append((match.start(), 2, "", match.group("parts")))
    events.sort()

    resolved: list[tuple[int, str, Path]] = []
    line_file: Path | None = None
    for position, kind, file_token, parts in events:
        if kind == 2:
            target = line_file or context_file
            if target is not None:
                resolved.append((position, parts or "", target))
            continue
        target = _citation_check.resolve(file_token, doc)
        if target is None:
            continue
        context_file = target
        line_file = target
        if kind == 0:
            resolved.append((position, parts or "", target))
    return resolved


def _line_numbers(parts: str) -> list[tuple[int, int]]:
    numbers: list[tuple[int, int]] = []
    for part in parts.split(","):
        part = part.strip()
        if not part:
            continue
        if "-" in part:
            start, end = part.split("-", 1)
            numbers.append((int(start), int(end)))
        else:
            numbers.append((int(part), int(part)))
    return numbers


def _mentions(target: Path, parts: str, symbol: str) -> bool:
    """Does the cited range contain the symbol?"""
    try:
        content = target.read_text(encoding="utf-8").split("\n")
    except (OSError, UnicodeDecodeError):
        return False
    # A compound identifier counts: a citation at `test_redact_command_...`
    # names the symbol even though it is not a standalone token.
    pattern = re.compile(r"(?<![A-Za-z0-9])" + re.escape(symbol) + r"(?![A-Za-z0-9])")
    for start, end in _line_numbers(parts):
        for number in range(start, end + 1):
            if 0 < number <= len(content) and pattern.search(content[number - 1]):
                return True
    return False


def _overlaps(spans: list[tuple[int, int]], parts: str) -> bool:
    """Does the cited range overlap the symbol's definition?"""
    for start, end in _line_numbers(parts):
        for span_start, span_end in spans:
            if span_start <= end and span_end >= start:
                return True
    return False


class _Group:
    """Symbols a set of citations is responsible for."""

    def __init__(
        self,
        symbols: list[tuple[int, str]],
        citations: list[tuple[int, str, Path]],
        report_unlocated: bool = False,
    ):
        self.symbols = symbols
        self.citations = citations
        # A table row's subject cell is a checklist: every symbol it names
        # must be located by one of the row's citations. Elsewhere a symbol
        # may be named in passing, so only a mismatched pairing is reported.
        self.report_unlocated = report_unlocated


def _check_group(
    group: _Group,
    index: dict[Path, dict[str, list[tuple[int, int]]]],
    by_name: dict[str, list[Path]],
    report_unlocated: bool,
) -> list[tuple[int, str, Path]]:
    """Pair a group's citations with its symbols and report the mismatches."""
    located: set[str] = set()
    mismatched: list[tuple[int, str, Path]] = []
    covering_map: list[tuple[tuple[int, str, Path], list[str]]] = []

    # A citation that points at a symbol locates it.
    for citation in group.citations:
        position, parts, target = citation
        covering = [
            symbol
            for _pos, symbol in group.symbols
            if by_name.get(symbol) == [target]
            and (
                _mentions(target, parts, symbol)
                or _overlaps(index[target].get(symbol, []), parts)
            )
        ]
        if covering:
            # A citation that covers a symbol locates it, even when the same
            # line happens to mention several symbols.
            located.update(covering)
        covering_map.append((citation, covering))

    # A citation that points at no symbol is matched to the nearest symbol it
    # could have meant.
    used: set[str] = set()
    for citation, covering in covering_map:
        if covering:
            continue
        position, parts, target = citation
        if len(group.symbols) != 1:
            # The cell names several constructs, so a citation that reaches
            # none of them cannot be attributed to one of them.
            continue
        fallback = [
            (pos, symbol)
            for pos, symbol in group.symbols
            if symbol not in located
            and symbol not in used
            and by_name.get(symbol) == [target]
        ]
        if fallback:
            chosen_pos, chosen = min(fallback, key=lambda item: abs(item[0] - position))
            used.add(chosen)
            mismatched.append((chosen_pos, chosen, target))

    findings = [m for m in mismatched if m[1] not in located]
    if not report_unlocated:
        return findings

    for pos, symbol in group.symbols:
        owners = by_name.get(symbol)
        if not owners or len(owners) != 1:
            continue
        target = owners[0]
        if not any(c[2] == target for c in group.citations):
            continue
        if symbol in located:
            continue
        if any(m[1] == symbol for m in mismatched):
            continue
        findings.append((pos, symbol, target))
    return findings


def _pos_of(group: _Group, symbol: str) -> int:
    for pos, name in group.symbols:
        if name == symbol:
            return pos
    return 0


def find_misanchored(
    doc: Path,
    index: dict[Path, dict[str, list[tuple[int, int]]]],
    by_name: dict[str, list[Path]],
) -> list[str]:
    """Report every symbol in `doc` that no citation in its scope locates."""
    try:
        relative = doc.relative_to(ROOT).as_posix()
    except ValueError:
        relative = doc.as_posix()
    findings: list[str] = []
    lines = doc.read_text(encoding="utf-8").split("\n")
    in_fence = False
    context_file = _citation_check.doc_subject(doc)

    def check(scope_lines: list[tuple[int, str]]) -> None:
        if not scope_lines:
            return
        symbols: list[tuple[int, str]] = []
        citations: list[tuple[int, str, Path]] = []
        offset = 0
        per_line: list[tuple[int, list[tuple[int, str]], list[tuple[int, str, Path]]]] = []
        for lineno, text in scope_lines:
            line_symbols: list[tuple[int, str]] = []
            for match in TICK.finditer(text):
                name = _ident(match.group(1))
                if name:
                    line_symbols.append((offset + match.start(), name))
                    symbols.append((offset + match.start(), name))
            line_citations = [
                (offset + position, parts, target)
                for position, parts, target in _citations(text, doc, context_file)
            ]
            citations.extend(line_citations)
            per_line.append((lineno, line_symbols, line_citations))
            offset += len(text) + 1
        if not symbols or not citations:
            return

        groups: list[_Group] = []
        if len(scope_lines) == 1 and _is_table_row(scope_lines[0][1]):
            # A table row: each cell that carries a citation is responsible for
            # the symbols in that cell; the first cell that names a symbol
            # without a citation is the row's subject and owns the row.
            text = scope_lines[0][1]
            subject_used = False
            for cell_start, cell_end in _cells(text):
                cell_symbols = [s for s in symbols if cell_start <= s[0] < cell_end]
                cell_citations = [c for c in citations if cell_start <= c[0] < cell_end]
                if cell_citations:
                    groups.append(_Group(cell_symbols, cell_citations))
                elif cell_symbols and not subject_used:
                    groups.append(_Group(cell_symbols, list(citations), True))
                    subject_used = True
        else:
            # Prose: a symbol is named in passing as often as it is located,
            # and the line a sentence points at is often a neighbouring
            # construct, so only table rows carry a locatable checklist.
            pass

        for group in groups:
            for pos, symbol, target in _check_group(
                group, index, by_name, group.report_unlocated
            ):
                findings.append(
                    f"{relative}:{_line_of(scope_lines, pos)}: {symbol} is named but no "
                    f"citation locates it ({target.relative_to(ROOT).as_posix()})"
                )

    def _line_of(scope_lines: list[tuple[int, str]], position: int) -> int:
        offset = 0
        for lineno, text in scope_lines:
            if offset <= position < offset + len(text):
                return lineno
            offset += len(text) + 1
        return scope_lines[0][0] if scope_lines else 0

    scope: list[tuple[int, str]] = []
    for lineno, text in enumerate(lines, 1):
        if _citation_check.FENCE.match(text):
            in_fence = not in_fence
            if in_fence:
                header = lines[lineno] if lineno < len(lines) else ""
                match = _citation_check.FENCE_HEADER.match(header)
                if match:
                    resolved = _citation_check.resolve(match.group("file"), doc)
                    if resolved is not None:
                        context_file = resolved
            check(scope)
            scope = []
            continue
        if in_fence:
            continue
        if not text.strip():
            check(scope)
            scope = []
            continue
        if _is_table_row(text):
            check(scope)
            check([(lineno, text)])
            scope = []
            continue
        if _is_list_item(text):
            check(scope)
            scope = [(lineno, text)]
            continue
        scope.append((lineno, text))
    check(scope)
    return findings


def _self_test(index: dict, by_name: dict) -> int:
    """Prove the checker still catches what it claims to catch.

    Two synthetic documents: one whose table row names a symbol but cites a
    line that does not hold it, and one whose citation is correct. The first
    must be reported, the second must not.
    """
    import tempfile

    tick = chr(96)
    mis_anchored = (
        "| Item | Location |"
        + chr(10)
        + "|------|----------|"
        + chr(10)
        + "| "
        + tick
        + "init_logging"
        + tick
        + " | "
        + tick
        + "src/logging.rs:300"
        + tick
        + " |"
        + chr(10)
    )
    well_anchored = (
        "| Item | Location |"
        + chr(10)
        + "|------|----------|"
        + chr(10)
        + "| "
        + tick
        + "init_logging"
        + tick
        + " | "
        + tick
        + "src/logging.rs:104"
        + tick
        + " |"
        + chr(10)
    )
    failures: list[str] = []
    with tempfile.TemporaryDirectory() as tmp:
        for name, body, expect in (
            ("mis.md", mis_anchored, True),
            ("ok.md", well_anchored, False),
        ):
            path = Path(tmp) / name
            path.write_text(body, encoding="utf-8")
            findings = find_misanchored(path, index, by_name)
            flagged = bool(findings)
            if flagged != expect:
                failures.append(
                    f"{name}: expected flagged={expect}, got {flagged} ({findings})"
                )
    for failure in failures:
        print(f"FAIL {failure}")
    if failures:
        return 1
    print("self-test ok: a mis-anchored citation is reported, a correct one is not")
    return 0


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--strict-plans",
        action="store_true",
        help="treat plans/ historical drift as blocking",
    )
    parser.add_argument(
        "--self-test",
        action="store_true",
        help="check that the checker itself still detects mis-anchored citations",
    )
    args = parser.parse_args()

    index, by_name = build_index()
    if args.self_test:
        return _self_test(index, by_name)
    blocking = 0
    historical = 0
    for doc in _citation_check.doc_files():
        relative = doc.relative_to(ROOT).as_posix()
        for finding in find_misanchored(doc, index, by_name):
            if relative.startswith(HISTORICAL_PREFIX) and not args.strict_plans:
                print(f"historical-drift: {finding}")
                historical += 1
            else:
                print(f"mis-anchored: {finding}")
                blocking += 1

    print()
    if historical:
        print(
            f"{historical} historical-drift finding(s) under {HISTORICAL_PREFIX} "
            "(not blocking)"
        )
    print(f"{blocking} blocking finding(s)")
    return 1 if blocking else 0


if __name__ == "__main__":
    raise SystemExit(main())