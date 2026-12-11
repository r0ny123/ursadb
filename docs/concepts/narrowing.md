# How the index narrows a search

This page explains how an n-gram index turns a query into a short list of candidate files, and why that list never leaves out a file that matches.

## The problem

A YARA scan reads every byte of every file it is given, so its cost grows with the whole collection. Many rules contain literal strings that a file must hold to match. If you knew in advance which files hold those strings, you would scan only those.

## Grams and posting lists

A segment records, for every 4-byte sequence (a g4 gram) that occurs anywhere in any file, the list of files it occurs in: its posting list. It does the same for 3-byte sequences (g3) and for 4-character UTF-16LE strings (w4); [Query IR](../reference/query.md#gram-kinds) defines them.

To find files that may contain a literal, the query looks up the posting list of each gram of the literal and intersects them:

```mermaid
flowchart LR
    L["literal: Copyright"] --> G["g4 grams: Copy, opyr, pyri, yrig, righ, ight"]
    G --> P["six posting lists"]
    P --> I["intersection"]
    I --> C["candidate files"]
    C --> Y["YARA scan of the candidates"]
```

A file that contains `Copyright` contains each of its 4-byte windows, so it is in all six lists and in the intersection. That is why a candidate list is never missing a true match.

The reverse does not hold. A file can contain all six windows in different places without the whole word. In the `/usr/bin` example of [Your first index](../getting-started/first-index.md), `Copyright` gave 333 candidates for 330 real matches. The YARA scan that follows removes the extra three.

## Conditions

A query is a tree of nodes (see [Query IR](../reference/query.md)). Each node's result is a superset of the files that satisfy it, and every way of combining nodes keeps that property:

- `and` intersects its children. If each child's result holds all its true matches, the intersection holds every file that matches all of them.
- `or` unions its children, and `min K of` keeps files found in at least `K` children. Both only grow when their children grow.
- Size conditions read the exact size of each file, so they are exact.

```mermaid
flowchart TD
    Q["query"] --> A{"node"}
    A -->|lit| B["intersect the lists of its grams"]
    A -->|and| D["intersect the children"]
    A -->|or| E["union the children"]
    A -->|min K of| F["files in at least K children"]
    A -->|size| S["compare the size column"]
    B --> R["superset of the true matches"]
    D --> R
    E --> R
    F --> R
    S --> R
```

## When the index cannot help

Whenever the index lacks the information to rule a file out, it keeps the file:

- A literal of 0 to 2 bytes has no gram, so it matches every file.
- If a segment has no lists of a gram kind or no size column, conditions that need them are skipped.
- A gram that occurs in no file has no list, and a literal that needs it has no candidates, which is correct: no file contains it.

The ways a result can be smaller than the true set are explicit:

- A query that runs out of its deadline returns `complete: false`. Its ids may be missing matches, and the caller must treat it as failed.
- A [partial segment](../how-to/build-an-index.md#build-part-of-gram-space) does not know grams outside its partitions. A query that needs one fails instead of answering.
- A reader refuses a segment with a required capability bit it does not know, rather than ignore an index it cannot read.

## Proximity

A plain segment knows that a gram is somewhere in a file, not where. A [chunked segment](../how-to/chunked-segments.md) knows which chunk of a few kilobytes it is in, which lets a `near` query require strings to lie close together.
