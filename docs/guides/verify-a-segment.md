# Verify a segment

Check that a segment is sound with `ursadb verify`.

## Verify

```sh
ursadb verify bin.seg && echo verified
```

`ursadb verify` reads the whole segment and accepts it only if:

- the header is one this version writes, and its digest matches;
- every page matches its checksum;
- every row, tile and unit points to files that exist, and the rows have as many entries as the header says.

It prints nothing and exits with status 0 when the segment passes. Otherwise it prints the first problem and exits with status 1:

```text
ursadb: checksum mismatch in page 1234 of bin.seg
```

Other messages include:

| Message | Meaning |
| --- | --- |
| `not a segment` | The magic does not match. |
| `truncated segment` | The file is not as long as its header says. |
| `unsupported segment version N` | The version is not 3. |
| `checksum mismatch in header` | The header or the last section is damaged. |
| `corrupt segment: ...` | The checksums hold, but the contents do not fit together. |

Lookups and compactions check every page they read in the same way, so damage makes them fail and never hides a file. Run `ursadb verify` to find it before they do: on a new segment, which a build syncs but does not read back, on segments you copied from elsewhere, or after a disk or filesystem problem. It reads every byte, so it takes time on large segments; [Limits](../reference/limits.md#costs-to-plan-for) has a measured figure.

With `--fast-dir DIR`, a matching fast copy in that directory is checked as well as the segment.

## Check media integrity only

`Segment.verify_checksums()` in [Python](python.md) checks the header and every page but does not follow what they say. Use it for bit rot or truncation when you trust the writer.

## Look inside

`ursadb info` prints the header and the section table; see the [command reference](../reference/cli.md#ursadb-info).

## Related

- [Segment file format](../reference/segment-format.md)
- [Use segments from Python](python.md)
- [Limits](../reference/limits.md)
