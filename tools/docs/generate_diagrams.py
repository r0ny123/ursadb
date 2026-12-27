"""Generate the ursadb docs diagrams and charts into docs/img.

Run with `python tools/docs/generate_diagrams.py` (standard library only).
Every picture is defined below with its data inline, so changing a number
or a label means editing this file and running it again.

House style (docs/contributing/writing-docs.md): Excalifont and one violet
hue. A solid box is compute, a hatched box is data or storage, a dashed box
is optional or a gate, and arrows are labelled with what flows. A before
and after pair draws both panels from one layout function: removed parts
are grey and dashed, new or changed parts have a thick border. Charts are
horizontal bars, grey for before and violet for now, with the value on each
bar and the unit in the title.
"""

import html
from pathlib import Path

HERE = Path(__file__).resolve().parent
OUT = HERE.parents[1] / "docs" / "img"
FONT = (HERE / "excalifont.b64").read_text().strip()

INK, VIOLET, TINT, HATCH = "#3b1a78", "#6d28d9", "#ede9fe", "#c4b5fd"
GREY, GREY_TINT, GREY_INK = "#9ca3af", "#f3f4f6", "#6b7280"
SIZE = {"t": 18, "s": 13, "l": 13, "h": 20, "k": 13}
STYLE = (
    f"@font-face{{font-family:Excalifont;src:url(data:font/woff2;base64,{FONT})}}"
    f"text{{font-family:Excalifont,sans-serif;fill:{INK}}}"
    + "".join(f".{k}{{font-size:{v}px}}" for k, v in SIZE.items())
    + f".l{{fill:{VIOLET}}}.g{{fill:{GREY_INK}}}"
)
DEFS = (
    '<defs><pattern id="hatch" width="9" height="9" patternUnits="userSpaceOnUse"'
    ' patternTransform="rotate(45)"><rect width="9" height="9" fill="#f5f3ff"/>'
    f'<line x1="0" y1="0" x2="0" y2="9" stroke="{HATCH}" stroke-width="3"/>'
    "</pattern>"
    + "".join(
        f'<marker id="{name}" viewBox="0 0 10 10" refX="9" refY="5" '
        f'markerWidth="7" markerHeight="7" orient="auto-start-reverse">'
        f'<path d="M0,0L10,5L0,10z" fill="{color}"/></marker>'
        for name, color in (("a", VIOLET), ("ag", GREY))
    )
    + "</defs>"
)


def esc(value):
    return html.escape(str(value), quote=True)


def width_of(value, cls):
    """Rough Excalifont advance width, on the generous side."""
    return 0.56 * SIZE[cls] * len(value)


def text(x, y, value, cls, anchor="middle", grey=False):
    extra = " g" if grey else ""
    return (
        f'<text x="{x:.0f}" y="{y:.0f}" class="{cls}{extra}" '
        f'text-anchor="{anchor}">{esc(value)}</text>'
    )


# Horizontal spacing factor for node centres. pair() raises it, so the
# arrows between columns are long enough for their labels.
SPREAD = 1.0


class Node:
    """A box centred on (cx * SPREAD, cy), at least wide enough for its
    text. state: "" (plain), "removed" (grey, dashed) or "new" (thick
    border)."""

    def __init__(self, cx, cy, title, sub="", kind="compute", w=0, state=""):
        self.title, self.sub, self.kind, self.state = title, sub, kind, state
        self.w = max(w, width_of(title, "t") + 28, width_of(sub, "s") + 28)
        self.h = 62 if sub else 44
        self.x, self.y = cx * SPREAD - self.w / 2, cy - self.h / 2

    @property
    def cx(self):
        return self.x + self.w / 2

    @property
    def cy(self):
        return self.y + self.h / 2

    def rect(self, rx=10):
        grey = self.state == "removed"
        fill = {"data": "url(#hatch)", "gate": "#ffffff"}.get(self.kind, TINT)
        stroke = GREY if grey else VIOLET
        if grey:
            fill = GREY_TINT
        elif self.state == "focus" and self.kind != "data":
            fill = HATCH
        dash = ' stroke-dasharray="7 5"' if grey or self.kind == "gate" else ""
        width = 4 if self.state in ("new", "focus") else 2
        return (
            f'<rect x="{self.x:.0f}" y="{self.y:.0f}" width="{self.w:.0f}" '
            f'height="{self.h:.0f}" rx="{rx}" fill="{fill}" stroke="{stroke}" '
            f'stroke-width="{width}"{dash}/>'
        )

    def svg(self):
        grey = self.state == "removed"
        top = self.cy + (-3 if self.sub else 6)
        out = self.rect() + text(self.cx, top, self.title, "t", grey=grey)
        if self.sub:
            out += text(self.cx, top + 19, self.sub, "s", grey=grey)
        return out


