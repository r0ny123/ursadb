import json
import subprocess
from pathlib import Path

from .util import UrsadbTestContext, store_files, check_query
from .util import ursadb  # noqa

BUILD = Path(__file__).parent.parent / "build"


def restart(ursadb: UrsadbTestContext) -> None:
    ursadb.ursadb.terminate()
    ursadb.ursadb.wait()
    ursadb.ursadb = subprocess.Popen([BUILD / "ursadb", ursadb.db, ursadb.backend])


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
