import json
import os
import shutil
import signal
import subprocess
import tempfile
from pathlib import Path
from typing import Dict

import pytest

from .util import UrsadbTestContext, store_files, check_query
from .util import ursadb  # noqa

BUILD = Path(__file__).parent.parent / "build"


def restart(ursadb: UrsadbTestContext) -> None:
    ursadb.ursadb.terminate()
    ursadb.ursadb.wait()
    ursadb.ursadb = subprocess.Popen([BUILD / "ursadb", ursadb.db, ursadb.backend])


@pytest.fixture(scope="module")
def faultshim():
    """Builds the LD_PRELOAD library that injects I/O errors"""
    cc = shutil.which("cc")
    if cc is None:
        pytest.skip("no C compiler to build the fault injection library")
    outdir = Path(tempfile.mkdtemp())
    shim = outdir / "faultshim.so"
    source = Path(__file__).parent / "faultshim.c"
    subprocess.check_call([cc, "-shared", "-fPIC", "-o", shim, source, "-ldl"])
    yield shim
    shutil.rmtree(outdir)


def run_with_fault(
    ursadb: UrsadbTestContext, shim: Path, fault: Dict[str, str]
) -> subprocess.Popen:
    marker = ursadb.tmpdir() / "fired"
    marker_fd = os.open(marker, os.O_WRONLY | os.O_CREAT, 0o600)
    env = dict(os.environ, LD_PRELOAD=str(shim), FAULT_MARKER_FD=str(marker_fd))
    # A sanitizer runtime must come first in the library list otherwise.
    env["ASAN_OPTIONS"] = env.get("ASAN_OPTIONS", "") + ":verify_asan_link_order=0"
    env.update(fault)
    process = subprocess.Popen(
        [BUILD / "ursadb", ursadb.db, ursadb.backend], env=env, pass_fds=(marker_fd,)
    )
    os.close(marker_fd)
    process.fault_marker = marker
    return process


def check_fault_fired(process: subprocess.Popen) -> None:
    if process.fault_marker.stat().st_size == 0:
        pytest.skip("the fault injection library is not used by this build")


def wait_for_exit(process: subprocess.Popen) -> int:
    try:
        return process.wait(timeout=30)
    except subprocess.TimeoutExpired:
        check_fault_fired(process)
        raise


def test_failed_commit_replies_with_error(ursadb: UrsadbTestContext) -> None:
    """A change that can't be saved must not be reported as a success"""
    ursadb.check_request("ping;")  # make sure the database is loaded
    saved = ursadb.db.with_name("saved.ursa")
    ursadb.db.rename(saved)
    ursadb.db.mkdir()

    response = ursadb.request('config set "query_max_ngram" 32;')
    assert "error" in response

    # The daemon keeps serving, and the change was not applied.
    ursadb.check_request(
        'config get "query_max_ngram";', {"keys": {"query_max_ngram": 16}}
    )

    ursadb.db.rmdir()
    saved.rename(ursadb.db)
    ursadb.check_request('config set "query_max_ngram" 32;')
    assert json.loads(ursadb.db.read_text())["config"]["query_max_ngram"] == 32