def label(x, y, value, grey=False, anchor="middle"):
    w = width_of(value, "l") + 10
    left = {"middle": x - w / 2, "start": x - 5, "end": x - w + 5}[anchor]
    return (
        f'<rect x="{left:.0f}" y="{y - 13:.0f}" width="{w:.0f}" height="18" '
        f'rx="4" fill="#ffffff" fill-opacity="0.92"/>' + text(x, y, value, "l", anchor, grey)
    )


def port(node, side, shift=0):
    """The middle of a side, moved `shift` px along it."""
    return {
        "l": (node.x, node.cy + shift),
        "r": (node.x + node.w, node.cy + shift),
        "t": (node.cx + shift, node.y),
        "b": (node.cx + shift, node.y + node.h),
    }[side]


class Arrow(str):
    """An arrow's line, with its label kept apart so that it is drawn
    above the boxes."""

    tag = ""


def arrow(
    a,
    b,
    value="",
    route="",
    both=False,
    grey=False,
    dashed=False,
    at=0.5,
    left=False,
    shift=(0, 0),
):
    """An arrow from node a to node b. `route` names the side it leaves a
    by and the side it enters b by (two of l, r, t, b). Sides on different
    axes bend once; facing sides on one axis bend twice, half way.
    `shift` moves the two ends along their sides."""
    if not route:
        dx, dy = b.cx - a.cx, b.cy - a.cy
        if abs(dy) < 1:
            route = "rl" if dx > 0 else "lr"
        elif abs(dx) < 1:
            route = "bt" if dy > 0 else "tb"
        else:
            route = ("r" if dx > 0 else "l") + ("t" if dy > 0 else "b")
    (x1, y1), (x2, y2) = (
        port(a, route[0], shift[0]),
        port(b, route[1], shift[1]),
    )
    first, last = route[0] in "lr", route[1] in "lr"
    if route[0] == route[1]:
        # Out and back in on the same side: go round, 30 px clear.
        out = max(x1, x2) + 30 if route[0] == "r" else min(x1, x2) - 30
        low = max(y1, y2) + 30 if route[0] == "b" else min(y1, y2) - 30
        if first:
            points = [(x1, y1), (out, y1), (out, y2), (x2, y2)]
        else:
            points = [(x1, y1), (x1, low), (x2, low), (x2, y2)]
    elif first and last and abs(y1 - y2) > 1:
        mid = (x1 + x2) / 2
        points = [(x1, y1), (mid, y1), (mid, y2), (x2, y2)]
    elif not first and not last and abs(x1 - x2) > 1:
        mid = (y1 + y2) / 2
        points = [(x1, y1), (x1, mid), (x2, mid), (x2, y2)]
    elif first and not last:
        points = [(x1, y1), (x2, y1), (x2, y2)]
    elif last and not first:
        points = [(x1, y1), (x1, y2), (x2, y2)]
    else:
        points = [(x1, y1), (x2, y2)]
    color, marker = (GREY, "ag") if grey else (VIOLET, "a")
    path = "M" + " L".join(f"{x:.0f},{y:.0f}" for x, y in points)
    out = Arrow(
        f'<path d="{path}" fill="none" stroke="{color}" stroke-width="2"'
        + (' stroke-dasharray="6 5"' if dashed else "")
        + f' marker-end="url(#{marker})"'
        + (f' marker-start="url(#{marker})"' if both else "")
        + "/>"
    )
    if value:
        # On the longest segment, `at` of the way along it.
        (sx, sy), (ex, ey) = max(
            zip(points, points[1:], strict=False),
            key=lambda s: abs(s[1][0] - s[0][0]) + abs(s[1][1] - s[0][1]),
        )
        lx, ly = sx + (ex - sx) * at, sy + (ey - sy) * at
        if abs(ex - sx) >= abs(ey - sy):
            out.tag = label(lx, ly - 7, value, grey)
        elif left:
            out.tag = label(lx - 9, ly + 5, value, grey, "end")
        else:
            out.tag = label(lx + 9, ly + 5, value, grey, "start")
    return out


