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
        "Gram lookup before and now",
        "Before: a gram was looked up in a fixed 128 MiB offset table with a "
        "slot for every possible key, per index type, inside a dataset of the "
        "mutable 1.x database. Now: a sparse three-level directory holds only "
        "the grams present and points at varint or Elias-Fano posting lists, "
        "all in one immutable segment file.",
        (
            [
                ("Gram key", "from the query", "data", "Gram key", "from the query", False),
                (
                    "Sparse directory",
                    "grams present only",
                    "data",
                    "Offset table",
                    "128 MiB, every slot",
                    True,
                ),
                (
                    "Posting lists",
                    "varint or Elias-Fano",
                    "data",
                    "Posting lists",
                    "in the dataset",
                    False,
                ),
                (
                    "Segment file",
                    "immutable, CRC32C",
                    "data",
                    "db.ursa dataset",
                    "changed in place",
                    True,
                ),
            ],
            [("slot", "3 levels"), ("offset", "offset"), ("stored in", "stored in")],
        ),
    )
    row_pair(
        "build-before-after",
        "Building an index before and now",
        "Before: the daemon read the files of an index command and radix "
        "sorted every gram occurrence in memory before writing a dataset into "
        "the 1.x database. Now: workers read a manifest's files and spill "
        "sorted runs of at most --run-mib to scratch, and merges write one "
        "immutable segment a partition at a time.",
        (
            [
                ("Manifest", "catalog id, path", "data", "Files", "index command", False),
                ("Workers", "read, collect grams", "compute", "C++ daemon", "reads files", True),
                (
                    "Runs and merges",
                    "sorted, on scratch",
                    "compute",
                    "Radix sort",
                    "all grams, in memory",
                    True,
                ),
                ("Segment", "one new file", "data", "db.ursa dataset", "changed in place", True),
            ],
            [("paths", "files"), ("grams", "grams"), ("write", "write")],
        ),
    )
    row_pair(
        "query-before-after",
        "Answering a query before and now",
        "Before: each command to the daemon copied its state, planned the query "
        "for each dataset and kept the results in an iterator in the daemon, "
        "which the client drained with pop. Now: the query is parsed once in the "
        "caller's process, each segment compiles a small plan from its "
        "capabilities, and the candidate ids are returned to the caller.",
        (
            [
                ("Query IR", "JSON, parsed once", "data", "Query text", "over ZMQ", False),
                (
                    "Plan per segment",
                    "from its capabilities",
                    "compute",
                    "Copy and plan",
                    "state copied per request",
                    True,
                ),
                (
                    "Directory lookups",
                    "and posting lists",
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
            [("command", "call"), ("grams", "grams"), ("select into", "ids")],
        ),
    )
    row_pair(
        "compaction-before-after",
        "Merging before and now",
        "Before: the daemon merged datasets inside the 1.x database, walking "
        "every slot of their offset tables, and changed the database in place. "
        "Now: ursadb compact reads immutable segments, merges only the posting "
        "lists that exist, one partition at a time, and writes one new segment; "
        "the inputs are left as they were.",
        (
            [
                ("Segments", "read only", "data", "Datasets", "in db.ursa", True),
                (
                    "ursadb compact",
                    "lists that exist",
                    "compute",
                    "C++ daemon",
                    "walks every slot",
                    True,
                ),
                (
                    "New segment",
                    "checked, hard-linked",
                    "data",
                    "Merged dataset",
                    "changed in place",
                    True,
                ),
            ],
            [("lists", "lists"), ("write", "write")],
        ),
    )


def segment_layout():
    sections = [
        Node(150, 70, "Header", "232 bytes for 8 sections, CRCs", "data", w=260),
        Node(150, 160, "Posting lists", "g4, w4, g3, in gram order", "data", w=260),
        Node(150, 250, "Directories", "one per gram kind", "data", w=260),
        Node(150, 340, "File ids and sizes", "catalog id, sha256, size", "data", w=260),
        Node(150, 430, "Slice, units", "only in some segments", "gate", w=260),
    ]
    root = Node(560, 250, "Root node", "top 10 bits of the gram", "data")
    mid = Node(560, 340, "Mid node", "next 10 bits", "data")
    block = Node(560, 430, "Block", "last 12 bits, 4,096 grams", "data")
    edges = [
        arrow(sections[2], root, "root offset", route="rl"),
        arrow(root, mid, "child"),
        arrow(mid, block, "child"),
        arrow(block, sections[1], "list offset", route="rr", at=0.5),
    ]
    picture(
        "segment-layout",
        "Segment layout and a gram lookup",
        "A segment is one file: a header (232 bytes for the usual 8 sections) with a CRC32C for every "
        "section, the posting lists of g4, w4 and g3 grams in gram order, a "
        "directory per gram kind, the file ids with their sha256 and sizes, "
        "and optional slice and unit sections. A lookup goes from the "
        "directory's root node by the top 10 bits of the gram to a mid node "
        "by the next 10 bits and a block by the last 12, which gives the "
        "offset of the gram's posting list.",
        800,
        520,
        sections + [root, mid, block],
        edges,
        ["data", "gate"],
    )


def build_flow():
    manifest = Node(100, 70, "Manifest", "files in id order", "data")
    workers = Node(330, 70, "Workers", "read, collect grams")
    runs = Node(570, 70, "Runs", "sorted, on scratch", "data")
    final = Node(810, 70, "Final merge", "whole partitions")
    segment = Node(1060, 70, "Segment", "checked, hard-linked", "data")
    passes = Node(570, 210, "Merge passes", "while over --fan-in")
    checkpoint = Node(810, 210, "Checkpoint", "resume point", "data")
    edges = [
        arrow(manifest, workers, "files"),
        arrow(workers, runs, "spill"),
        arrow(runs, final, "merge"),
        arrow(final, segment, "gram order"),
        arrow(runs, passes, "too many runs", both=True),
        arrow(final, checkpoint, "progress", dashed=True),
    ]
    picture(
        "build-flow",
        "How a segment is built",
        "Workers read the manifest's files in id order and collect gram and "
        "file pairs, spilling each full buffer as a sorted run on scratch. "
        "While there are more runs than --fan-in, merge passes combine "
        "neighbouring runs. The final merge encodes whole partitions, writes "
        "the segment in gram order and records a checkpoint so an interrupted "
        "build can carry on. The segment is checked and published with a "
        "hard link.",
        1170,
        310,
        [manifest, workers, runs, final, segment, passes, checkpoint],
        edges,
        ["compute", "data"],
    )


def compaction_flow():
    inputs = [Node(110, 60 + i * 80, f"Segment {i + 1}", "immutable", "data") for i in range(3)]
    workers = Node(380, 140, "Partition workers", "one partition at a time", w=220)
    output = Node(710, 140, "New segment", "checked, hard-linked", "data", w=200)
    scratch = Node(380, 280, "Scratch", "s2-compact-NAME", "data", w=220)
    edges = [
        arrow(inputs[0], workers, "lists", route="rt", shift=(0, -40)),
        arrow(inputs[1], workers, "lists"),
        arrow(inputs[2], workers, "lists", route="rb", shift=(0, -40)),
        arrow(workers, output, "ids shifted"),
        arrow(workers, scratch, "work files", both=True),
    ]
    picture(
        "compaction-flow",
        "How compaction works",
        "Compaction reads the posting lists of several immutable segments one "
        "gram partition at a time, puts each gram's lists end to end with the "
        "ids of each later input shifted by the files before it, and writes "
        "one new segment, which is checked and published with a hard link. "
        "Work files live in a scratch directory named s2-compact-NAME.",
        840,
        370,
        inputs + [workers, output, scratch],
        edges,
        ["compute", "data"],
    )


def query_flow():
    ir = Node(90, 70, "Query IR", "JSON", "data")
    plan = Node(310, 70, "Plan", "grams and sizes")
    lookup = Node(550, 70, "Directory lookup", "per gram", w=190)
    lists = Node(800, 70, "Posting lists", "per gram", "data")
    combine = Node(800, 210, "Combine", "and: shortest first", w=190)
    sizes = Node(560, 210, "Sizes", "size leaves", "data")
    ids = Node(1040, 210, "Candidate ids", "sorted, distinct", "data", w=170)
    edges = [
        arrow(ir, plan, "nodes"),
        arrow(plan, lookup, "grams"),
        arrow(lookup, lists, "offsets"),
        arrow(lists, combine, "lists"),
        arrow(sizes, combine, "ranges"),
        arrow(combine, ids, "ids"),
    ]
    picture(
        "query-flow",
        "How a query runs",
        "The planner turns the query's nodes into gram lookups and size "
        "ranges. Each gram's directory lookup gives the offset of its posting "
        "list. The lists are combined, intersections shortest first, and "
        "filtered by the size column, and the result is sorted, distinct "
        "catalog ids.",
        1150,
        300,
        [ir, plan, lookup, lists, combine, sizes, ids],
        edges,
        ["compute", "data"],
    )


def fast_copy_layout():
    seg = [
        Node(130, 90, "Header", "", "data", w=180),
        Node(350, 90, "Posting lists", "most of the bytes", "data", w=190),
        Node(570, 90, "Directories", "", "data", w=180),
        Node(790, 90, "File ids, sizes", "", "data", w=180),
    ]
    fast = [
        Node(130, 230, "Header", "byte-identical", "gate", w=180),
        Node(570, 230, "Directories", "", "gate", w=180),
        Node(790, 230, "File ids, sizes", "", "gate", w=180),
    ]
    query = Node(350, 370, "Query", "with --fast-dir", w=190)
    edges = [
        arrow(seg[0], fast[0], "copied"),
        arrow(seg[2], fast[1], "copied"),
        arrow(seg[3], fast[2], "copied"),
        arrow(seg[1], query, "postings", at=0.3),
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
        "for byte and every section except the posting lists. A query given "
        "--fast-dir reads directories, file ids and sizes from the copy and "
        "only the posting lists from the segment on the large disk.",
        1140,
        460,
        body,
    )


def charts():
    bars(
        "perf-size",
        "Index size in bytes per corpus byte (lower is better)",
        [
            ("1.x, four held-out indexes", 1.42, None, "{:.2f}"),
            ("Now, 3,900 files", None, 1.19, "{:.2f}"),
            ("Now, 1M files (estimate)", None, 0.86, "at most {:.2f}"),
        ],
        "1M files: calibrated from slices",
        keys=("1.x", "now"),
    )
    bars(
        "perf-cold-lookup",
        "Cold lookup of one rule in milliseconds (lower is better)",
        [
            ("p50", 33.8, 14.4, "{:.1f} ms"),
            ("p95", 79.2, 36.1, "{:.1f} ms"),
        ],
        "6.4 GB segment, signator rules",
        keys=("default read-ahead", "random-access advice"),
    )
    bars(
        "perf-query-latency",
        "Warm time for a whole rule set in seconds (lower is better)",
        [
            ("Signator, 1,687 rules", 9.21, 6.77, "{:.2f} s"),
            ("Signature-base", 25.7, 22.0, "{:.1f} s"),
            ("Elastic", 5.48, 4.49, "{:.2f} s"),
        ],
        "Malpedia",
        keys=("without probe", "with probe"),
    )
    bars(
        "perf-fast-copy",
        "Slow-disk requests per cold rule (lower is better)",
        [
            ("Signator", 150.5, 40.5, "{:.1f}"),
            ("Signature-base", 129.8, 26.7, "{:.1f}"),
            ("Elastic", 66.0, 16.5, "{:.1f}"),
        ],
        keys=("segment only", "with fast copy"),
    )


if __name__ == "__main__":
    for stale in ("deep-dive-build", "deep-dive-query", "perf-build-speed"):
        (OUT / f"{stale}.svg").unlink(missing_ok=True)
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
