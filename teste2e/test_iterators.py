from .util import UrsadbTestContext, store_files
from .util import ursadb  # noqa


def test_pop(ursadb: UrsadbTestContext) -> None:
    store_files(
        ursadb,
        "gram3",
        {"file0": b"file0", "file1": b"file1", "file2": b"file2"},
    )
    response = ursadb.check_request(
        'select into iterator "file";',
        {"mode": "iterator", "file_count": 3, "iterator": "#UNK#"},
    )
    iterator = response["result"]["iterator"]

    ursadb.check_request(
        f'iterator "{iterator}" pop 1;',
        {"files": [], "iterator_position": 1, "mode": "raw", "total_files": 3},
    )
    ursadb.check_request(
        f'iterator "{iterator}" pop 1;',
        {"files": [], "iterator_position": 2, "mode": "raw", "total_files": 3},
    )
    ursadb.check_request(
        f'iterator "{iterator}" pop 1;',
        {"files": [], "iterator_position": 3, "mode": "raw", "total_files": 3},
    )
    result = ursadb.request(f'iterator "{iterator}" pop 1;')
    assert "error" in result
    assert result["error"]["retry"] is False


def test_pop_missing_data_file_is_an_error(ursadb: UrsadbTestContext) -> None:
    """C4: a deleted iterator data file must fail loudly, never return
    padded empty names that a client reads as end of stream."""
    store_files(
        ursadb,
        "gram3",
        {"file0": b"file0", "file1": b"file1", "file2": b"file2"},
    )
    response = ursadb.check_request(
        'select into iterator "file";',
        {"mode": "iterator", "file_count": 3, "iterator": "#UNK#"},
    )
    iterator = response["result"]["iterator"]
    data_files = list(ursadb.ursadb_dir.glob(f"iterator.{iterator}.*"))
    assert len(data_files) == 1
    data_files[0].unlink()

    result = ursadb.request(f'iterator "{iterator}" pop 3;')
    assert "error" in result


def test_pop_truncated_data_file_is_an_error(ursadb: UrsadbTestContext) -> None:
    """C4: a truncated iterator data file must fail, not return fewer names."""
    store_files(
        ursadb,
        "gram3",
        {"file0": b"file0", "file1": b"file1", "file2": b"file2"},
    )
    response = ursadb.check_request(
        'select into iterator "file";',
        {"mode": "iterator", "file_count": 3, "iterator": "#UNK#"},
    )
    iterator = response["result"]["iterator"]
    data_file = list(ursadb.ursadb_dir.glob(f"iterator.{iterator}.*"))[0]
    first_line = data_file.read_bytes().split(b"\n")[0]
    data_file.write_bytes(first_line + b"\n")

    first = ursadb.request(f'iterator "{iterator}" pop 1;')
    assert "error" not in first
    assert len(first["result"]["files"]) == 1
    second = ursadb.request(f'iterator "{iterator}" pop 2;')
    assert "error" in second