def draw(nodes, edges):
    """Lines first, then boxes, then the arrow labels on top."""
    return (
        "".join(edges)
        + "".join(n.svg() for n in nodes)
        + "".join(getattr(e, "tag", "") for e in edges)
    )


LEGEND = {
    "compute": "compute",
    "data": "data or storage",
    "gate": "optional or gate",
    "removed": "replaced or removed",
    "new": "new or changed",
    "focus": "the part this page is about",
}


def legend(x, y, kinds):
    out = []
    for kind in kinds:
        plain = kind in ("new", "removed", "focus")
        swatch = Node(0, 0, "", kind="compute" if plain else kind)
        swatch.state = kind if plain else ""
        swatch.x, swatch.y, swatch.w, swatch.h = x, y, 26, 16
        out.append(swatch.rect(3) + text(x + 34, y + 13, LEGEND[kind], "k", "start"))
        x += 54 + width_of(LEGEND[kind], "k")
    return "".join(out)


def write(name, title, desc, width, height, body):
    svg = (
        f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {width} {height:.0f}" '
        f'width="{width}" height="{height:.0f}" role="img" aria-labelledby="t d">'
        f'<title id="t">{esc(title)}</title><desc id="d">{esc(desc)}</desc>'
        f"{DEFS}<style>{STYLE}</style>"
        f'<rect width="100%" height="100%" fill="#ffffff"/>{body}</svg>\n'
    )
    OUT.mkdir(parents=True, exist_ok=True)
    (OUT / f"{name}.svg").write_text(svg)


def picture(name, title, desc, width, height, nodes, edges, kinds):
    body = draw(nodes, edges) + legend(24, height - 30, kinds)
    write(name, title, desc, width, height, body)


def pair(name, title, desc, width, panel, build):
    """Before above now, from one layout. `build(old)` returns the nodes
    and edges of a panel whose top is at y=0."""
    global SPREAD
    body = []
    for i, old in enumerate((True, False)):
        SPREAD = 1.25
        nodes, edges = build(old)
        SPREAD = 1.0
        body.append(f'<g transform="translate(0,{10 + i * (panel + 16)})">')
        body.append(text(24, 22, "Before" if old else "Now", "h", "start"))
        body.append(draw(nodes, edges) + "</g>")
    height = 2 * panel + 70
    kinds = ["compute", "data", "gate", "removed", "new"]
    body.append(legend(24, height - 30, kinds))
    write(name, title, desc, round(width * 1.25), height, "".join(body))


def bars(name, title, rows, note="", keys=("before", "now"), width=760):
    """rows: (label, before, now, format); None leaves that bar out.
    `keys` names the grey and the violet series in the legend."""
    left = max(width_of(row[0], "k") for row in rows) + 40
    span = width - left - 120
    biggest = max(v for row in rows for v in row[1:3] if v is not None)
    out, y = [text(24, 32, title, "h", "start")], 56
    for name_, before, now, fmt in rows:
        values = [(v, c) for v, c in ((before, GREY), (now, VIOLET)) if v is not None]
        out.append(text(left - 14, y + 12 * len(values) + 5, name_, "k", "end"))
        for value, color in values:
            w = max(2.0, span * value / biggest)
            out.append(
                f'<rect x="{left}" y="{y + 3}" width="{w:.1f}" height="18" rx="2" fill="{color}"/>'
            )
            out.append(text(left + w + 8, y + 17, fmt.format(value), "k", "start"))
            y += 24
        y += 16
    height = y + 36
    x = 24
    for key, color in zip(keys, (GREY, VIOLET), strict=True):
        out.append(
            f'<rect x="{x}" y="{height - 30}" width="26" height="14" rx="2" fill="{color}"/>'
        )
        out.append(text(x + 34, height - 18, key, "k", "start"))
        x += 60 + width_of(key, "k")
    if note:
        out.append(text(x + 10, height - 18, note, "k", "start"))
    desc = "; ".join(
        f"{row[0]}: "
        + ", ".join(
            f"{key} {row[3].format(value)}"
            for key, value in zip(keys, row[1:3], strict=True)
            if value is not None
        )
        for row in rows
    )
    write(name, title, f"{title}. {desc}.", width, height, "".join(out))


