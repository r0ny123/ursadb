"""Generate every ursadb docs diagram from one style and inline data.

Run from the repository root with `python tools/docs/generate_diagrams.py`.
"""

from pathlib import Path
import html

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
OUT = ROOT / "docs" / "img"
FONT = (HERE / "excalifont.b64").read_text().strip()

VIOLET = "#6d28d9"
LIGHT = "#ede9fe"
GREY = "#9ca3af"
GREY_BG = "#f3f4f6"
WHITE = "#ffffff"

STYLE = (
    f"@font-face{{font-family:Excalifont;src:url(data:font/woff2;base64,{FONT}) format('woff2')}}"
    "text{font-family:Excalifont,'Comic Neue',sans-serif;fill:#4c1d95;text-anchor:middle}"
    ".t{font-size:19px}.s{font-size:13px}.l{font-size:13px;fill:#6d28d9}"
    ".h{font-size:24px;fill:#4c1d95;text-anchor:start}.k{font-size:13px;fill:#6d28d9;text-anchor:start}"
    ".grey text{fill:#6b7280}"
)

DEFS = (
    '<defs><pattern id="hatch" width="10" height="10" patternUnits="userSpaceOnUse" '
    'patternTransform="rotate(45)"><rect width="10" height="10" fill="#f5f3ff"/>'
    '<line x1="0" y1="0" x2="0" y2="10" stroke="#c4b5fd" stroke-width="3"/></pattern>'
    '<marker id="ah" viewBox="0 0 10 10" refX="9" refY="5" markerWidth="8" '
    'markerHeight="8" orient="auto-start-reverse"><path d="M0,0 L10,5 L0,10 z" '
    'fill="#6d28d9"/></marker></defs>'
)


def e(text):
    return html.escape(str(text), quote=True)


def frame(name, title, desc, width, height, body):
    svg = (
        f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {width} {height}" '
        f'width="{width}" height="{height}" role="img" aria-labelledby="t d">'
        f'<title id="t">{e(title)}</title><desc id="d">{e(desc)}</desc>{DEFS}'
        f'<style>{STYLE}</style><rect width="{width}" height="{height}" fill="{WHITE}"/>'
        f'{body}</svg>'
    )
    OUT.mkdir(parents=True, exist_ok=True)
    (OUT / f"{name}.svg").write_text(svg + "\n")


def box(x, y, w, h, title, sub="", kind="compute", grey=False, now=False):
    if grey:
        fill, stroke = GREY_BG, GREY
    elif kind == "data":
        fill, stroke = "url(#hatch)", VIOLET
    elif kind == "gate":
        fill, stroke = WHITE, VIOLET
    else:
        fill, stroke = LIGHT, VIOLET
    dash = ' stroke-dasharray="7 5"' if kind == "gate" or grey else ""
    width = 3 if now else 2
    cy = y + h / 2 + (10 if sub else 0)
    bits = [
        f'<rect x="{x}" y="{y}" width="{w}" height="{h}" rx="10" fill="{fill}" '
        f'stroke="{stroke}" stroke-width="{width}"{dash}/>',
        f'<text x="{x + w / 2}" y="{cy}" class="t">{e(title)}</text>',
    ]
    if sub:
        bits.append(f'<text x="{x + w / 2}" y="{cy + 21}" class="s">{e(sub)}</text>')
    return "".join(bits)


def edge(x1, y1, x2, y2, label="", lx=None, ly=None, grey=False):
    color = GREY if grey else VIOLET
    bits = [f'<line x1="{x1}" y1="{y1}" x2="{x2}" y2="{y2}" stroke="{color}" '
            f'stroke-width="2" marker-end="url(#ah)"/>']
    if label:
        bits.append(f'<text x="{lx if lx is not None else (x1 + x2) / 2}" '
                    f'y="{ly if ly is not None else (y1 + y2) / 2 - 9}" class="l">{e(label)}</text>')
    return "".join(bits)


