"""The daemon must survive bad input and keep answering."""

import os

import zmq

from .util import UrsadbTestContext, store_files
from .util import ursadb  # noqa


def assert_alive(ursadb: UrsadbTestContext) -> None:
    ursadb.check_request("ping;")


def ursa_path(path: bytes) -> str:
    """Spells any byte string as an ursadb string literal."""
    return "".join(f"\\x{b:02x}" for b in path)


def test_non_utf8_file_name_is_escaped(ursadb: UrsadbTestContext) -> None:
    """A file name that is not valid UTF-8 can't go into JSON as it is.
    The bad bytes are escaped as \\xNN, so the file is still reported."""
    tmpdir = os.fsencode(str(ursadb.tmpdir()))
    path = tmpdir + b"/bad\xffname"
    with open(path, "wb") as f:
        f.write(b"marker_bad_name_file")
    ursadb.check_request(f'index "{ursa_path(path)}" with [gram3];')

    result = ursadb.check_request('select "marker_bad_name";')
    expected = os.fsdecode(tmpdir) + "/bad\\xffname"
    assert result["result"]["files"] == [expected]
    assert_alive(ursadb)


def test_non_utf8_file_name_in_iterator(ursadb: UrsadbTestContext) -> None:
    """Popping a file with a bad name must not drop it, or the files popped
    with it, from the iterator."""
    tmpdir = os.fsencode(str(ursadb.tmpdir()))
    names = [b"a_good", b"b_bad\xff", b"c_good"]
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

    popped = []
    for _ in range(2):
        result = ursadb.check_request(f'iterator "{iterator}" pop 2;')
        popped += result["result"]["files"]
    prefix = os.fsdecode(tmpdir) + "/"
    assert sorted(popped) == [
        prefix + "a_good",
        prefix + "b_bad\\xff",
        prefix + "c_good",
    ]
    assert "error" in ursadb.request(f'iterator "{iterator}" pop 1;')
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