# The pictures. One idea each; the page caption says what to notice.


def overview(name="overview", focus=()):
    manifest = Node(100, 70, "Manifest", "catalog id, path", "data")
    build = Node(330, 70, "ursadb build")
    segments = Node(560, 70, "Segments", "immutable files", "data", w=180)
    compact = Node(850, 70, "ursadb compact", "optional", "gate")
    ir = Node(100, 230, "Query IR", "JSON", "data")
    select = Node(330, 230, "ursadb select")
    ids = Node(560, 230, "Candidate ids", "may match", "data", w=180)
    scan = Node(850, 230, "YARA-X scan", "in the caller", "gate")
    edges = [
        arrow(manifest, build, "files"),
        arrow(build, segments, "write"),
        arrow(segments, compact, "merge", both=True),
        arrow(segments, select, "read", route="bt", at=0.5),
        arrow(ir, select, "query"),
        arrow(select, ids, "ids"),
        arrow(ids, scan, "files to scan"),
    ]
    nodes = [manifest, build, segments, compact, ir, select, ids, scan]
    desc = (
        "A build reads the files a manifest lists and writes immutable "
        "segments, which compact can merge. A query in JSON goes to select, "
        "which reads the segments and returns candidate catalog ids. The "
        "caller scans only those files with YARA-X."
    )
    kinds = ["compute", "data", "gate"]
    if focus:
        for node in nodes:
            if node.title in focus:
                node.state = "focus"
        desc += " Drawn with a thick border: " + ", ".join(focus) + "."
        kinds.append("focus")
    picture(name, "How ursadb fits into a YARA search", desc, 960, 320, nodes, edges, kinds)


# Where each internals page sits in the overview picture.
WHERE = {
    "segment-format": ("Segments",),
    "builder": ("ursadb build",),
    "query-engine": ("ursadb select",),
    "compaction": ("ursadb compact",),
    "fast-copy": ("Segments", "ursadb select"),
    "cli-and-python": ("ursadb build", "ursadb compact", "ursadb select"),
}


def system_pair():
    def build(old):
        state = "removed" if old else "new"
        client = Node(90, 75, "Client", "mquery agent" if old else "CLI or Python")
        link = Node(
            300,
            75,
            "ZMQ socket" if old else "In-process call",
            "command text" if old else "GIL released",
            state=state,
            w=190,
        )
        engine = Node(
            530,
            75,
            "C++ daemon" if old else "Rust library",
            "always running" if old else "ursadb-core",
            state=state,
            w=200,
        )
        data = Node(
            770,
            75,
            "db.ursa" if old else "Segments",
            "datasets, 4 index types" if old else "one file each, mmap",
            "data",
            state=state,
            w=210,
        )
        result = Node(
            530,
            200,
            "Iterator" if old else "Candidate ids",
            "kept in the daemon" if old else "returned to the caller",
            "data",
            state=state,
            w=210,
        )
        edges = [
            arrow(client, link, "query", grey=old),
            arrow(link, engine, "command" if old else "call", grey=old),
            arrow(engine, data, "reads", grey=old),
            arrow(engine, result, "select into" if old else "ids", grey=old),
            arrow(
                result,
                client,
                "pop" if old else "all at once",
                route="lb",
                grey=old,
            ),
        ]
        return [client, link, engine, data, result], edges

    pair(
        "before-after-system",
        "ursadb before and now",
        "Before: a client sent text commands over ZMQ to the always-running "
        "C++ daemon, which read datasets from the 1.x database and kept an "
        "iterator of results that the client popped. Now: the CLI or the "
        "Python binding calls the Rust library in-process with the GIL "
        "released, the library memory-maps immutable segment files and hands "
        "the candidate ids back, with no state kept between calls.",
        890,
        250,
        build,
    )