def legend(x, y, entries):
    out = []
    for i, (label, kind) in enumerate(entries):
        cx = x + i * 185
        if kind == "before":
            sw = f'<rect x="{cx}" y="{y}" width="24" height="16" fill="{GREY_BG}" stroke="{GREY}" stroke-width="2" stroke-dasharray="6 4"/>'
        elif kind == "data":
            sw = f'<rect x="{cx}" y="{y}" width="24" height="16" fill="url(#hatch)" stroke="{VIOLET}" stroke-width="2"/>'
        elif kind == "gate":
            sw = f'<rect x="{cx}" y="{y}" width="24" height="16" fill="{WHITE}" stroke="{VIOLET}" stroke-width="2" stroke-dasharray="6 4"/>'
        else:
            sw = f'<rect x="{cx}" y="{y}" width="24" height="16" fill="{LIGHT}" stroke="{VIOLET}" stroke-width="2"/>'
        out.append(sw + f'<text x="{cx + 31}" y="{y + 14}" class="k">{e(label)}</text>')
    return "".join(out)


def panel(x, heading, body, grey=False):
    cls = "grey" if grey else ""
    return f'<g transform="translate({x},0)"><text x="240" y="34" class="h">{e(heading)}</text><g class="{cls}">{body}</g></g>'


def pair(name, title, desc, left, right, entries, width=1110, height=440):
    frame(name, title, desc, width, height,
          panel(20, "Before", left, grey=True) + panel(560, "Now", right)
          + legend(30, height - 32, entries))


def bars(name, title, unit, rows):
    width, height, left, top, span = 920, 130 + 62 * len(rows), 300, 90, 540
    values = [v for _, b, n, _ in rows for v in (b, n) if v is not None]
    scale = span / (max(values) * 1.15)
    out = [f'<text x="24" y="42" class="h">{e(title)}</text>']
    for i, (label, before, now, fmt) in enumerate(rows):
        y = top + i * 62
        out.append(f'<text x="{left - 12}" y="{y + 24}" class="k">{e(label)}</text>')
        if before is not None:
            bw = max(2, before * scale)
            out.append(f'<rect x="{left}" y="{y}" width="{bw:.1f}" height="20" fill="{GREY}"/>')
            out.append(f'<text x="{left + bw + 8}" y="{y + 16}" class="k">{e(fmt.format(before))}</text>')
        if now is not None:
            nw = max(2, now * scale)
            ny = y + 26 if before is not None else y
            out.append(f'<rect x="{left}" y="{ny}" width="{nw:.1f}" height="20" fill="{VIOLET}"/>')
            out.append(f'<text x="{left + nw + 8}" y="{ny + 16}" class="k">{e(fmt.format(now))}</text>')
    out.append(legend(24, height - 26, [("before", "before"), ("now", "now"), ("unit: " + unit, "compute")]))
    frame(name, title,
          f"Horizontal bar chart of {title.lower()}, in {unit}. Grey bars are the before design; violet bars are now, with each value labelled.",
          width, height, "".join(out))


def overview():
    b = ""
    b += box(20, 40, 150, 70, "files", "in a manifest", "data")
    b += box(250, 40, 150, 70, "ursadb build")
    b += box(480, 40, 160, 70, "segments", "immutable files", "data")
    b += box(720, 40, 150, 70, "ursadb compact", "optional", "gate")
    b += box(250, 200, 150, 70, "query IR", "from the caller", "data")
    b += box(480, 200, 160, 70, "ursadb select")
    b += box(720, 200, 150, 70, "YARA scan", "in the caller", "gate")
    b += edge(170, 75, 248, 75, "list")
    b += edge(400, 75, 478, 75, "write")
    b += edge(640, 75, 718, 75, "merge")
    b += edge(400, 235, 478, 235, "IR")
    b += edge(640, 235, 718, 235, "candidate ids")
    b += edge(560, 110, 560, 198, "read", 572, 155)
    b += legend(20, 300, [("compute", "compute"), ("data", "data"), ("optional or gate", "gate")])
    frame("overview", "How ursadb fits into a YARA search",
          "A build turns a manifest into immutable segments. A caller sends query IR to select and scans only the candidate catalog ids it returns.",
          900, 340, b)


