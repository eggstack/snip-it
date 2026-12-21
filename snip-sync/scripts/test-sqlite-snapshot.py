import os
from pathlib import Path
import sqlite3
import stat
import subprocess
import sys
import tempfile
from contextlib import closing

script = Path(__file__).with_name("sqlite-snapshot.py")

with tempfile.TemporaryDirectory() as tmp:
    root = Path(tmp)
    db, backup, recovered = (root / n for n in ("live.db", "snapshot.db", "recovered.db"))
    def run(src, dst):
        return subprocess.run([sys.executable, str(script), str(src), str(dst)], check=False)

    with closing(sqlite3.connect(db)) as live:
        assert live.execute("PRAGMA journal_mode=WAL").fetchone() == ("wal",)
        live.execute("PRAGMA wal_autocheckpoint=0")
        live.executescript("""
            CREATE TABLE users (id TEXT PRIMARY KEY, api_key TEXT);
            CREATE TABLE snippets (id TEXT PRIMARY KEY, user_id TEXT, deleted INTEGER);
            INSERT INTO users VALUES ('test', 'synthetic-verifier');
            INSERT INTO snippets VALUES ('visible', 'test', 0), ('removed', 'test', 1);
        """)
        assert Path(str(db) + "-wal").stat().st_size > 32
        assert run(db, backup).returncode == 0
        live.execute("DELETE FROM snippets WHERE id = 'visible'")
        live.commit()
        assert run(db, backup).returncode != 0
        assert run(backup, recovered).returncode == 0
        assert not Path(str(backup) + "-wal").exists()

    assert stat.S_IMODE(recovered.stat().st_mode) == 0o600
    for _ in range(2):
        with closing(sqlite3.connect(recovered)) as restored:
            assert restored.execute("PRAGMA integrity_check").fetchall() == [("ok",)]
            assert restored.execute("SELECT id FROM users").fetchall() == [("test",)]
            assert restored.execute("SELECT id, deleted FROM snippets ORDER BY id").fetchall() == [
                ("removed", 1), ("visible", 0)
            ]
    open_dir = root / "not-private"
    open_dir.mkdir()
    os.chmod(open_dir, 0o755)
    assert run(backup, open_dir / "unsafe.db").returncode != 0
    assert not (open_dir / "unsafe.db").exists()
    assert run(root / "absent.db", root / "absent-snapshot.db").returncode != 0
    assert not (root / "absent-snapshot.db").exists()
    print("Committed WAL snapshot, no-clobber, private permissions, and fresh recovery passed")
