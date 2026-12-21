"""Create a checked, no-clobber Snip-Sync SQLite snapshot (POSIX)."""
import argparse
from contextlib import closing
import os
from pathlib import Path
import sqlite3
import stat
import tempfile
import time


def snapshot(source: Path, destination: Path) -> None:
    source = source.resolve(strict=True)
    parent = destination.parent.resolve(strict=True)
    destination = parent / destination.name
    directory = parent.stat()
    if not stat.S_ISDIR(directory.st_mode) or directory.st_uid != os.getuid() or directory.st_mode & 0o077:
        raise ValueError("destination directory must be owned by this user and private (0700)")
    if os.path.lexists(destination):
        raise FileExistsError("destination already exists")
    if not source.is_file():
        raise ValueError("source must be a regular SQLite database")
    deadline = time.monotonic() + 120

    def bounded(_status, _remaining, _total):
        if time.monotonic() >= deadline:
            raise TimeoutError("backup exceeded its 120-second deadline")

    fd, staging = tempfile.mkstemp(prefix=".snip-snapshot-", dir=parent)
    os.close(fd)
    try:
        with closing(sqlite3.connect(source.as_uri() + "?mode=ro", uri=True)) as original:
            with closing(sqlite3.connect(staging)) as copy:
                original.backup(copy, pages=128, progress=bounded, sleep=0.1)
                if copy.execute("PRAGMA journal_mode=DELETE").fetchone()[0] != "delete":
                    raise RuntimeError("snapshot did not enter standalone journal mode")
                if copy.execute("PRAGMA integrity_check").fetchall() != [("ok",)]:
                    raise RuntimeError("snapshot failed SQLite integrity validation")
        with open(staging, "rb") as snapshot_file:
            os.fsync(snapshot_file.fileno())
        os.link(staging, destination)
        dirfd = os.open(parent, os.O_RDONLY | os.O_DIRECTORY)
        try:
            os.fsync(dirfd)
        finally:
            os.close(dirfd)
    finally:
        os.unlink(staging)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("source", type=Path)
    parser.add_argument("new_snapshot", type=Path)
    args = parser.parse_args()
    try:
        snapshot(args.source, args.new_snapshot)
    except (OSError, sqlite3.Error, RuntimeError, ValueError) as error:
        parser.exit(1, f"Snip-Sync snapshot failed ({type(error).__name__}).\n")
