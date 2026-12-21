"""Disposable local account + stock-client Handoff; no secret in argv/output."""
import os
from pathlib import Path
import socket
import subprocess
import tempfile
import time
import uuid


def port():
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


def command(args, env, secret=None, expected=True):
    result = subprocess.run(args, env=env, input=secret, capture_output=True, timeout=30)
    assert (result.returncode == 0) == expected, f"unexpected exit from {args[:2]}"
    if secret:
        assert secret.strip() not in result.stdout + result.stderr, "credential logged"


with tempfile.TemporaryDirectory() as tmp:
    root = Path(tmp)
    grpc, http = port(), port()
    assert grpc != http
    config = root / "server.toml"
    config.write_text("")
    env = dict(os.environ, XDG_CONFIG_HOME=tmp, XDG_DATA_HOME=tmp,
               XDG_STATE_HOME=tmp, CONFIG_PATH=str(config), GRPC_HOST="127.0.0.1",
               HTTP_HOST="127.0.0.1", GRPC_PORT=str(grpc), HTTP_PORT=str(http),
               DATABASE_URL=str(root / "test.db"), SNIP_SYNC_STATE_DIR=str(root / "state"),
               SNIP_SYNC_HOSTED="true", SNIP_SYNC_ALLOW_HTTP="true")
    daemon = os.environ["SNIP_SYNC_BIN"]
    client = os.environ["SNP_BIN"]
    account = root / "key"

    def start():
        process = subprocess.Popen([daemon, "serve"], env=env,
                                   stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        for _ in range(100):
            try:
                with socket.create_connection(("127.0.0.1", grpc), timeout=.2):
                    return process
            except OSError:
                if process.poll() is not None:
                    raise AssertionError("fixture daemon failed to start")
                time.sleep(.05)
        process.kill()
        process.wait()
        raise AssertionError("fixture daemon did not listen")

    process = start()
    process.terminate()
    process.wait(timeout=20)
    command([daemon, "provision-account", "--output", str(account)], env)
    process = start()
    try:
        join = [client, "join", "--server", f"http://127.0.0.1:{grpc}"]
        sync = root / "snp" / "sync.toml"
        command(join, env, str(uuid.uuid4()).encode(), expected=False)
        assert not sync.exists(), "rejected credential created client state"
        key = account.read_bytes()
        command(join, env, key)
        serialized = sync.read_bytes()
        assert b'@keychain:join-' in serialized and key.strip() not in serialized
        command(join, env, key, expected=False)
        assert sync.read_bytes() == serialized, "existing identity changed"
        command([client, "sync", "run", "--pull-only"], env)
        assert key.strip() not in sync.read_bytes()
        print("Stock client joined, read back its keychain credential, and synchronized.")
    finally:
        process.terminate()
        process.wait(timeout=20)
