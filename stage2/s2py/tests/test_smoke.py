import json
import mmap
from pathlib import Path

import pytest
import s2py

# The golden segment from s2core: catalog ids 1000-1003 hold
# "hello stage two", "wide text" in UTF-16LE, "abc" and an empty file.
FIXTURE = Path(__file__).resolve().parents[2] / "s2core/tests/fixtures/v1.s2seg"


def test_select():
    seg = s2py.open(FIXTURE)
    assert seg.file_count == 4
    assert s2py.select([seg], '{"lit":"68656c6c"}') == ([1000], True)
    assert s2py.select([str(FIXTURE)], '"all"') == ([1000, 1001, 1002, 1003], True)
    wide = {"lit": "wide".encode("utf-16-le").hex()}
    assert s2py.select([seg], json.dumps(wide)) == ([1001], True)
    # On a segment that is not chunked, a `near` is the node it wraps.
    near = {"near": {"lit": "68656c6c"}, "span": 4}
    assert s2py.select([seg], json.dumps(near)) == ([1000], True)


def test_select_with_bytes():
    seg = s2py.open(FIXTURE)
    ids, complete, touched = s2py.select([seg], '{"lit":"68656c6c"}', with_bytes=True)
    assert (ids, complete) == ([1000], True)
    pages = -(-seg.byte_len // mmap.PAGESIZE)
    assert 0 < touched <= pages * mmap.PAGESIZE


def test_unknown_ir_is_refused():
    with pytest.raises(ValueError):
        s2py.select([s2py.open(FIXTURE)], '{"lit":"68656c6c","nocase":true}')


def test_verify_checksums_rejects_a_damaged_section(tmp_path):
    s2py.open(FIXTURE).verify_checksums()
    data = bytearray(FIXTURE.read_bytes())
    # The first byte of the golden segment's g4 postings.
    data[232] ^= 1
    damaged = tmp_path / "damaged.s2seg"
    damaged.write_bytes(data)
    with pytest.raises(ValueError, match="checksum"):
        s2py.open(damaged).verify_checksums()
