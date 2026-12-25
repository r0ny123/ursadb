# Use segments from Python

Query index segments from Python with the `ursadb` binding. mquery uses this binding; it opens and queries segments but does not build them, so use [`ursadb build`](build-an-index.md) for that.

## Install

The `ursadb` package on PyPI is a different project. Install from a checkout; this compiles the Rust code, so you need the same toolchain as for [building `ursadb`](../get-started/install.md#build-from-source). The binding needs Python 3.10 or later.

```sh
pip install ./crates/ursadb-py
```

For work on the binding itself, the repository's development environment, which needs Python 3.12 or later, builds it in place:

```sh
uv run --locked maturin develop --release --locked -m crates/ursadb-py/Cargo.toml
uv run --locked python -m pytest -q crates/ursadb-py/tests
```

## Query a segment

```python
import json

import ursadb

segment = ursadb.open("bin.seg")
print(segment.file_count)

query = json.dumps({"lit": b"GNU coreutils".hex()})
ids, complete = ursadb.select([segment], query)
print(len(ids), complete, ids[:5])
```

```text
777
105 True [4, 46, 55, 56, 57]
```

Open each segment once and reuse the object. Opening is cheap, but passing a path instead opens the segment again on every call. Paths are allowed: `ursadb.select(["bin.seg"], query)` works too.

A deadline stops a long query:

```python
ids, complete = ursadb.select([segment], query, deadline_ms=500)
if not complete:
    ...  # ids may be missing matches: treat this as a failed query
```

`with_bytes=True` also returns the bytes the query read:

```python
ids, complete, touched = ursadb.select([segment], query, with_bytes=True)
print(touched)
```

```text
122880
```

### Get packed ids

`select_ids` returns the sorted ids as bytes, eight per id, little-endian:

```python
import struct

packed, complete = ursadb.select_ids([segment], query)
ids = struct.unpack(f"<{len(packed) // 8}Q", packed)
```

It takes the same `deadline_ms` and keyword-only `with_bytes` as `select`.

### Count without collecting ids

`select_count` returns `(count, complete)` and does not build the id list:

```python
count, complete = ursadb.select_count([segment], query)
```

Each catalog id must occur at most once across the segments passed to it. It has no `with_bytes` option.

## API

The module exports four functions and one class. The query string is described in [Query IR](../reference/query.md), and the command line equivalent is in [ursadb command line](../reference/cli.md). [CLI and Python binding](../internals/cli-and-python.md) explains how both front ends reach the same query engine.

### `ursadb.open(path, fast_dir=None)`

Opens one segment file and returns a `Segment`. Opening maps the file and checks its header; everything else is checked when it is first read. With `fast_dir`, everything but the rows and tiles is read from the segment's [fast copy](../reference/cli.md#ursadb-fast-copy) there, if it has a current one.

### `class ursadb.Segment(path, fast_dir=None)`

An open, immutable segment. `Segment(path, fast_dir)` and the static method `Segment.open(path, fast_dir)` do the same as `ursadb.open(path, fast_dir)`.

| Member | Type | Meaning |
| --- | --- | --- |
| `file_count` | `int` | Number of files in the segment. |
| `capabilities` | `int` | Capability bits from the header; see [Segment file format](../reference/segment-format.md#header). `15`, plus `32` if it is chunked and `128` if some files are packed. |
| `digest` | `bytes` | SHA-256 that stands for the whole content of the segment. |
| `chunking` | tuple or `None` | Window and shortest, average and longest chunk length of a chunked segment. |
| `byte_len` | `int` | Size of the segment file in bytes. |
| `verify()` | `None` | Full check, as [`ursadb verify`](verify-a-segment.md) does. Raises on the first problem. Releases the GIL. |
| `verify_checksums()` | `None` | Checks the header and every page against their checksums. Catches bit rot and truncation, but not what a faulty writer wrote. Not a substitute for `verify()`. Releases the GIL. |

### `ursadb.select(segments, ir, deadline_ms=None, *, with_bytes=False)`

| Parameter | Type | Meaning |
| --- | --- | --- |
| `segments` | iterable | `Segment` objects or file paths, mixed as you like. Paths are opened for this call only. |
| `ir` | `str` | The query as a JSON string; see [Query IR](../reference/query.md). |
| `deadline_ms` | `int` or `None` | Stop after this many milliseconds. |
| `with_bytes` | `bool`, keyword only | Also return the bytes the query read. |

Returns `(ids, complete)`, or `(ids, complete, bytes_touched)` with `with_bytes=True`:

- `ids`: a sorted list of distinct catalog ids;
- `complete`: `False` if the deadline ran out first; `ids` may then be missing matches;
- `bytes_touched`: the bytes of the distinct segment file pages the query read: directory, rows, tiles, sizes and catalog ids. That is what it reads from disk with a cold page cache, not counting read-ahead.

### `ursadb.select_ids(segments, ir, deadline_ms=None, *, with_bytes=False)`

Same parameters and return shape as `select`, except that `ids` is a `bytes` object with each catalog id as a little-endian u64. Use it to hand ids to native code without building Python integers.

### `ursadb.select_count(segments, ir, deadline_ms=None)`

Same `segments`, `ir` and `deadline_ms` parameters. Returns `(count, complete)`. It does not read catalog ids, and requires that each catalog id occurs in at most one of the segments.

<a id="exceptions"></a>

### GIL and errors

`select`, `select_ids` and `select_count` release the GIL while they open paths and run the query. `verify()` and `verify_checksums()` release it while they read. `open()` does not. Other Python threads keep running during the released stretches.

| Exception | When |
| --- | --- |
| `ValueError` | An invalid query (`invalid query: unsupported IR node {"lit":"zz"}`), or a damaged or unknown segment (`checksum mismatch in header`). |
| `OSError` | A segment file that cannot be opened or read, including input/output errors during a query. |
| `TypeError` | An item of `segments` that is neither a `Segment` nor a path. |
| `OverflowError` | A negative `deadline_ms`. |

## Related

- [CLI and Python binding](../internals/cli-and-python.md)
- [Query IR](../reference/query.md)
- [Query segments](query-segments.md)
- [ursadb command line](../reference/cli.md)