def row_pair(name, title, desc, rows):
    """A before/after pair of one row of boxes. rows: (title, sub, kind,
    before title, before sub, changed) for each box, then the arrow labels
    as (before, now) pairs."""
    boxes, labels = rows

    def build(old):
        nodes = []
        for i, (now_t, now_s, kind, old_t, old_s, changed) in enumerate(boxes):
            state = ("removed" if old else "new") if changed else ""
            nodes.append(
                Node(
                    120 + i * 250,
                    75,
                    old_t if old else now_t,
                    old_s if old else now_s,
                    kind,
                    state=state,
                    w=220,
                )
            )
        edges = [
            arrow(a, b, pick[0] if old else pick[1], grey=old)
            for a, b, pick in zip(nodes[:-1], nodes[1:], labels, strict=True)
        ]
        return nodes, edges

    width = 120 + (len(boxes) - 1) * 250 + 150
    pair(name, title, desc, width, 130, build)


def internals_pairs():
    row_pair(
        "segment-before-after",
        "Looking up four bytes before and now",
        "Before: a gram was looked up in a fixed 128 MiB offset table with a "
        "slot for every possible key, per index type, inside a dataset of the "
        "mutable 1.x database. Now: four bytes give the number of a row; the "
        "directory tells how many entries it has and where it is, and the row "
        "lists the fourth byte and the file of each, all in one immutable "
        "segment file.",
        (
            [
                ("Four bytes", "from the query", "data", "Gram key", "from the query", False),
                (
                    "Directory",
                    "about a byte per row",
                    "data",
                    "Offset table",
                    "128 MiB, 8 bytes a slot",
                    True,
                ),
                (
                    "Row",
                    "bytes and their files",
                    "data",
                    "Posting list",
                    "one gram's files",
                    True,
                ),
                (
                    "Segment file",
                    "immutable, checksums",
                    "data",
                    "db.ursa dataset",
                    "changed in place",
                    True,
                ),
            ],
            [("slot", "row"), ("offset", "offset"), ("stored in", "stored in")],
        ),
    )
    row_pair(
        "build-before-after",
        "Building an index before and now",
        "Before: the daemon read the files of an index command and radix "
        "sorted every gram occurrence in memory before writing a dataset into "
        "the 1.x database. Now: workers read a manifest's files once and deal "
        "their entries out to 4,096 partitions in memory, and each partition's "
        "rows are counted, placed and written to one immutable segment.",
        (
            [
                ("Manifest", "catalog id, path", "data", "Files", "index command", False),
                ("Workers", "read and deal out", "compute", "C++ daemon", "reads files", True),
                (
                    "Count and place",
                    "a partition at a time",
                    "compute",
                    "Radix sort",
                    "all grams, in memory",
                    True,
                ),
                ("Segment", "one new file", "data", "db.ursa dataset", "changed in place", True),
            ],
            [("paths", "files"), ("grams", "entries"), ("write", "write")],
        ),
    )
    row_pair(
        "query-before-after",
        "Answering a query before and now",
        "Before: each command to the daemon copied its state, planned the query "
        "for each dataset and kept the results in an iterator in the daemon, "
        "which the client drained with pop. Now: the query is parsed once in "
        "the caller's process, each segment tells how many entries every row "
        "has, the rows with the fewest are read first, and the candidate ids "
        "are returned to the caller.",
        (
            [
                ("Query IR", "JSON, parsed once", "data", "Query text", "over ZMQ", False),
                (
                    "Plan per segment",
                    "from the directory",
                    "compute",
                    "Copy and plan",
                    "state copied per request",
                    True,
                ),
                (
                    "Row lookups",
                    "fewest entries first",
                    "compute",
                    "Offset table lookups",
                    "per dataset",
                    True,
                ),
                (
                    "Candidate ids",
                    "returned to the caller",
                    "data",
                    "Iterator",
                    "kept in the daemon",
                    True,
                ),
            ],
            [("command", "call"), ("grams", "rows"), ("select into", "ids")],
        ),
    )
    row_pair(
        "compaction-before-after",
        "Merging before and now",
        "Before: the daemon merged datasets inside the 1.x database, walking "
        "every slot of their offset tables, and changed the database in place. "
        "Now: ursadb compact reads immutable segments, puts their rows "
        "together one partition at a time, and writes one new segment; the "
        "inputs are left as they were.",
        (
            [
                ("Segments", "read only", "data", "Datasets", "in db.ursa", True),
                (
                    "ursadb compact",
                    "a partition at a time",
                    "compute",
                    "C++ daemon",
                    "walks every slot",
                    True,
                ),
                (
                    "New segment",
                    "synced, hard-linked",
                    "data",
                    "Merged dataset",
                    "changed in place",
                    True,
                ),
            ],
            [("lists", "rows"), ("write", "write")],
        ),
    )