def segment_layout():
    b = f'<text x="20" y="34" class="h">On disk</text>'
    parts = [("header", 70), ("g4 postings", 150), ("w4 postings", 230), ("g3 postings", 310),
             ("directories", 390), ("file ids", 470), ("sizes", 550)]
    for label, y in parts:
        kind = "data" if label != "header" else "compute"
        b += box(20, y, 260, 56, label, "" if label == "header" else "with CRC32C" if label == "directories" else "", kind)
    b += box(20, 630, 260, 50, "trailer", "magic repeated", "data")
    b += f'<text x="330" y="34" class="h">A lookup walks</text>'
    b += box(340, 70, 200, 56, "header", "root offset")
    b += box(580, 70, 200, 56, "root node", "top 10 bits", "data")
    b += box(580, 160, 200, 56, "mid node", "next 10 bits", "data")
    b += box(580, 250, 200, 56, "block", "4096 grams", "data")
    b += box(580, 340, 200, 56, "postings", "varint or EF", "data")
    b += edge(540, 98, 578, 98, "offset")
    b += edge(680, 126, 680, 158, "10 bits")
    b += edge(680, 216, 680, 248, "10 bits")
    b += edge(680, 306, 680, 338, "12 bits")
    b += legend(330, 430, [("compute", "compute"), ("data", "data")])
    frame("segment-layout", "Segment layout and a gram lookup",
          "The header points to a three-level directory. A lookup splits the gram key into 10, 10 and 12 bits, walks root to mid to block, then reads one posting list.",
          840, 710, b)


def before_after():
    def layout(grey):
        s = dict(grey=grey, now=not grey)
        b = box(10, 70, 150, 66, "Client", "response text" if grey else "CLI or Python", **s)
        b += box(190, 70, 150, 66, "Front end", "ZMQ Context" if grey else "in-process", **s)
        b += box(370, 70, 150, 66, "Engine", "C++ daemon" if grey else "Rust library", **s)
        b += box(190, 230, 150, 66, "State", "iterator map" if grey else "mmap segments", "data", grey)
        b += box(370, 230, 150, 66, "On disk", "1.x db.ursa" if grey else "segments v1", "data", grey)
        b += edge(160, 103, 188, 103, "command", 174, 92, grey)
        b += edge(340, 103, 368, 103, "query", 354, 92, grey)
        b += edge(445, 136, 265, 228, "pop", 350, 175, grey)
        b += edge(445, 263, 445, 230, "read", 466, 246, grey)
        b += f'<text x="10" y="330" class="k">{"26.1 ms ping at 10k iterators" if grey else "GIL released, no iterator state"}</text>'
        return b
    pair("before-after-system", "ursadb before and now",
         "Before, a ZMQ daemon kept iterator state and copied a database snapshot for every command. Now one Rust CLI and library read immutable segments in-process, with the GIL released from Python.",
         layout(True), layout(False),
         [("compute", "compute"), ("data", "data"), ("before", "before"), ("now", "now")])


def build_flow():
    b = ""
    b += box(20, 80, 140, 60, "Manifest", "catalog id + path", "data")
    b += box(200, 80, 140, 60, "Workers", "read, grams")
    b += box(380, 80, 140, 60, "Runs", "128 KiB frames", "data")
    b += box(560, 80, 140, 60, "Merges", "fan-in 256")
    b += box(740, 80, 140, 60, "Segment", "hard-link publish", "data")
    b += box(380, 220, 140, 60, "Scratch", "resume + CRC", "data")
    b += edge(160, 110, 198, 110, "scan")
    b += edge(340, 110, 378, 110, "spill")
    b += edge(520, 110, 558, 110, "merge")
    b += edge(700, 110, 738, 110, "encode")
    b += edge(450, 140, 450, 218, "checkpoint")
    b += edge(520, 250, 738, 250, "fingerprint", 630, 238)
    b += legend(20, 310, [("compute", "compute"), ("data", "data")])
    frame("build-flow", "How a segment is built",
          "Workers scan files and spill sorted runs. Merge passes fold runs into partitions, and the final merge writes a segment that is published with a hard link.",
          920, 350, b)


