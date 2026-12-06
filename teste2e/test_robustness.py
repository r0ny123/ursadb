"""The daemon must survive bad input and keep answering."""

import base64
import os

import zmq

from .util import UrsadbTestContext, store_files
from .util import ursadb  # noqa


def assert_alive(ursadb: UrsadbTestContext) -> None:
    ursadb.check_request("ping;")


def ursa_path(path: bytes) -> str:
    """Spells any byte string as an ursadb string literal."""
    return "".join(f"\\x{b:02x}" for b in path)


def decode_result_paths(result: dict) -> list[bytes]:
    files = result["files"]
    raw_names = result.get("raw_names", {})
    out = []
    for idx, name in enumerate(files):
        key = str(idx)
        if key in raw_names:
            out.append(base64.b64decode(raw_names[key]))
        else:
            out.append(name.encode("utf-8"))
    return out


def test_non_utf8_file_name_round_trips(ursadb: UrsadbTestContext) -> None:
    """Non-UTF-8 bytes in file names stay lossy \\xNN in `files` for old
    clients while `raw_names` carries exact base64 bytes for non-UTF-8 entries
    and is omitted when every name is valid UTF-8."""
    tmpdir = os.fsencode(str(ursadb.tmpdir()))
    names = [
        b"bad\xff\x80name",
        "zażółć".encode(),
        b"lit\\udcff\\xff",
    ]
    for name in names:
        with open(tmpdir + b"/" + name, "wb") as f:
            f.write(b"marker_bad_name_file_" + name)
    paths = " ".join(f'"{ursa_path(tmpdir + b"/" + n)}"' for n in names)
    ursadb.check_request(f"index {paths} with [gram3];")

    result = ursadb.check_request('select "marker_bad_name_file_";')
    res = result["result"]
    assert len(res["raw_names"]) == 1
    returned_bytes = decode_result_paths(res)
    assert sorted(returned_bytes) == sorted(tmpdir + b"/" + n for n in names)
    bad_idx = res["files"].index(os.fsdecode(tmpdir) + "/bad\\xff\\x80name")
    assert list(res["raw_names"].keys()) == [str(bad_idx)]
    for raw_path in returned_bytes:
        with open(raw_path, "rb") as f:
            assert f.read() == b"marker_bad_name_file_" + raw_path.rsplit(b"/", 1)[1]

    utf8_only = ursadb.check_request('select "marker_bad_name_file_za";')
    assert "raw_names" not in utf8_only["result"]
    assert_alive(ursadb)


def test_non_utf8_file_name_in_iterator(ursadb: UrsadbTestContext) -> None:
    """Popping a file with a bad name preserves exact bytes via `raw_names`
    for it and keeps valid UTF-8 names untouched."""
    tmpdir = os.fsencode(str(ursadb.tmpdir()))
    names = [b"a_good", b"b_bad\xff\x80", "c_zażółć".encode()]
    for name in names:
        with open(tmpdir + b"/" + name, "wb") as f:
            f.write(b"marker_iterator_file")
    paths = " ".join(f'"{ursa_path(tmpdir + b"/" + n)}"' for n in names)
    ursadb.check_request(f"index {paths} with [gram3];")

    response = ursadb.check_request(
        'select into iterator "marker_iterator";',
        {"mode": "iterator", "file_count": 3, "iterator": "#UNK#"},
    )
    iterator = response["result"]["iterator"]

    popped_bytes = []
    for _ in range(2):
        result = ursadb.check_request(f'iterator "{iterator}" pop 2;')
        popped_bytes += decode_result_paths(result["result"])
    assert sorted(popped_bytes) == [tmpdir + b"/" + n for n in names]
    assert "error" in ursadb.request(f'iterator "{iterator}" pop 1;')
    assert_alive(ursadb)


def test_raw_invalid_utf8_request_returns_error(ursadb: UrsadbTestContext) -> None:
    """A malformed request containing raw invalid UTF-8 bytes produces an error
    reply instead of crashing on error serialisation."""
    ctx = zmq.Context()
    sock = ctx.socket(zmq.REQ)
    sock.setsockopt(zmq.LINGER, 0)
    sock.setsockopt(zmq.RCVTIMEO, 10000)
    sock.connect(ursadb.backend)
    sock.send(b'select "\xff\x80";')
    reply = sock.recv_string()
    sock.close()
    assert '"error"' in reply
    assert_alive(ursadb)


def test_bad_numbers_are_parse_errors(ursadb: UrsadbTestContext) -> None:
    """Out-of-range numbers are reported as parse errors."""
    for cmd in [
        'iterator "abc" pop 99999999999999999999999;',
        'config set "merge_max_files" 99999999999999999999999;',
        'select min 99999999999 of ("abc");',
    ]:
        assert "error" in ursadb.request(cmd)
    assert_alive(ursadb)


def test_malformed_frames(ursadb: UrsadbTestContext) -> None:
    """A client that sends the wrong number of frames gets an error reply,
    and must not desynchronise or kill the daemon."""
    ctx = zmq.Context()
    for frames in ([b"ping;", b"extra"], [b"a", b"b", b"c"], [b""]):
        sock = ctx.socket(zmq.DEALER)
        sock.setsockopt(zmq.LINGER, 0)
        sock.setsockopt(zmq.RCVTIMEO, 10000)
        sock.connect(ursadb.backend)
        sock.send_multipart(frames)
        reply = sock.recv_multipart()
        sock.close()
        assert reply[0] == b""
        assert b"Malformed request" in reply[-1]
    assert_alive(ursadb)


def test_deep_queries(ursadb: UrsadbTestContext) -> None:
    """Deeply nested queries are rejected; long flat chains still run."""
    store_files(ursadb, "gram3", {"file0": b"abcd", "file1": b"efgh"})
    nested = "select " + "(" * 100000 + '"abcd"' + ")" * 100000 + ";"
    assert "error" in ursadb.request(nested)
    alternating = "select " + '"abcd" & "abcd" | ' * 50000 + '"abcd";'
    assert "error" in ursadb.request(alternating)
    assert_alive(ursadb)

    # Long chains of one operator, as a large rule pack produces, still work.
    for op in [" | ", " & "]:
        chain = "select " + op.join(['"abcd"'] * 100000) + ";"
        result = ursadb.check_request(chain)
        assert len(result["result"]["files"]) == 1
    assert_alive(ursadb)


def test_nested_min_of_near_the_limit(ursadb: UrsadbTestContext) -> None:
    """Nesting up to the limit is accepted, one level more is rejected."""
    store_files(ursadb, "gram3", {"file0": b"abcd", "file1": b"efgh"})

    def nested_min_of(depth: int) -> str:
        return "select " + "min 1 of (" * depth + '"abcd"' + ")" * depth + ";"

    result = ursadb.check_request(nested_min_of(1000))
    assert len(result["result"]["files"]) == 1
    assert "error" in ursadb.request(nested_min_of(1001))
    assert_alive(ursadb)