def test_unreadable_dataset_is_quarantined(ursadb: UrsadbTestContext) -> None:
    """One broken dataset does not stop the rest of the database"""
    store_files(ursadb, "gram3", {"bad": b"abcdefgh"})
    (bad,) = json.loads(ursadb.db.read_text())["datasets"]
    store_files(ursadb, "gram3", {"good1": b"abcdefgh"})
    store_files(ursadb, "gram3", {"good2": b"abcdefgh"})
    datasets = json.loads(ursadb.db.read_text())["datasets"]
    assert len(datasets) == 3

    bad_meta = json.loads((ursadb.ursadb_dir / bad).read_text())
    (bad_index,) = bad_meta["indices"]
    bad_files = [bad, bad_index, bad_meta["files"]]
    with open(ursadb.ursadb_dir / bad_index, "r+b") as f:
        f.truncate(100)

    restart(ursadb)
    check_query(ursadb, '"abcdefgh"', ["good1", "good2"])

    # A save of the db file keeps the quarantined dataset listed.
    ursadb.check_request('config set "query_max_ngram" 32;')
    assert bad in json.loads(ursadb.db.read_text())["datasets"]

    ursadb.ursadb.terminate()
    ursadb.ursadb.wait()

    # Trim refuses to run, compact only merges the readable datasets.
    trim = subprocess.run([BUILD / "ursadb_trim", "--confirm", ursadb.db])
    assert trim.returncode != 0
    subprocess.check_call([BUILD / "ursadb_compact", ursadb.db])

    datasets = json.loads(ursadb.db.read_text())["datasets"]
    assert len(datasets) == 2
    assert bad in datasets
    for fname in bad_files:
        assert (ursadb.ursadb_dir / fname).is_file()

    ursadb.ursadb = subprocess.Popen([BUILD / "ursadb", ursadb.db, ursadb.backend])
    check_query(ursadb, '"abcdefgh"', ["good1", "good2"])

    # The quarantined dataset is reported, and indexing refuses to run,
    # because it can't see the files of that dataset.
    status = ursadb.check_request("status;")
    assert status["result"]["quarantined_datasets"] == [bad]
    topology = ursadb.check_request("topology;")
    assert topology["result"]["quarantined_datasets"] == [bad]
    assert len(topology["result"]["datasets"]) == 1
    store_files(ursadb, "gram3", {"new": b"abcdefgh"}, expect_error=True)
    response = ursadb.request(f'index "{ursadb.ursadb_dir / bad}";')
    assert "quarantined" in response["error"]["message"]
    assert len(json.loads(ursadb.db.read_text())["datasets"]) == 2


def test_select_reports_quarantined_datasets(ursadb: UrsadbTestContext) -> None:
    """A select that skipped a quarantined dataset says so"""
    store_files(ursadb, "gram3", {"bad": b"abcdefgh"})
    (bad,) = json.loads(ursadb.db.read_text())["datasets"]
    store_files(ursadb, "gram3", {"good": b"abcdefgh"})

    raw = ursadb.check_request('select "abcdefgh";')
    assert "quarantined_datasets" not in raw["result"]

    bad_meta = json.loads((ursadb.ursadb_dir / bad).read_text())
    (bad_index,) = bad_meta["indices"]
    with open(ursadb.ursadb_dir / bad_index, "r+b") as f:
        f.truncate(100)
    restart(ursadb)

    raw = ursadb.check_request('select "abcdefgh";')
    assert len(raw["result"]["files"]) == 1
    assert raw["result"]["quarantined_datasets"] == [bad]

    it = ursadb.check_request('select into iterator "abcdefgh";')
    assert it["result"]["mode"] == "iterator"
    assert it["result"]["quarantined_datasets"] == [bad]

    popped = ursadb.check_request(f'iterator "{it["result"]["iterator"]}" pop 10;')
    assert len(popped["result"]["files"]) == 1
    assert popped["result"]["quarantined_datasets"] == [bad]


def test_pop_reports_datasets_missed_by_the_iterator(
    ursadb: UrsadbTestContext,
) -> None:
    """The iterator remembers what it skipped, even after a repair"""
    store_files(ursadb, "gram3", {"bad": b"abcdefgh"})
    (bad,) = json.loads(ursadb.db.read_text())["datasets"]
    store_files(ursadb, "gram3", {"good1": b"abcdefgh"})
    store_files(ursadb, "gram3", {"good2": b"abcdefgh"})

    bad_meta = json.loads((ursadb.ursadb_dir / bad).read_text())
    (bad_index,) = bad_meta["indices"]
    index_path = ursadb.ursadb_dir / bad_index
    good_bytes = index_path.read_bytes()
    with open(index_path, "r+b") as f:
        f.truncate(100)
    restart(ursadb)

    it = ursadb.check_request('select into iterator "abcdefgh";')
    assert it["result"]["quarantined_datasets"] == [bad]
    iterator = it["result"]["iterator"]

    # Repair the dataset and restart: nothing is quarantined any more...
    index_path.write_bytes(good_bytes)
    restart(ursadb)
    assert ursadb.check_request("status;")["result"]["quarantined_datasets"] == []

    # ...but the iterator was built without it, and the pop says so. The
    # first pop only partly drains it, so its metadata gets rewritten.
    popped = ursadb.check_request(f'iterator "{iterator}" pop 1;')
    assert len(popped["result"]["files"]) == 1
    assert popped["result"]["quarantined_datasets"] == [bad]

    # The list survives the rewrite and another restart.
    restart(ursadb)
    popped = ursadb.check_request(f'iterator "{iterator}" pop 1;')
    assert len(popped["result"]["files"]) == 1
    assert popped["result"]["quarantined_datasets"] == [bad]

    # A select made after the repair sees both datasets and reports nothing.
    raw = ursadb.check_request('select "abcdefgh";')
    assert len(raw["result"]["files"]) == 3
    assert "quarantined_datasets" not in raw["result"]


