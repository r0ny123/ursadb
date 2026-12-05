"""Command line handling of ursadb (B24) and ursadb_index (B10)."""

import json
import subprocess
from pathlib import Path

import pytest
import zmq

BUILD = Path(__file__).parent.parent / "build"


def test_daemon_accepts_verbose_flag_first(tmp_path: Path) -> None:
    """`ursadb -v db.ursa addr` must open db.ursa, not a file named -v."""
    db = tmp_path / "db.ursa"
    subprocess.check_call([BUILD / "ursadb_new", db])
    address = "tcp://127.0.0.1:9879"
    proc = subprocess.Popen(
        [BUILD / "ursadb", "-v", db, address], cwd=tmp_path
    )
    try:
        ctx = zmq.Context()
        sock = ctx.socket(zmq.REQ)
        sock.setsockopt(zmq.LINGER, 0)
        sock.setsockopt(zmq.RCVTIMEO, 10000)
        sock.connect(address)
        sock.send_string("ping;")
        assert json.loads(sock.recv_string())["type"] == "ping"
        sock.close()
    finally:
        proc.terminate()
        proc.wait()
    assert not (tmp_path / "-v").exists()


def test_daemon_rejects_extra_arguments(tmp_path: Path) -> None:
    db = tmp_path / "db.ursa"
    subprocess.check_call([BUILD / "ursadb_new", db])
    proc = subprocess.run(
        [BUILD / "ursadb", db, "tcp://127.0.0.1:9879", "extra"],
        capture_output=True,
        timeout=30,
    )
    assert proc.returncode != 0


@pytest.mark.parametrize(
    "option",
    [
        ["-b", "0"],
        ["-b", "-1"],
        ["-b", "many"],
        ["-w", "0"],
        ["-w", "4x"],
        ["-w", " -1"],
        ["-i", "gram5"],
    ],
)
def test_index_rejects_bad_options(tmp_path: Path, option) -> None:
    """Used to hang (zero batch size or workers) or read past a missing
    index type. Now each is refused before anything is touched."""
    db = tmp_path / "db.ursa"
    samples = tmp_path / "samples"
    samples.mkdir()
    (samples / "a").write_bytes(b"hello world")
    subprocess.check_call([BUILD / "ursadb_new", db])
    proc = subprocess.run(
        [BUILD / "ursadb_index", *option, db, samples],
        capture_output=True,
        timeout=30,
    )
    assert proc.returncode == 1, proc.stderr
    topology = json.loads(db.read_text())
    assert topology["datasets"] == []


def test_index_rejects_missing_samples_dir(tmp_path: Path) -> None:
    db = tmp_path / "db.ursa"
    subprocess.check_call([BUILD / "ursadb_new", db])
    proc = subprocess.run(
        [BUILD / "ursadb_index", db, tmp_path / "nope"],
        capture_output=True,
        timeout=30,
    )
    assert proc.returncode == 1


def test_index_batches_cover_every_file(tmp_path: Path) -> None:
    """Five files in batches of two: the last batch is a short one."""
    db = tmp_path / "db.ursa"
    samples = tmp_path / "samples"
    samples.mkdir()
    for i in range(5):
        (samples / f"file{i}").write_bytes(f"sample number {i}".encode())
    subprocess.check_call([BUILD / "ursadb_new", db])
    subprocess.check_call(
        [BUILD / "ursadb_index", "-b", "2", "-w", "2", "-i", "gram3", db, samples],
        timeout=60,
    )
    datasets = json.loads(db.read_text())["datasets"]
    assert len(datasets) == 3
    total = 0
    for name in datasets:
        meta = json.loads((tmp_path / name).read_text())
        total += len(
            (tmp_path / meta["files"]).read_bytes().splitlines()
        )
    assert total == 5
