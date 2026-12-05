"""Phase A: the daemon must survive bad input (findings K3, K4)."""

import os

import zmq

from .util import UrsadbTestContext, store_files
from .util import ursadb  # noqa


def assert_alive(ursadb: UrsadbTestContext) -> None:
    ursadb.check_request("ping;")


def test_non_utf8_file_name_is_an_error(ursadb: UrsadbTestContext) -> None:
    """K3: a file name that is not valid UTF-8 used to kill the daemon when
    the reply was serialized. It must be an error reply instead."""
    tmpdir = ursadb.tmpdir()
    path = os.fsencode(str(tmpdir)) + b"/bad\xffname"
    with open(path, "wb") as f:
        f.write(b"marker_k3_file")
    escaped = "".join(f"\\x{b:02x}" for b in path)
    ursadb.check_request(f'index "{escaped}" with [gram3];')

    result = ursadb.request('select "marker_k3";')
    assert "error" in result
    assert_alive(ursadb)


def test_bad_numbers_are_parse_errors(ursadb: UrsadbTestContext) -> None:
    """K4a: out-of-range numbers used to throw past the error handler."""
    for cmd in [
        'iterator "abc" pop 99999999999999999999999;',
        'config set "merge_max_files" 99999999999999999999999;',
        'select min 99999999999 of ("abc");',
    ]:
        assert "error" in ursadb.request(cmd)
    assert_alive(ursadb)


def test_malformed_frames(ursadb: UrsadbTestContext) -> None:
    """K4b: a client that sends the wrong number of frames must not
    desynchronise or kill the daemon."""
    ctx = zmq.Context()
    for frames in ([b"ping;", b"extra"], [b"a", b"b", b"c"], [b""]):
        sock = ctx.socket(zmq.DEALER)
        sock.setsockopt(zmq.LINGER, 0)
        sock.connect(ursadb.backend)
        sock.send_multipart(frames)
        sock.close()
    assert_alive(ursadb)


def test_deep_queries(ursadb: UrsadbTestContext) -> None:
    """K4c: absurdly deep queries are rejected; real-sized ones still run."""
    store_files(ursadb, "gram3", {"file0": b"abcd", "file1": b"efgh"})
    deep = "select " + " & ".join(['"abcd"'] * 100000) + ";"
    assert "error" in ursadb.request(deep)
    nested = "select " + "(" * 100000 + '"abcd"' + ")" * 100000 + ";"
    assert "error" in ursadb.request(nested)

    # A 5,000-term OR chain, as a large rule pack produces, still works.
    real = "select " + " | ".join(['"abcd"'] * 5000) + ";"
    result = ursadb.check_request(real)
    assert len(result["result"]["files"]) == 1
    assert_alive(ursadb)