def test_transient_error_on_load_fails_startup(
    ursadb: UrsadbTestContext, faultshim: Path
) -> None:
    """An I/O error that may go away doesn't quarantine a dataset"""
    store_files(ursadb, "gram3", {"first": b"abcdefgh"})
    store_files(ursadb, "gram3", {"second": b"abcdefgh"})
    datasets = json.loads(ursadb.db.read_text())["datasets"]
    first_meta = json.loads((ursadb.ursadb_dir / datasets[0]).read_text())
    (first_index,) = first_meta["indices"]
    ursadb.ursadb.terminate()
    ursadb.ursadb.wait()

    ursadb.ursadb = run_with_fault(ursadb, faultshim, {"FAULT_OPEN_MATCH": first_index})
    assert wait_for_exit(ursadb.ursadb) != 0
    check_fault_fired(ursadb.ursadb)
    assert json.loads(ursadb.db.read_text())["datasets"] == datasets

    # Once the error is gone, every dataset is loaded again.
    ursadb.ursadb = subprocess.Popen([BUILD / "ursadb", ursadb.db, ursadb.backend])
    check_query(ursadb, '"abcdefgh"', ["first", "second"])
    status = ursadb.check_request("status;")
    assert status["result"]["quarantined_datasets"] == []


def test_missing_file_on_load_quarantines(
    ursadb: UrsadbTestContext, faultshim: Path
) -> None:
    """A referenced file that doesn't exist quarantines its dataset"""
    store_files(ursadb, "gram3", {"first": b"abcdefgh"})
    store_files(ursadb, "gram3", {"second": b"abcdefgh"})
    datasets = json.loads(ursadb.db.read_text())["datasets"]
    first_meta = json.loads((ursadb.ursadb_dir / datasets[0]).read_text())
    (first_index,) = first_meta["indices"]
    ursadb.ursadb.terminate()
    ursadb.ursadb.wait()

    ursadb.ursadb = run_with_fault(
        ursadb, faultshim, {"FAULT_OPEN_MATCH": first_index, "FAULT_OPEN_ERRNO": "2"}
    )
    ursadb.check_request("ping;")
    check_fault_fired(ursadb.ursadb)
    check_query(ursadb, '"abcdefgh"', ["second"])
    status = ursadb.check_request("status;")
    assert status["result"]["quarantined_datasets"] == [datasets[0]]


def test_failure_after_rename_stops_the_daemon(
    ursadb: UrsadbTestContext, faultshim: Path
) -> None:
    """If the new db file is in place but not durable, the daemon stops"""
    ursadb.check_request("ping;")
    ursadb.ursadb.terminate()
    ursadb.ursadb.wait()

    # Fail the fsync of the directory, after the db file was renamed.
    ursadb.ursadb = run_with_fault(
        ursadb, faultshim, {"FAULT_FSYNC_MATCH": str(ursadb.ursadb_dir)}
    )
    ursadb.check_request("ping;")
    sock = ursadb.start_request('config set "query_max_ngram" 32;')
    assert wait_for_exit(ursadb.ursadb) == -signal.SIGABRT
    sock.close()

    # The db file on disk is the only state, and it has the change.
    assert json.loads(ursadb.db.read_text())["config"]["query_max_ngram"] == 32
    ursadb.ursadb = subprocess.Popen([BUILD / "ursadb", ursadb.db, ursadb.backend])
    ursadb.check_request(
        'config get "query_max_ngram";', {"keys": {"query_max_ngram": 32}}
    )
