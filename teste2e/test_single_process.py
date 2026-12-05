"""Only one process may open a database at a time (K5), and daemons started
from the same directory must not share their internal endpoint (B25)."""

import subprocess
from pathlib import Path

from .util import UrsadbTestContext, store_files
from .util import ursadb  # noqa

BUILD = Path(__file__).parent.parent / "build"


def test_second_process_is_refused(ursadb: UrsadbTestContext) -> None:
    store_files(ursadb, "gram3", {"file0": b"file0"})
    for cmd in (
        [BUILD / "ursadb", ursadb.db, "tcp://127.0.0.1:9877"],
        [BUILD / "ursadb_compact", ursadb.db],
        [BUILD / "ursadb_trim", ursadb.db],
    ):
        if not Path(cmd[0]).exists():
            continue
        proc = subprocess.run(cmd, capture_output=True, timeout=30)
        assert proc.returncode != 0, cmd
        assert b"another process" in proc.stdout + proc.stderr, cmd
    # The running daemon is unaffected.
    ursadb.check_request("ping;")


def test_two_daemons_in_one_directory(ursadb: UrsadbTestContext, tmp_path) -> None:
    """Both daemons run in the same cwd; each must answer with its own data."""
    other = tmp_path / "other"
    other.mkdir()
    db2 = other / "db.ursa"
    subprocess.check_call([BUILD / "ursadb_new", db2])
    proc = subprocess.Popen([BUILD / "ursadb", db2, "tcp://127.0.0.1:9878"])
    try:
        import zmq, json

        ctx = zmq.Context()
        sock = ctx.socket(zmq.REQ)
        sock.setsockopt(zmq.LINGER, 0)
        sock.setsockopt(zmq.RCVTIMEO, 10000)
        sock.connect("tcp://127.0.0.1:9878")
        for _ in range(5):
            sock.send_string("topology;")
            assert "datasets" in json.loads(sock.recv_string())["result"]
        store_files(ursadb, "gram3", {"file0": b"file0"})
        assert len(ursadb.check_request("topology;")["result"]["datasets"]) == 1
    finally:
        proc.terminate()
        proc.wait()
