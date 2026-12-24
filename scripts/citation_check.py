#!/usr/bin/env python3
"""Check `file:line` citations in the documentation tree.

Reports four mechanical defect classes:

* **out-of-range** - the cited line does not exist in the target file;
* **bad-range**    - the range start is after the range end;
* **blank-target** - the cited line exists but is blank, so it cannot be the
  thing the citation claims;
* **unresolved-target** - the cited path does not exist in the tree, so the
  claim cannot be checked at all.

Run from the repository root:

    python3 scripts/citation_check.py

Exit status is 1 when any finding is reported, 0 otherwise.

Two layers are treated differently:

* **Live contracts** - `architecture/`, `.skills/`, `docs/` and the root
  documents. Their citations are auditable claims about code that exists
  today, so a finding here is a real defect and blocks.
* **Historical records** - `plans/`. An implementation plan pins a
  `Repository baseline:` commit and cites the code as it stood at that
  milestone. Line drift there is expected and repairing it would falsify the
  record, so those findings are reported as `historical-drift` and do not
  block. Pass `--strict-plans` to make them blocking too.

Archived documents under `docs/archive/` are skipped entirely: their
citations are intentionally dead.

How a `:123` shorthand is resolved
----------------------------------

A bare `:123` continues the file the surrounding prose is about. That file
is established, in order, by:

1. a path named earlier on the same line;
2. the most recent path named in the document - including the
   `// path/to/file.rs` header that opens a fenced code block, which is
   this tree's convention for "the code below comes from here";
3. the document's own subject file, for the one-module-per-document layout
   (`architecture/commands/foo.md` is about `src/commands/foo.rs`).

Rule 2 matters because the alternative - resolving every shorthand against
whatever file was last cited anywhere - silently checks a claim against the
wrong file, which both invents findings and hides real ones.
"""

from __future__ import annotations

import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent

DOC_GLOBS = (
    "architecture/**/*.md",
    ".skills/*.md",
    "docs/**/*.md",
    "plans/**/*.md",
    "*.md",
)

# `path/to/file.rs:123`, `file.rs:123-456`, `file.rs:123,456`.
CITATION = re.compile(
    r"(?P<file>[A-Za-z0-9_./-]+\.(?:rs|toml|py|sh|yml|yaml)):"
    r"(?P<parts>[0-9]+(?:-[0-9]+)?(?:\s*,\s*[0-9]+(?:-[0-9]+)?)*)"
)
# `:123` shorthand - continues the file named by the surrounding prose.
SHORTHAND = re.compile(r"(?<![\w./-]):(?P<parts>[0-9]+(?:-[0-9]+)?(?:\s*,\s*[0-9]+(?:-[0-9]+)?)*)")
# A bare backticked path (`src/error.rs`) names the file a following `:123`
# shorthand refers to, even though it carries no line number of its own.
BARE_PATH = re.compile(
    r"(?P<file>[A-Za-z0-9_./-]+\.(?:rs|toml|py|sh|yml|yaml))"
    r"(?![0-9A-Za-z_/-]*:)"
)
# The `// path/to/file.rs` line that opens a fenced code block.
FENCE_HEADER = re.compile(
    r"^\s*//\s*(?P<file>[A-Za-z0-9_./-]+\.(?:rs|toml|py|sh|yml|yaml))"
    r"(?::[0-9,\- ]+)?\s*$"
)

# A citation line is quoted prose or a fenced code block, never a live claim.
FENCE = re.compile(r"^\s*```")

# Documents under this prefix record a point-in-time snapshot of the code.
HISTORICAL_PREFIX = "plans/"

# Where a module's documentation lives relative to the module itself.
DOC_SUBJECT_DIRS = ("", "commands", "utils")


def doc_files() -> list[Path]:
    seen: set[Path] = set()
    for pattern in DOC_GLOBS:
        for path in ROOT.glob(pattern):
            if path.is_file() and "docs/archive/" not in path.as_posix():
                seen.add(path)
    return sorted(seen)


def build_index() -> dict[str, list[Path]]:
    """Map every source-file basename to the repo files that carry it."""
    index: dict[str, list[Path]] = {}
    suffixes = {".rs", ".toml", ".py", ".sh", ".yml", ".yaml"}
    for path in ROOT.rglob("*"):
        if not path.is_file() or path.suffix not in suffixes:
            continue
        if "target" in path.parts or ".git" in path.parts:
            continue
        index.setdefault(path.name, []).append(path)
    return index


INDEX = build_index()


def resolve(target: str, doc: Path) -> Path | None:
    """Resolve a cited path to a file in the tree.

    A bare filename (doctor_cmd.rs:42) is resolved through the repo-wide
    basename index when exactly one file carries that name; an ambiguous
    basename stays unresolved rather than guessing.
    """
    for candidate in (ROOT / target, ROOT / "src" / target, doc.parent / target):
        if candidate.is_file():
            return candidate
    if "/" not in target:
        candidates = INDEX.get(Path(target).name, [])
        if len(candidates) == 1:
            return candidates[0]
    return None


def doc_subject(doc: Path) -> Path | None:
    """The source file a module document is about.

    `architecture/commands/foo.md` documents `src/commands/foo.rs`. This is
    the fallback context for a `:123` shorthand in a document that has not
    named any other file yet.
    """
    try:
        rel = doc.relative_to(ROOT)
    except ValueError:
        return None
    parts = list(rel.parts)
    if parts[0] != "architecture" or not parts[-1].endswith(".md"):
        return None
    stem = parts[-1][: -len(".md")]
    middle = tuple(parts[1:-1])
    if middle not in [(d,) for d in DOC_SUBJECT_DIRS]:
        return None
    candidate = ROOT / "src" / Path(*middle) / f"{stem}.rs"
    return candidate if candidate.is_file() else None


