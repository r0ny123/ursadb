# Write docs

How the ursadb documentation is organised, how diagrams are drawn, and how
to check that the site renders. The same rules apply to the
[mquery site](https://r0ny123.github.io/mquery/).

## Site structure

Each repo uses the same folders and the same order in the left navigation:

```
index.md          what the tool is, one picture, quickstart, "where next" cards
get-started/      install and a first hands-on session
guides/           one page per task: "How do I ...?"
concepts/         the mental model: architecture, how a run works, what changed, performance
internals/        one page per component, for contributors and curious users
reference/        commands, formats, IR and limits, as tables checked against source
contributing/     develop, test and write docs
```

Start a page with one or two sentences saying what it is for. Long pages get
an "In short" box with three bullets. Use plain headings, end with two to four
Related links, and leave out an outro. Keep sections at about eight pages; a
page answers one question.

## Component pages

Every internals page follows the same eight sections:

1. What it does, and where it sits in the architecture picture.
2. Before and now, as a diagram pair with identical layout and legend, plus a
   short table of what changed, why it matters and the evidence.
3. How it works, as a numbered flow and one diagram.
4. Why it is faster or safer: the mechanism, then a number with its method.
5. Configuration: the flags or keys that change behaviour, with defaults.
6. Design decisions and the trade-offs, including rejected options.
7. Edge cases: crash, full disk, timeout and bad input, and how they surface.
8. Related links.

Short components may merge sections four to six. Do not pad a page to reach a
line count.

## Diagrams

- Mermaid for sequences, flows and state machines. Use plain `mermaid` fences,
  the default theme, `flowchart LR` or `sequenceDiagram`, and at most about
  twelve nodes per diagram.
- SVG for architecture pictures, on-disk layouts and before/after pairs.
  Generate them from `tools/docs/generate_diagrams.py` with data kept in the
  script. One violet hue, Excalifont, solid boxes for compute, hatched boxes
  for data, dashed boxes for optional parts or gates. Arrows say what flows.
- Charts are generated the same way. Horizontal bars, violet now and grey
  before, a value on each bar and the unit in the title. Call a cloud-derived
  number "measured in a cloud container (estimate)" in the caption or text.
- One idea per diagram, a one-line caption saying what to notice, the same
  name, shape and position for a component across diagrams, and alt text that
  says what the picture contains.

## Evidence and voice

Every performance claim carries the number, what was measured, the corpus,
rules and box, and the method. Baseline numbers are labelled "before". Check
every flag, key, default and limit against the source before writing it down.
Use short sentences, plain words and second person. Define a term on first
use. No emoji, no em-dashes, no marketing words and no filler intros.

## Checks

Build with Zensical, then render every page in Playwright:

```sh
uvx zensical build --strict
uv run --with playwright python tools/docs/check_render.py
```

The render check starts a local server over the built site and fails on a
Mermaid syntax error, a broken image, a console error or a missing alt text.
Fix the cause and run it again until it is clean.

## Related

- [Develop](develop.md)
- [Architecture overview](../concepts/architecture.md)
- [Internals index](../internals/index.md)
