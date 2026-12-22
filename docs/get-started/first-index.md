# Your first index

This tutorial builds a segment over the programs in `/usr/bin`, checks it, and runs a few queries against it. It takes a few minutes. You need the `ursadb` binary on your `PATH`; see [Install](install.md).

The output below comes from a Linux machine with 708 files in `/usr/bin`. Your counts and sizes will differ.

!!! info "In short"
    - Write a manifest of catalog ids and paths, then run `ursadb build` on it.
    - `ursadb select` takes a JSON query and prints the catalog ids of candidate files.
    - Candidates may include a few files without the string, never fewer than the files with it. A YARA scan removes the extras.

## 1. List the files

`ursadb build` reads a manifest: one line per file, a catalog id, a tab, and the path. The catalog id is your number for the file. Queries return catalog ids, so pick ids you can map back to files.

```sh
mkdir ursadb-demo && cd ursadb-demo
find /usr/bin -maxdepth 1 -type f -readable | sort | awk '{ printf "%d\t%s\n", NR, $0 }' > files.tsv
head -3 files.tsv
```

```text
1	/usr/bin/2to3-3.11
2	/usr/bin/X0tigervnc
3	/usr/bin/Xvfb
```

## 2. Build a segment

```sh
ursadb build bin.seg files.tsv
```

```text
files	708
segment bytes	410589583
written bytes	828514212	2.02x segment	spills 303339960 + merge passes 0 + output 525174252
peak scratch bytes	531894387	1.30x segment
```

The build works in a scratch directory next to the segment, `s2-build-bin.seg`, and removes it when it is done. The segment appears at `bin.seg` only once it is complete. If the build is interrupted, run the same command again and it carries on.

## 3. Look at it

```sh
ursadb info bin.seg
```

```text
version	1
capabilities	g4,w4,g3,size
files	708
bytes	410589583
g4	postings 221539908	directory 104892973
w4	postings 30086	directory 152839
g3	postings 74406360	directory 9533193
section	offset	bytes	crc32c
g4 postings	232	221539908	ee0fee0b
g4 directory	295976586	104892973	8ad86ba1
w4 postings	221540140	30086	29287934
w4 directory	400869559	152839	1a0d1813
g3 postings	221570226	74406360	3c280fc7
g3 directory	401022398	9533193	b93911e1
sizes	410583911	5664	16193267
file ids	410555591	28320	3f8161c7
```

The segment indexes three kinds of grams (g4, w4 and g3) and the size of every file. [Query IR](../reference/query.md#gram-kinds) says what each one is.

## 4. Verify it

```sh
ursadb verify bin.seg && echo verified
```

```text
verified
```

`ursadb verify` reads the whole segment and prints nothing when it is sound. On a damaged segment it prints the problem, such as `ursadb: checksum mismatch in g4 postings`, and exits with status 1.

## 5. Run a query

Queries are JSON. A literal is written as hex. Turn the string `GNU coreutils` into hex:

```sh
printf 'GNU coreutils' | od -An -v -tx1 | tr -d ' \n'; echo
```

```text
474e5520636f72657574696c73
```

Write the query to a file and run it:

```sh
echo '{"lit": "474e5520636f72657574696c73"}' > query.json
ursadb select query.json bin.seg | head -4
```

```text
complete	true
4
19
28
```

The first line says whether the query finished. The rest are the catalog ids of the candidate files, sorted. Map them back to paths with the manifest:

```sh
ursadb select query.json bin.seg | tail -n +2 | awk -F'\t' 'NR == FNR { hit[$1]; next } $1 in hit { print $2 }' - files.tsv | head -3
```

```text
/usr/bin/[
/usr/bin/arch
/usr/bin/b2sum
```

## 6. Compare with grep

The index answers "may contain", not "contains". Count the candidates and the files that really hold the string:

```sh
ursadb select query.json bin.seg | tail -n +2 | wc -l
cut -f2 files.tsv | xargs -d '\n' grep -lF 'GNU coreutils' | wc -l
```

```text
105
105
```

Here they agree. For a shorter, more common string, the index can return a few extra files. `-` reads the query from standard input:

```sh
echo '{"lit": "436f70797269676874"}' | ursadb select - bin.seg | tail -n +2 | wc -l
cut -f2 files.tsv | xargs -d '\n' grep -lF 'Copyright' | wc -l
```

```text
333
330
```

Three of the 333 files hold every 4-byte piece of `Copyright`, but not the whole word. Every file that holds the word is among the candidates. A YARA scan of the candidates removes the rest.

## 7. Combine conditions

Nodes combine with `and`, `or` and `min ... of`, and can test the file size. This asks for files under 100,000 bytes that may contain `GNU coreutils`:

```sh
echo '{"and": [{"lit": "474e5520636f72657574696c73"}, {"filesize_lt": 100000}]}' | ursadb select - bin.seg | tail -n +2 | wc -l
```

```text
94
```

<a id="next"></a>

## Related

- [Query IR](../reference/query.md) lists every node a query can use.
- [Build and update an index](../guides/build-an-index.md) covers manifests, compressed inputs and adding files later.
- [How the index narrows a search](../concepts/narrowing.md) explains why candidates are never missing a match.
