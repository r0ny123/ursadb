# How a query runs

`ursadb` evaluates a query tree against one or more immutable segments and
returns candidate file ids. It does not run YARA or decide whether a file
matches. This page follows a query from the command line or Python to those
ids.

![A query tree becomes gram keys, directory lookups and posting lists, then a candidate id set](../img/deep-dive-query.svg)

## Entry points

```sh
echo '{"and": [{"lit": "7f454c46"}, {"filesize_lt": 1048576}]}' \
  | ursadb select - segment.seg
```

`select` reads the query from a file, or from standard input when the path
is `-`. It prints `complete` and `true` or `false` on the first line, then
one candidate file id per line.

The Python binding has `ursadb.open`, `ursadb.Segment`, `ursadb.select`,
`ursadb.select_ids` and `ursadb.select_count`. Both accept an optional
`--fast-dir` (or `fast_dir=`) and a deadline in milliseconds. A deadline
makes the query stop with an `incomplete` answer rather than run without a
time bound. `select_count` avoids mapping file ids at all, which is useful
when only the count matters.

The query IR is small JSON. The nodes are `"all"`, a literal
`{"lit": HEX}`, the size bounds `{"filesize_lt": N}`, `{"filesize_le": N}`
and `{"size": [[LO, HI], ...]}`, `{"and": [...]}`, `{"or": [...]}`,
`{"min": K, "of": [...]}` and `{"near": NODE, "span": N}`. Unknown node names are errors, never ignored.

## From literals to gram keys

Each segment stores three gram kinds. `g4` holds every four byte window as
a 32 bit key, `w4` holds printable UTF-16 windows as four characters, and
`g3` holds three byte windows. Keys are split into 4096 partitions by
their top 12 bits.

A literal of four bytes or more must supply every one of its `g4` keys and
every `w4` key; a three byte literal uses its `g3` key. A literal of one or
two bytes gives no constraint, so its query is `all`. A conjunction whose
literals are short can therefore select every file, which is why the
caller checks for slow rules before submitting a hunt.

`near` narrows only when the largest possible match and the span fit the
window of a chunked segment. Its children must be literals, conjunctions
or disjunctions. A three byte literal inside `near` is still checked
against whole files. Outside `near`, chunk lists are mapped back to file
ids first.

## Reading the segment

A directory lookup walks three levels: a root bitmap, a middle bitmap and
a block of 4096 grams, then the posting tag of the gram. A missing gram in
a conjunction returns an empty result without reading any posting tags.
Tags are parsed only after all grams in the query have resolved.

Posting lists are sorted by count and decoded shortest first. When one
list is at least 16 times smaller than the other, the query intersects in
place with binary searches against that list. For a short candidate set,
an Elias-Fano list can be probed directly instead of being decoded. A unit
list on a chunked segment is skipped when there are more units than 64
times the remaining candidates, because mapping it would cost more than
the candidates it could remove.

The result is a superset. The caller reads the bytes of those files and
runs YARA-X to find the real matches.

## I/O details

Directories and posting lists are mapped with random access advice, so the
kernel does not read ahead through a sparse structure. Long sequential
reads and cursors ask for pages with `MADV_WILLNEED`. Catalog ids are
prefetched in batches once a result has at least 32 ids, and long posting
lists are prefetched before they are decoded. When reads are cold, several
pending posting tags are fetched together. A per-process major fault
counter turns this cold path off after eight fault-free queries and turns
it back on after a fault. With more than one segment and cold reads, up to
four groups of segments are evaluated in parallel.

A fast copy holds the header and every section except posting lists,
written by `ursadb fast-copy SEGMENT FAST_DIR`. A copy is used only when
its header matches its segment; a stale or missing copy is ignored. This
lets most of a segment's pages live on a fast disk while the large posting
lists stay where they are.

Setting random access advice on directories and postings cut cold p95 from
79 ms to 36 ms, and a cold lookup under a deadline became 2.41 times
faster (measured in a cloud container, estimate).