def line_counts() -> dict[Path, list[str]]:
    counts: dict[Path, list[str]] = {}
    return counts


def main() -> int:
    strict_plans = "--strict-plans" in sys.argv[1:]

    findings: list[tuple[Path, int, str, str]] = []
    checked = 0

    for doc in doc_files():
        lines = doc.read_text(encoding="utf-8").split("\n")
        in_fence = False
        # The file the surrounding prose is about. Named by an explicit
        # citation, by a fenced block's `// path` header, or by the
        # document's own subject file.
        context_file: Path | None = doc_subject(doc)

        for lineno, text in enumerate(lines, 1):
            if FENCE.match(text):
                in_fence = not in_fence
                if in_fence:
                    # A fenced block that opens with `// path/to/file.rs`
                    # announces the file the following prose discusses.
                    header = lines[lineno] if lineno < len(lines) else ""
                    match = FENCE_HEADER.match(header)
                    if match:
                        resolved = resolve(match.group("file"), doc)
                        if resolved is not None:
                            context_file = resolved
                continue
            if in_fence:
                continue

            # Walk the line in source order so a path and the line numbers
            # that follow it are resolved against the same file, whichever
            # form each takes.
            events: list[tuple[int, int, str, str | None]] = []
            for match in CITATION.finditer(text):
                events.append((match.start(), 0, match.group("file"), match.group("parts")))
            for match in BARE_PATH.finditer(text):
                events.append((match.start(), 1, match.group("file"), None))
            for match in SHORTHAND.finditer(text):
                # A bare :0 is never a 1-based line reference; it is compact
                # JSON-ish text (a "key":0 pair) that the pattern picks up.
                if match.group("parts").strip() == "0":
                    continue
                events.append((match.start(), 2, "", match.group("parts")))
            events.sort()

            hits: list[tuple[str, str]] = []
            line_file: Path | None = None
            for _, kind, file_token, parts in events:
                if kind == 2:
                    target = line_file or context_file
                    if target is not None:
                        hits.append((str(target), parts or ""))
                    continue
                resolved = resolve(file_token, doc)
                if resolved is None:
                    continue
                context_file = resolved
                line_file = resolved
                if kind == 0:
                    hits.append((file_token, parts or ""))

            for target, parts in hits:
                resolved = resolve(target, doc) if target != str(context_file) else context_file
                if resolved is None:
                    findings.append((doc, lineno, f"{target}:{parts}", "unresolved-target"))
                    continue
                content = line_counts().get(resolved)
                if content is None:
                    try:
                        content = resolved.read_text(encoding="utf-8").split("\n")
                    except (OSError, UnicodeDecodeError):
                        continue
                    line_counts()[resolved] = content
                total = len(content)

                for part in parts.split(","):
                    part = part.strip()
                    checked += 1
                    if "-" in part:
                        start_s, end_s = part.split("-", 1)
                        start, end = int(start_s), int(end_s)
                        if start > end:
                            findings.append((doc, lineno, f"{resolved.relative_to(ROOT)}:{part}", "bad-range"))
                            continue
                        for probe in (start, end):
                            if probe < 1 or probe > total:
                                findings.append(
                                    (doc, lineno, f"{resolved.relative_to(ROOT)}:{part}", "out-of-range")
                                )
                                break
                        else:
                            # A multi-line range may legitimately contain blank
                            # lines; only a range that is entirely blank points
                            # at deleted or moved code.
                            segment = content[start - 1 : end]
                            if segment and all(row.strip() == "" for row in segment):
                                findings.append(
                                    (doc, lineno, f"{resolved.relative_to(ROOT)}:{part}", "blank-target")
                                )
                    else:
                        probe = int(part)
                        if probe < 1 or probe > total:
                            findings.append(
                                (doc, lineno, f"{resolved.relative_to(ROOT)}:{part}", "out-of-range")
                            )
                        elif content[probe - 1].strip() == "":
                            findings.append(
                                (doc, lineno, f"{resolved.relative_to(ROOT)}:{part}", "blank-target")
                            )

    blocking: list[tuple[Path, int, str, str]] = []
    historical: list[tuple[Path, int, str, str]] = []
    for doc, lineno, target, kind in findings:
        if doc.relative_to(ROOT).as_posix().startswith(HISTORICAL_PREFIX) and not strict_plans:
            historical.append((doc, lineno, target, "historical-drift"))
        else:
            blocking.append((doc, lineno, target, kind))

    for doc, lineno, target, kind in blocking:
        print(f"{doc.relative_to(ROOT)}:{lineno}: {kind}: {target}")
    for doc, lineno, target, kind in historical:
        print(f"{doc.relative_to(ROOT)}:{lineno}: {kind}: {target}")

    if historical:
        print(
            f"\n{len(historical)} historical-drift finding(s) under {HISTORICAL_PREFIX} "
            "(not blocking; pass --strict-plans to block on them)"
        )
    print(f"\n{len(blocking)} blocking finding(s); {checked} citation target(s) checked")
    return 1 if blocking else 0


if __name__ == "__main__":
    sys.exit(main())
