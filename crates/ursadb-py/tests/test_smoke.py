import json
import mmap
from pathlib import Path
import struct
import subprocess

import pytest
import ursadb

ROOT = Path(__file__).resolve().parents[3]
FILES = [b"hello stage two", "wide text".encode("utf-16-le"), b"abc", b""]


def build(tmp_path, *options):
    """A segment of FILES with catalog ids from 1000."""
    lines = []
    for number, data in enumerate(FILES):
        path = tmp_path / f"file{number}"
        path.write_bytes(data)
        lines.append(f"{1000 + number}\t{path}\n")
    manifest = tmp_path / "manifest"
    manifest.write_text("".join(lines))
    segment = tmp_path / "segment"
    run = ["cargo", "run", "--quiet", "--locked", "--package", "ursadb", "--"]
    subprocess.run([*run, "build", segment, manifest, *options], cwd=ROOT, check=True)
    return segment


@pytest.fixture(scope="module")
def path(tmp_path_factory):
    return build(tmp_path_factory.mktemp("plain"))


def test_select(path):
    seg = ursadb.open(path)
    assert seg.file_count == 4
    assert ursadb.select([seg], '{"lit":"68656c6c"}') == ([1000], True)
    assert ursadb.select([str(path)], '"all"') == ([1000, 1001, 1002, 1003], True)
    wide = {"lit": "wide".encode("utf-16-le").hex()}
    assert ursadb.select([seg], json.dumps(wide)) == ([1001], True)
    # On a segment that is not chunked, a `near` is the node it wraps.
    near = {"near": {"lit": "68656c6c"}, "span": 4}
    assert ursadb.select([seg], json.dumps(near)) == ([1000], True)


def test_select_with_bytes(path):
    seg = ursadb.open(path)
    ids, complete, touched = ursadb.select([seg], '{"lit":"68656c6c"}', with_bytes=True)
    assert (ids, complete) == ([1000], True)
    pages = -(-seg.byte_len // mmap.PAGESIZE)
    assert 0 < touched <= pages * mmap.PAGESIZE


def test_select_ids_matches_the_list_api(path):
    seg = ursadb.open(path)
    segments = [path, seg]
    for ir in ('"all"', '{"lit":"68656c6c"}', '{"lit":"00000000"}'):
        ids, complete, touched = ursadb.select(segments, ir, with_bytes=True)
        packed, packed_complete, packed_touched = ursadb.select_ids(segments, ir, with_bytes=True)
        assert isinstance(packed, bytes)
        assert packed == struct.pack(f"<{len(ids)}Q", *ids)
        assert (packed_complete, packed_touched) == (complete, touched)
    assert ursadb.select_ids([seg], '"all"', 0) == (b"", False)


def test_select_count_on_unique_catalog_ids(path):
    seg = ursadb.open(path)
    assert ursadb.select_count([path], '"all"') == (4, True)
    assert ursadb.select_count([seg], '{"lit":"68656c6c"}') == (1, True)
    assert ursadb.select_count([seg], '{"lit":"00000000"}') == (0, True)
    assert ursadb.select_count([seg], '"all"', 0) == (0, False)


def test_unknown_ir_is_refused(path):
    with pytest.raises(ValueError):
        ursadb.select([ursadb.open(path)], '{"lit":"68656c6c","nocase":true}')


def test_verify_checksums_rejects_a_damaged_page(path, tmp_path):
    ursadb.open(path).verify_checksums()
    data = bytearray(path.read_bytes())
    data[4096] ^= 1
    damaged = tmp_path / "damaged"
    damaged.write_bytes(data)
    with pytest.raises(ValueError, match="checksum"):
        ursadb.open(damaged).verify_checksums()


def test_open_reads_a_fast_copy(path, tmp_path):
    run = ["cargo", "run", "--quiet", "--locked", "--package", "ursadb", "--"]
    subprocess.run([*run, "fast-copy", path, tmp_path], cwd=ROOT, check=True)
    seg = ursadb.open(path, fast_dir=tmp_path)
    assert ursadb.select([seg], '{"lit":"68656c6c"}') == ([1000], True)


def test_a_segment_says_what_it_is(path, tmp_path):
    seg = ursadb.open(path)
    assert isinstance(seg.digest, bytes) and len(seg.digest) == 32
    assert seg.digest == ursadb.open(path).digest
    assert seg.chunking is None and seg.capabilities & 32 == 0
    chunked = ursadb.open(build(tmp_path, "--chunk-bytes", "4096"))
    assert chunked.chunking == (256, 1024, 4096, 32768) and chunked.capabilities & 32
    assert chunked.digest != seg.digest