def query_flow():
    b = ""
    b += box(20, 80, 140, 60, "Query IR", "JSON", "data")
    b += box(200, 80, 140, 60, "Plan", "flatten, dedup")
    b += box(380, 80, 140, 60, "Gram lookup", "g4, w4, g3")
    b += box(560, 80, 140, 60, "Intersect", "shortest first")
    b += box(740, 80, 140, 60, "File ids", "sorted, distinct", "data")
    b += box(380, 220, 140, 60, "Size leaf", "size column", "data")
    b += edge(160, 110, 198, 110, "nodes")
    b += edge(340, 110, 378, 110, "grams")
    b += edge(520, 110, 558, 110, "lists")
    b += edge(700, 110, 738, 110, "union")
    b += edge(450, 140, 450, 218, "ranges")
    b += edge(520, 250, 738, 250, "filter", 630, 238)
    b += legend(20, 310, [("compute", "compute"), ("data", "data")])
    frame("query-flow", "How a query runs",
          "The planner turns IR nodes into gram lookups and size ranges. Posting lists are intersected shortest first and the result is sorted, distinct catalog ids.",
          920, 350, b)


def compaction_flow():
    b = ""
    for i in range(3):
        b += box(20, 60 + i * 70, 150, 54, f"segment {i + 1}", "immutable", "data")
        b += edge(170, 87 + i * 70, 250, 150, "", grey=False)
    b += box(260, 120, 170, 60, "Partition workers", "128 MiB buffer")
    b += box(470, 120, 150, 60, "Merged lists", "ids shifted", "data")
    b += box(660, 120, 150, 60, "New segment", "hard-link publish", "data")
    b += box(260, 250, 170, 60, "Scratch", "s2-compact-*", "data")
    b += edge(430, 150, 468, 150, "append")
    b += edge(620, 150, 658, 150, "verify")
    b += edge(345, 180, 345, 248, "spill")
    b += legend(20, 340, [("compute", "compute"), ("data", "data")])
    frame("compaction-flow", "How compaction works",
          "Inputs must agree on capabilities, slice and chunking. Partition workers merge each gram's lists in input order, shifting ids, then publish one new segment.",
          860, 380, b)


def fast_copy_layout():
    b = f'<text x="20" y="34" class="h">Segment</text>'
    b += box(20, 60, 220, 50, "header")
    for i, label in enumerate(["g4 postings", "w4 postings", "g3 postings"]):
        b += box(20, 120 + i * 58, 220, 46, label, "on the index disk", "data")
    for i, label in enumerate(["directories", "file ids", "sizes", "units"]):
        b += box(20, 300 + i * 58, 220, 46, label, "", "data")
    b += f'<text x="300" y="34" class="h">Fast copy in --fast-dir</text>'
    b += box(300, 60, 220, 50, "same header", "byte identical", "gate")
    for i, label in enumerate(["directories", "file ids", "sizes", "units"]):
        b += box(300, 300 + i * 58, 220, 46, label, "on the fast disk", "data")
    b += edge(240, 323, 298, 323, "copied")
    b += edge(240, 149, 298, 149, "not copied", 269, 138)
    b += f'<text x="570" y="120" class="k">Postings still come from the segment.</text>'
    b += f'<text x="570" y="150" class="k">A stale or short copy is ignored.</text>'
    b += legend(300, 560, [("data", "on disk"), ("gate", "optional"), ("compute", "compute")])
    frame("fast-copy-layout", "Fast copy layout",
          "The fast copy holds the header and every section except postings. Directory reads move to the fast disk; postings still come from the segment.",
          860, 600, b)


