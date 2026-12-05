from .util import UrsadbTestContext, store_files, check_query
from .util import ursadb  # noqa
import struct
import subprocess
from pathlib import Path


def size_files(ursadb: UrsadbTestContext):
    return sorted(ursadb.ursadb_dir.glob("sizes.*"))


def read_sizes(path: Path):
    raw = path.read_bytes()
    magic, version, count = struct.unpack("<4sIQ", raw[:16])
    assert magic == b"SIZE"
    assert version == 2
    assert len(raw) == 24 + 8 * count
    return list(struct.unpack(f"<{count}Q", raw[24:]))


def test_filesize_leaf(ursadb: UrsadbTestContext) -> None:
    """ Sizes are recorded at index time, narrow queries, survive compact. """
    first = {
        "tiny": b"needle",
        "kb": b"needle" + b"a" * 1018,
        "other": b"haystack" * 10,
    }
    second = {
        "exact": b"needle" + b"b" * 4090,
        "over": b"needle" + b"c" * 4091,
        "big": b"needle" + b"d" * 100000,
    }
    store_files(ursadb, "gram3", first)
    store_files(ursadb, "gram3", second)
    assert len(size_files(ursadb)) == 2
    assert sorted(sum((read_sizes(p) for p in size_files(ursadb)), [])) == sorted(
        len(v) for v in {**first, **second}.values()
    )

    def check_all():
        everything = ["tiny", "kb", "exact", "over", "big"]
        check_query(ursadb, '"needle"', everything)
        check_query(ursadb, '"needle" & filesize < 4096', ["tiny", "kb"])
        check_query(ursadb, '"needle" & filesize <= 4096', ["tiny", "kb", "exact"])
        check_query(ursadb, 'filesize <= 4096 & "needle"', ["tiny", "kb", "exact"])
        check_query(ursadb, '"needle" & filesize > 4096', ["over", "big"])
        check_query(ursadb, '"needle" & filesize >= 4096', ["exact", "over", "big"])
        check_query(
            ursadb, '"needle" & filesize >= 1024 & filesize <= 4096', ["kb", "exact"]
        )
        check_query(ursadb, '"needle" & filesize < 6', [])
        check_query(ursadb, '"needle" & filesize <= 6', ["tiny"])
        check_query(ursadb, "filesize < 100", ["tiny", "other"])
        check_query(ursadb, '"haystack" | filesize < 7', ["tiny", "other"])
        check_query(
            ursadb, '"needle" & filesize <= 18446744073709551615', everything
        )

    check_all()

    ursadb.check_request("compact all;")
    topology = ursadb.check_request("topology;")
    assert len(topology["result"]["datasets"]) == 1
    check_all()

    # The merged dataset has one size file, in the order of its file list,
    # and the size files of the merged datasets are gone.
    files = [
        Path(line).name
        for p in ursadb.ursadb_dir.glob("files.*")
        for line in p.read_text().splitlines()
    ]
    assert len(files) == 6
    (sizes_path,) = size_files(ursadb)
    assert read_sizes(sizes_path) == [len({**first, **second}[f]) for f in files]

    assert "error" in ursadb.request('select "needle" & filesize == 6;')

    # Trim knows the size file: it is neither an orphan nor missing.
    ursadb.ursadb.terminate()
    ursadb.ursadb.wait()
    trim = Path(__file__).parent.parent / "build" / "ursadb_trim"
    result = subprocess.run(
        [trim, ursadb.db], stdout=subprocess.PIPE, stderr=subprocess.STDOUT
    )
    assert result.returncode == 0
    assert b"nothing to do" in result.stdout
    assert sizes_path.exists()


def test_filesize_unknown_stays_candidate(ursadb: UrsadbTestContext) -> None:
    """ A dataset whose size file is lost answers as if it had none. """
    store_files(ursadb, "gram3", {"a": b"needle", "b": b"needle" * 100})
    check_query(ursadb, '"needle" & filesize < 10', ["a"])

    (sizes_path,) = size_files(ursadb)
    ursadb.ursadb.terminate()
    ursadb.ursadb.wait()
    sizes_path.unlink()
    ursadb.ursadb = subprocess.Popen(
        [Path(__file__).parent.parent / "build" / "ursadb", ursadb.db, ursadb.backend]
    )

    check_query(ursadb, '"needle" & filesize < 10', ["a", "b"])
    check_query(ursadb, '"needle" & filesize < 0', ["a", "b"])

    # New files still get sizes, and a merge keeps the old ones unknown.
    store_files(ursadb, "gram3", {"c": b"needle" * 200})
    check_query(ursadb, '"needle" & filesize < 10', ["a", "b"])
    ursadb.check_request("compact all;")
    check_query(ursadb, '"needle" & filesize < 10', ["a", "b"])
    check_query(ursadb, '"needle" & filesize > 10', ["a", "b", "c"])
