import json
import mmap
from pathlib import Path
import struct

import pytest
import ursadb

# The golden segment from ursadb-core: catalog ids 1000-1003 hold
# "hello stage two", "wide text" in UTF-16LE, "abc" and an empty file.
FIXTURE = Path(__file__).resolve().parents[2] / "ursadb-core/tests/fixtures/v1.seg"


def test_select():
    seg = ursadb.open(FIXTURE)
    assert seg.file_count == 4
    assert ursadb.select([seg], '{"lit":"68656c6c"}') == ([1000], True)
    assert ursadb.select([str(FIXTURE)], '"all"') == ([1000, 1001, 1002, 1003], True)
    wide = {"lit": "wide".encode("utf-16-le").hex()}
    assert ursadb.select([seg], json.dumps(wide)) == ([1001], True)
    # On a segment that is not chunked, a `near` is the node it wraps.
    near = {"near": {"lit": "68656c6c"}, "span": 4}
    assert ursadb.select([seg], json.dumps(near)) == ([1000], True)


def test_select_with_bytes():
    seg = ursadb.open(FIXTURE)
    ids, complete, touched = ursadb.select([seg], '{"lit":"68656c6c"}', with_bytes=True)
    assert (ids, complete) == ([1000], True)
    pages = -(-seg.byte_len // mmap.PAGESIZE)
    assert 0 < touched <= pages * mmap.PAGESIZE


def test_select_ids_matches_the_list_api():
    seg = ursadb.open(FIXTURE)
    segments = [FIXTURE, seg]
    for ir in ('"all"', '{"lit":"68656c6c"}', '{"lit":"00000000"}'):
        ids, complete, touched = ursadb.select(segments, ir, with_bytes=True)
        packed, packed_complete, packed_touched = ursadb.select_ids(segments, ir, with_bytes=True)
        assert isinstance(packed, bytes)
        assert packed == struct.pack(f"<{len(ids)}Q", *ids)
        assert (packed_complete, packed_touched) == (complete, touched)
    assert ursadb.select_ids([seg], '"all"', 0) == (b"", False)


def test_select_count_on_unique_catalog_ids():
    seg = ursadb.open(FIXTURE)
    assert ursadb.select_count([FIXTURE], '"all"') == (4, True)
    assert ursadb.select_count([seg], '{"lit":"68656c6c"}') == (1, True)
    assert ursadb.select_count([seg], '{"lit":"00000000"}') == (0, True)
    assert ursadb.select_count([seg], '"all"', 0) == (0, False)


def test_unknown_ir_is_refused():
    with pytest.raises(ValueError):
        ursadb.select([ursadb.open(FIXTURE)], '{"lit":"68656c6c","nocase":true}')


def test_verify_checksums_rejects_a_damaged_section(tmp_path):
    ursadb.open(FIXTURE).verify_checksums()
    data = bytearray(FIXTURE.read_bytes())
    # The first byte of the golden segment's g4 postings.
    data[232] ^= 1
    damaged = tmp_path / "damaged.seg"
    damaged.write_bytes(data)
    with pytest.raises(ValueError, match="checksum"):
        ursadb.open(damaged).verify_checksums()


def test_open_reads_a_fast_copy(tmp_path):
    data = bytearray(FIXTURE.read_bytes())
    (count,) = struct.unpack_from("<H", data, 10)
    table = [struct.unpack_from("<IIQQ", data, 32 + 24 * i) for i in range(count)]
    header_len = 32 + 24 * count + 8
    # The fast copy: the header, then every section but the posting lists (ids 0, 2, 4).
    copy = bytes(data[:header_len])
    for section, _, offset, length in table:
        if section not in (0, 2, 4):
            copy += bytes(data[offset : offset + length])
            data[offset : offset + length] = b"\xff" * length
    (tmp_path / "seg").write_bytes(data)
    (tmp_path / "seg.fast").write_bytes(copy)
    seg = ursadb.open(tmp_path / "seg", fast_dir=tmp_path)
    assert ursadb.select([seg], '{"lit":"68656c6c"}') == ([1000], True)
