# Query segments

Run a query over one or more segments from the shell, as one query, a batch of rules or a timing run. The query is written in the JSON [query IR](../reference/query.md); in mquery a translator writes the IR from a YARA rule, and from the shell you write it yourself.

## Write a literal

A literal is the hex of the bytes to look for. To get the hex of a string:

```sh
printf 'GNU coreutils' | od -An -v -tx1 | tr -d ' \n'; echo
```

```text
474e5520636f72657574696c73
```

For a UTF-16LE (wide) string, encode it first, for example with `iconv`:

```sh
printf 'kernel32' | iconv -f ascii -t utf-16le | od -An -v -tx1 | tr -d ' \n'; echo
```

```text
6b00650072006e0065006c0033003200
```

Literals can be combined with `and`, `or` and file size conditions. This asks for files under 1,000,000 bytes that may contain `GNU coreutils` and either `zstd` or `lzma`:

```json
{"and": [
  {"lit": "474e5520636f72657574696c73"},
  {"or": [{"lit": "7a737464"}, {"lit": "6c7a6d61"}]},
  {"filesize_lt": 1000000}
]}
```

Every node is defined in [Query IR](../reference/query.md). A result is a superset of the files that really match; [How the index narrows a search](../concepts/narrowing.md) explains why. The query engine looks up every four bytes of a literal and keeps the files that have them all; see [Query engine](../internals/query-engine.md).

## Run one query

```sh
echo '{"lit": "474e5520636f72657574696c73"}' > query.json
ursadb select query.json bin.seg
```

The output is a `complete` line and then the candidate catalog ids, one per line, sorted:

```text
complete	true
4
46
55
...
```

Pass `-` instead of a file name to read the query from standard input. Pass several segments to search all of them; each catalog id is printed once:

```sh
echo '{"lit": "474e5520636f72657574696c73"}' | ursadb select - bin.seg new.seg
```

## Use a fast copy

Commands that read segments take `--fast-dir DIR`. Make the copy once, then point each command at the directory:

```sh
mkdir -p fast
ursadb fast-copy bin.seg fast/
ursadb select --fast-dir fast/ query.json bin.seg
```

The copy holds the header and every section except the rows and tiles, so it can live on a small, fast disk while the segments stay elsewhere. A copy that is missing, outdated or unreadable is ignored, and those reads go to the segment. Run `ursadb fast-copy` again after a segment is replaced. `info`, `verify`, `dump-rules` and `bench` take the same option. `build`, `compact` and `fast-copy` do not.

## Set a deadline

`--deadline-ms MS` stops the query after `MS` milliseconds:

```sh
ursadb select --deadline-ms 0 query.json bin.seg
```

```text
complete	false
```

When the first line says `complete` and `false`, the ids that follow are not the full candidate set and may be missing matches. Treat such a result as failed, or run the query again with more time.

## Run many rules at once

`ursadb dump-rules` takes a JSON Lines file, one `{"rule": ANY, "ir": IR}` object per line, and prints one `{"ids":[...],"rule":...}` line per rule. `rule` can be any JSON value; it is copied to the output. A file name of `-` reads the rules from standard input.

```sh
cat > rules.jsonl <<'EOF'
{"rule": "zstd", "ir": {"lit": "7a737464"}}
{"rule": "sqlite", "ir": {"lit": "73716c6974655f6d6173746572"}}
EOF
ursadb dump-rules --fast-dir fast/ rules.jsonl bin.seg
```

```text
{"ids":[7,9,10,12,20,21,22,24,27,30,51,101,108,109,113,119,120,121,158,160,168,227,304,389,532,540,586,595,626,701,703,704,706,707,724,725,726,728,734,737,754,755],"rule":"zstd"}
{"ids":[247,389],"rule":"sqlite"}
```

```sh
cat rules.jsonl | ursadb dump-rules --fast-dir fast/ - bin.seg
```

With `--deadline-ms`, each rule gets its own deadline. A rule that runs out of time stops the command with `ursadb: rule "zstd" exceeded deadline` and status 1.

## Time queries

`ursadb bench` runs every rule of a JSON Lines file `--iters` times (default 10) after `--warmup` rounds (default 1) and prints latency percentiles over all runs. It takes `--deadline-ms`, `--fast-dir` and `-` for standard input just as `dump-rules` does:

```sh
ursadb bench --warmup 1 --iters 10 --fast-dir fast/ rules.jsonl bin.seg
```

```text
rules=2	iters=10	samples=20	p50_ms=0.003	p95_ms=0.016	p99_ms=0.016	max_ms=0.018	incomplete=0
```

`samples` is rules times iterations. `incomplete` counts the runs that hit `--deadline-ms`. These numbers come from a warm page cache; a query on a cold cache waits for disk reads. [Performance](../concepts/performance.md#queries) has measurements for large rulesets.

## Related

- [Query engine](../internals/query-engine.md)
- [Query IR](../reference/query.md)
- [Chunked segments](chunked-segments.md)
- [ursadb command line](../reference/cli.md)