def segment_layout():
    sections = [
        Node(150, 70, "Header", "one page, SHA-256 digest", "data", w=270),
        Node(150, 160, "Tiles", "only for packed files", "gate", w=270),
        Node(150, 250, "Rows", "most of the bytes", "data", w=270),
        Node(150, 340, "Directory, long rows", "where each row is", "data", w=270),
        Node(150, 430, "Tables per file", "size and catalog id", "data", w=270),
        Node(150, 520, "Page checksums", "CRC32C per 4 KiB", "data", w=270),
    ]
    value = Node(610, 520, "Four bytes", "w x y z", "data", w=200)
    row = Node(610, 430, "Row", "w x y or x y z", w=230)
    place = Node(610, 340, "Place", "how many entries, and where", w=230)
    entries = Node(610, 250, "Entries", "keep those with the fourth byte", w=250)
    edges = [
        arrow(value, row, "lower of x and y"),
        arrow(row, place, "24 bits"),
        arrow(place, entries, "offset"),
        arrow(sections[3], place, "read"),
        arrow(sections[2], entries, "read"),
        arrow(value, entries, "fourth byte", route="rr"),
    ]
    picture(
        "segment-layout",
        "Segment layout and the lookup of four bytes",
        "A segment is one file: a header page with a digest, a bit table for "
        "packed files if there are any, the rows with one or two bytes and a "
        "file per entry, the directory that tells where each row is, tables "
        "with the size and catalog id of every file, and a checksum per page. "
        "A lookup of four bytes w x y z takes the lower of x and y as the "
        "centre. The centre and the bytes at its sides are the row: the "
        "directory says how many entries it has and where they are. The "
        "fourth byte picks the entries of these four bytes among them.",
        880,
        610,
        sections + [value, row, place, entries],
        edges,
        ["compute", "data", "gate"],
    )


def build_flow():
    manifest = Node(100, 70, "Manifest", "files, largest first", "data")
    workers = Node(340, 70, "Workers", "read once")
    partitions = Node(600, 70, "4,096 partitions", "in memory", "data")
    writers = Node(860, 70, "Writers", "count, place, write")
    segment = Node(1110, 70, "Segment", "synced, hard-linked", "data")
    pieces = Node(860, 210, "Pieces", "on scratch", "gate")
    merge = Node(1110, 210, "Merge", "if there are pieces", "gate")
    edges = [
        arrow(manifest, workers, "files"),
        arrow(workers, partitions, "entries"),
        arrow(partitions, writers, "entries"),
        arrow(writers, segment, "all fits"),
        arrow(writers, pieces, "memory is full"),
        arrow(pieces, merge, "rows"),
        arrow(merge, segment, "rows"),
    ]
    picture(
        "build-flow",
        "How a segment is built",
        "Workers read each file of the manifest once and deal its entries "
        "out to 4,096 partitions in memory. Writers count each "
        "partition's rows, put every entry in its place and write them to the "
        "segment. If the memory given is full before the last file, what is "
        "there is written as a piece on scratch, the workers carry on, and "
        "the pieces are merged at the end. The segment is synced and "
        "published with a hard link.",
        1230,
        310,
        [manifest, workers, partitions, writers, segment, pieces, merge],
        edges,
        ["compute", "data", "gate"],
    )


def compaction_flow():
    inputs = [Node(110, 60 + i * 80, f"Segment {i + 1}", "immutable", "data") for i in range(3)]
    workers = Node(390, 140, "Workers", "a partition at a time", w=220)
    output = Node(720, 140, "New segment", "synced, hard-linked", "data", w=200)
    edges = [
        arrow(inputs[0], workers, "rows", route="rt", shift=(0, -40)),
        arrow(inputs[1], workers, "rows"),
        arrow(inputs[2], workers, "rows", route="rb", shift=(0, -40)),
        arrow(workers, output, "ids shifted"),
    ]
    picture(
        "compaction-flow",
        "How compaction works",
        "Compaction reads the rows of several immutable segments one "
        "partition at a time, puts the entries of each row together with the "
        "ids of each later input shifted by the files before it, and writes "
        "one new segment, which is synced and published with a hard link.",
        850,
        310,
        inputs + [workers, output],
        edges,
        ["compute", "data"],
    )


