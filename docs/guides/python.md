# Use segments from Python

This page shows how to install the `ursadb` binding, query segments with it, and lists its whole API. mquery uses this binding. `ursadb` opens and queries segments; it does not build them, so use [`ursadb build`](build-an-index.md) for that.

## Install

The `ursadb` package on PyPI is a different project. Install from a checkout; this compiles the Rust code, so you need the same toolchain as for [building `ursadb`](../getting-started/install.md#build-from-source). The binding needs Python 3.10 or later.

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
708
105 True [4, 19, 28, 29, 30]
```

Open each segment once and reuse the object. Opening is cheap, but passing a path instead opens the segment again on every call.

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
217088
```

## API

### `ursadb.open(path, fast_dir=None)`

Opens one segment file and returns a `Segment`. Opening maps the file and checks its header, section table and trailer; it does not read the sections. With `fast_dir`, everything but the posting lists is read from the segment's [fast copy](../reference/cli.md#ursadb-fast-copy) there, if it has a current one.

### `class ursadb.Segment(path, fast_dir=None)`

An open, immutable segment. `Segment(path, fast_dir)` and `Segment.open(path, fast_dir)` do the same as `ursadb.open(path, fast_dir)`.

| Member | Type | Meaning |
| --- | --- | --- |
| `file_count` | `int` | Number of files in the segment. |
| `capabilities` | `int` | Capability bits from the header; see [Segment file format](../reference/segment-format.md#capability-bits). `15` is g4, w4, g3 and sizes. |
| `byte_len` | `int` | Size of the segment file in bytes. |
| `verify()` | `None` | Reads the whole segment and checks it as [`ursadb verify`](verify-a-segment.md) does, raising on the first problem. Releases the GIL while it runs. |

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
- `bytes_touched`: the bytes of the distinct segment file pages the query read: directory nodes and blocks, posting lists, sizes and file ids. That is what it reads from disk with a cold page cache, not counting read-ahead.

It releases the GIL while it opens paths and runs the query, so other Python threads keep going.

### Exceptions

| Exception | When |
| --- | --- |
| `ValueError` | An invalid query (`invalid query: unsupported IR node {"lit":"zz"}`), or a damaged or unknown segment (`checksum mismatch in header`). |
| `OSError` | A segment file that cannot be opened or read. |
| `TypeError` | An item of `segments` that is neither a `Segment` nor a path. |
| `OverflowError` | A negative `deadline_ms`. |