def deep_dive_regen():
    b = box(20, 70, 150, 60, "Manifest", "id + path", "data")
    b += box(210, 70, 150, 60, "Scan", "grams")
    b += box(400, 70, 150, 60, "Runs", "spill", "data")
    b += box(400, 210, 150, 60, "Merge", "partitions")
    b += box(210, 210, 150, 60, "Verify", "CRC, layout")
    b += box(20, 210, 150, 60, "Segment", "published", "data")
    b += edge(170, 100, 208, 100, "read")
    b += edge(360, 100, 398, 100, "sort")
    b += edge(475, 130, 475, 208, "fan-in")
    b += edge(398, 240, 360, 240, "encode")
    b += edge(208, 240, 170, 240, "check")
    b += legend(20, 300, [("compute", "compute"), ("data", "data")])
    frame("deep-dive-build", "Build internals",
          "Files are scanned in id order, sorted runs are spilled and merged, and the finished segment is verified before publication.",
          600, 340, b)
    b = box(20, 80, 140, 60, "IR", "JSON", "data")
    b += box(200, 80, 140, 60, "Plan", "grams, sizes")
    b += box(380, 80, 140, 60, "Directory", "3 levels", "data")
    b += box(560, 80, 140, 60, "Postings", "varint / EF", "data")
    b += box(380, 220, 140, 60, "Intersect", "shortest first")
    b += box(560, 220, 140, 60, "Ids", "candidates", "data")
    b += edge(160, 110, 198, 110, "nodes")
    b += edge(340, 110, 378, 110, "keys")
    b += edge(520, 110, 558, 110, "offsets")
    b += edge(630, 140, 450, 218, "lists", 530, 175)
    b += edge(520, 250, 558, 250, "union")
    b += legend(20, 310, [("compute", "compute"), ("data", "data")])
    frame("deep-dive-query", "Query internals",
          "A query walks the directory to find posting lists, intersects them shortest first, and returns sorted candidate ids.",
          740, 350, b)


def charts():
    bars("perf-build-speed", "Index build throughput before and now", "MB per CPU-second", [
        ("One-shot build", 6.0, 14.7, "{:.1f}"),
    ])
    bars("perf-query-latency", "Warm query time with the short-candidate probe", "seconds", [
        ("Signator, 1,687 rules", 9.21, 6.77, "{:.2f} s"),
        ("Signature-base", 25.7, 22.0, "{:.1f} s"),
        ("Elastic", 5.48, 4.49, "{:.2f} s"),
    ])
    bars("perf-cold-lookup", "Cold signator lookup before and now", "milliseconds", [
        ("Cold lookup, p50", 33.8, 14.4, "{:.1f} ms"),
        ("Cold lookup, p95", 79.2, 36.1, "{:.1f} ms"),
    ])
    bars("perf-fast-copy", "Cold dump-rules time before and now", "milliseconds", [
        ("Signator", 13.6, 8.0, "{:.1f} ms"),
        ("Signature-base", 11.7, 7.0, "{:.1f} ms"),
        ("Elastic", 12.2, 9.6, "{:.1f} ms"),
    ])
    bars("perf-size", "Index size relative to corpus", "bytes per corpus byte", [
        ("1M files, calibrated", 1.42, 0.86, "{:.2f}"),
        ("3,900 files", 1.42, 1.19, "{:.2f}"),
    ])


if __name__ == "__main__":
    overview()
    segment_layout()
    before_after()
    build_flow()
    query_flow()
    compaction_flow()
    fast_copy_layout()
    deep_dive_regen()
    charts()
    print(f"generated {len(list(OUT.glob('*.svg')))} SVGs in {OUT}")