def query_flow():
    ir = Node(90, 70, "Query IR", "JSON", "data")
    plan = Node(320, 70, "Plan", "shortest row first")
    counts = Node(320, 210, "Directory", "entries per row", "data")
    lookup = Node(580, 70, "Row lookup", "row by row", w=190)
    rows = Node(580, 210, "Rows", "bytes and files", "data", w=190)
    left = Node(870, 70, "Files left", "one bit per file", "data", w=190)
    checks = Node(870, 210, "Tiles, sizes", "packed files, filesize", "data", w=210)
    ids = Node(1130, 70, "Candidate ids", "sorted, distinct", "data", w=170)
    edges = [
        arrow(ir, plan, "nodes"),
        arrow(counts, plan, "how many"),
        arrow(plan, lookup, "rows"),
        arrow(rows, lookup, "files"),
        arrow(lookup, left, "and, or", both=True),
        arrow(checks, left, "rule out"),
        arrow(left, ids, "ids"),
    ]
    picture(
        "query-flow",
        "How a query runs",
        "The planner finds the row of every four bytes of a literal and asks "
        "the directory how many entries each has. Rows are read with the "
        "shortest first, and each leaves fewer files, kept as one bit per "
        "file, until none are left or all rows are done. Tiles rule out "
        "packed files and the size table rules out files by size. The "
        "catalog ids of what is left are returned sorted, each once.",
        1240,
        300,
        [ir, plan, counts, lookup, rows, left, checks, ids],
        edges,
        ["compute", "data"],
    )


def fast_copy_layout():
    seg = [
        Node(130, 90, "Header", "", "data", w=180),
        Node(350, 90, "Rows and tiles", "most of the bytes", "data", w=190),
        Node(570, 90, "Directory", "", "data", w=180),
        Node(790, 90, "File tables", "", "data", w=180),
    ]
    fast = [
        Node(130, 230, "Header", "byte-identical", "gate", w=180),
        Node(570, 230, "Directory", "", "gate", w=180),
        Node(790, 230, "File tables", "", "gate", w=180),
    ]
    query = Node(350, 370, "Query", "with --fast-dir", w=190)
    edges = [
        arrow(seg[0], fast[0], "copied"),
        arrow(seg[2], fast[1], "copied"),
        arrow(seg[3], fast[2], "copied"),
        arrow(seg[1], query, "rows", at=0.3),
        arrow(fast[1], query, "lookups", route="br"),
    ]
    body = (
        text(910, 96, "Segment, large disk", "h", "start")
        + text(910, 236, "Fast copy, fast disk", "h", "start")
        + draw(seg + fast + [query], edges)
        + legend(24, 430, ["compute", "data", "gate"])
    )
    write(
        "fast-copy-layout",
        "Fast copy layout",
        "A fast copy, kept on a fast disk, holds the segment's header byte "
        "for byte and every section except the rows and the tiles. A query "
        "given --fast-dir reads the directory and the tables per file from "
        "the copy and only rows and tiles from the segment on the large disk.",
        1140,
        460,
        body,
    )


def charts():
    bars(
        "perf-size",
        "Index size in bytes per input byte (lower is better)",
        [
            ("2,000 malware files", 1.06, 0.79, "{:.2f}"),
            ("40,000 small files", 1.89, 0.65, "{:.2f}"),
        ],
        "same files, same machine, estimate",
        keys=("1.x", "now"),
    )
    bars(
        "perf-fast-copy",
        "Time of one cold rule in milliseconds (lower is better)",
        [
            ("p50", 2.5, 1.4, "{:.1f} ms"),
            ("p95", 14.3, 8.1, "{:.1f} ms"),
        ],
        "1.77 GB segment, 400 rules, estimate",
        keys=("segment only", "with fast copy"),
    )


if __name__ == "__main__":
    overview()
    for page, focus in WHERE.items():
        overview(f"where-{page}", focus)
    system_pair()
    internals_pairs()
    segment_layout()
    build_flow()
    compaction_flow()
    query_flow()
    fast_copy_layout()
    charts()
