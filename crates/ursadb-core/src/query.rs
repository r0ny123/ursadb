//! Query evaluation over the translator IR.
//!
//! A query is the JSON IR that mquery's YARA-X translator emits:
//!
//! * `"all"`: every file;
//! * `{"lit": HEX}`: the files that may contain these bytes;
//! * `{"filesize_lt": N}`, `{"filesize_le": N}`, and `{"size": [[LO, HI], ...]}`,
//!   files whose size is in any of the inclusive ranges;
//! * `{"and": [...]}`, `{"or": [...]}` and `{"min": K, "of": [...]}`, with at
//!   least one child and `1 <= K <= children`;
//! * `{"near": NODE, "span": N}`, where `NODE` is built of `lit`, `and` and
//!   `or` only: the files that may hold what `NODE` asks for within some
//!   `N` consecutive bytes.
//!
//! Any other node, key or value is an error, never ignored.
//!
//! A literal of 4 or more bytes needs every g4 gram of it and every w4 gram
//! (each 8-byte window that is 4 printable UTF-16LE characters, at any
//! offset). A 3-byte literal needs its g3 gram; a shorter one matches every
//! file. A gram kind or size column the segment lacks is skipped, which only
//! widens the result. Packed files are asked for the g4 grams they are
//! listed under and for g3 grams (see [`crate::grams`]).
//!
//! A chunked segment lists the units a g4 or w4 gram is in, not the files
//! (see [`crate::units`]). Outside `near`, every gram is taken to the files
//! of its units before anything is combined, so a node means what it does
//! on any other segment. Inside a `near` whose span is at most the
//! segment's window, the node is evaluated on units, and the result is the
//! files of the units that satisfy it: N bytes that lie in a file lie whole
//! in one of its units. Its 3-byte literals, whose grams are listed by
//! file, are left out there and asked of the files instead. A longer span,
//! or a literal longer than the span, makes the `near` its node, as does a
//! segment that is not chunked.

use crate::codec::{PostingCursor, PostingRange};
use crate::grams::{is_sampled, wide4, PACKED};
use crate::reader::{self, Touched};
use crate::units::group_ends;
use crate::{Error, Kind, Postings, Result, Segment, CAP_G3, CAP_G4, CAP_PACKED, CAP_SIZE, CAP_W4};
use serde_json::Value;
use std::cmp::Ordering;
use std::collections::{btree_map::Entry, BTreeMap};
use std::ops::Range;
use std::sync::atomic::{self, AtomicBool};
use std::time::Instant;

/// Inclusive file size ranges; a file matches if its size is in any of them.
type Ranges = Vec<(u64, u64)>;

/// A parsed translator IR node.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Query {
    All,
    Lit(Vec<u8>),
    Size(Ranges),
    And(Vec<Query>),
    Or(Vec<Query>),
    Min(usize, Vec<Query>),
    /// The node, of `Lit`, `And` and `Or` only, within a span of bytes.
    Near(Box<Query>, u64),
}

impl Query {
    pub fn from_json(json: &str) -> Result<Self> {
        let value: Value = serde_json::from_str(json).map_err(|e| Error::Query(e.to_string()))?;
        Self::from_value(&value)
    }

    pub fn from_value(value: &Value) -> Result<Self> {
        let bad = || {
            let mut node = value.to_string();
            if node.len() > 200 {
                node.truncate(node.floor_char_boundary(200));
                node.push_str("...");
            }
            Error::Query(format!("unsupported IR node {node}"))
        };
        let children = |v: &Value| -> Result<Vec<Query>> {
            let list = v.as_array().filter(|l| !l.is_empty()).ok_or_else(bad)?;
            list.iter().map(Self::from_value).collect()
        };
        if value.as_str() == Some("all") {
            return Ok(Self::All);
        }
        let node = value.as_object().ok_or_else(bad)?;
        let mut keys: Vec<&str> = node.keys().map(String::as_str).collect();
        keys.sort_unstable();
        let num = |key: &str| node[key].as_u64().ok_or_else(bad);
        match keys[..] {
            ["lit"] => node["lit"].as_str().and_then(parse_hex).map(Self::Lit).ok_or_else(bad),
            ["filesize_lt"] => Ok(Self::Size(
                num("filesize_lt")?.checked_sub(1).map(|n| (0, n)).into_iter().collect(),
            )),
            ["filesize_le"] => Ok(Self::Size(vec![(0, num("filesize_le")?)])),
            ["size"] => {
                let ranges = node["size"].as_array().ok_or_else(bad)?;
                let range = |r: &Value| match r.as_array().map(Vec::as_slice) {
                    Some([lo, hi]) => match (lo.as_u64(), hi.as_u64()) {
                        (Some(lo), Some(hi)) if lo <= hi => Some((lo, hi)),
                        _ => None,
                    },
                    _ => None,
                };
                ranges.iter().map(range).collect::<Option<_>>().map(Self::Size).ok_or_else(bad)
            }
            ["and"] => Ok(Self::And(children(&node["and"])?)),
            ["or"] => Ok(Self::Or(children(&node["or"])?)),
            ["min", "of"] => {
                let args = children(&node["of"])?;
                match usize::try_from(num("min")?) {
                    Ok(k) if (1..=args.len()).contains(&k) => Ok(Self::Min(k, args)),
                    _ => Err(bad()),
                }
            }
            ["near", "span"] => {
                let inner = Self::from_value(&node["near"])?;
                match inner.is_local() {
                    true => Ok(Self::Near(Box::new(inner), num("span")?)),
                    false => Err(bad()),
                }
            }
            _ => Err(bad()),
        }
    }

    /// Whether the node is made of `Lit`, `And` and `Or` only.
    fn is_local(&self) -> bool {
        match self {
            Self::Lit(_) => true,
            Self::And(args) | Self::Or(args) => args.iter().all(Self::is_local),
            _ => false,
        }
    }

    /// The longest literal in the node.
    fn longest_literal(&self) -> usize {
        match self {
            Self::Lit(lit) => lit.len(),
            Self::And(args) | Self::Or(args) | Self::Min(_, args) => {
                args.iter().map(Self::longest_literal).max().unwrap_or(0)
            }
            Self::Near(inner, _) => inner.longest_literal(),
            Self::All | Self::Size(_) => 0,
        }
    }
}

fn parse_hex(hex: &str) -> Option<Vec<u8>> {
    if !hex.len().is_multiple_of(2) || !hex.bytes().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    (0..hex.len()).step_by(2).map(|i| u8::from_str_radix(&hex[i..i + 2], 16).ok()).collect()
}

/// Result of querying one or more segments.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SelectResult {
    /// Sorted, distinct candidate catalog file ids.
    pub ids: Vec<u64>,
    /// False if the deadline ran out before all segments finished.
    pub complete: bool,
    /// The bytes of the distinct segment file pages the query read: directory
    /// nodes and blocks, posting lists, sizes and file ids. That is what it
    /// reads from disk with a cold page cache, not counting read-ahead.
    pub bytes_touched: u64,
}

enum EvalError {
    Segment(Error),
    TimedOut,
}

impl From<Error> for EvalError {
    fn from(err: Error) -> Self {
        Self::Segment(err)
    }
}

type EvalResult<T> = std::result::Result<T, EvalError>;

#[derive(Clone, Copy)]
struct Deadline(Option<Instant>);

impl Deadline {
    fn check(self) -> EvalResult<()> {
        if self.0.is_some_and(|at| Instant::now() >= at) {
            return Err(EvalError::TimedOut);
        }
        Ok(())
    }
}

/// Evaluates `query` over `segments` and returns sorted, distinct catalog file ids.
///
/// Stops early and returns `complete = false` if `deadline` is reached.
pub fn select(
    segments: &[&Segment],
    query: &Query,
    deadline: Option<Instant>,
) -> Result<SelectResult> {
    let overlap = cfg!(target_os = "linux") && reader::recent_disk_reads();
    select_ids_with(segments, query, deadline, overlap)
}

fn select_ids_with(
    segments: &[&Segment],
    query: &Query,
    deadline: Option<Instant>,
    overlap: bool,
) -> Result<SelectResult> {
    let mut found = select_with(segments, query, deadline, overlap, false)?;
    found.ids.sort_unstable();
    found.ids.dedup();
    Ok(SelectResult {
        ids: found.ids,
        complete: found.complete,
        bytes_touched: found.touched.bytes(),
    })
}

/// Counts matches without reading catalog ids. Each catalog id must occur
/// only once across the supplied segments. On timeout, counts the segments
/// that finished and returns `complete = false`.
pub fn select_count(
    segments: &[&Segment],
    query: &Query,
    deadline: Option<Instant>,
) -> Result<(u64, bool)> {
    let overlap = cfg!(target_os = "linux") && reader::recent_disk_reads();
    let found = select_with(segments, query, deadline, overlap, true)?;
    Ok((found.count, found.complete))
}

struct Matches {
    ids: Vec<u64>,
    count: u64,
    touched: Touched,
    complete: bool,
}

/// Walks up to four groups of segments at once if `overlap`.
/// Each group stops at the deadline by itself, so a timed out result holds a
/// prefix of every group rather than of all segments.
fn select_with(
    segments: &[&Segment],
    query: &Query,
    deadline: Option<Instant>,
    overlap: bool,
    count_only: bool,
) -> Result<Matches> {
    let faulted = AtomicBool::new(false);
    let evaluate = |group: &[&Segment]| {
        let (result, group_faulted) =
            reader::observe_reads(|| select_group(group, query, Deadline(deadline), count_only));
        faulted.fetch_or(group_faulted, atomic::Ordering::Relaxed);
        result
    };
    let result = if overlap && segments.len() > 1 {
        let width = segments.len().div_ceil(4);
        let (first, rest) = segments.split_at(width);
        std::thread::scope(|scope| -> Result<_> {
            let mut workers = Vec::new();
            for group in rest.chunks(width) {
                let worker =
                    std::thread::Builder::new().spawn_scoped(scope, move || evaluate(group));
                workers.push((group, worker));
            }
            let mut found = evaluate(first)?;
            for (group, worker) in workers {
                let more = match worker {
                    Ok(worker) => {
                        worker.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic))
                    }
                    Err(_) => evaluate(group),
                }?;
                found.ids.extend(more.ids);
                found.count += more.count;
                found.touched.extend(more.touched);
                found.complete &= more.complete;
            }
            Ok(found)
        })
    } else {
        evaluate(segments)
    };
    reader::note_query(faulted.into_inner());
    result
}

fn select_group(
    segments: &[&Segment],
    query: &Query,
    deadline: Deadline,
    count_only: bool,
) -> Result<Matches> {
    let mut found = Matches {
        ids: Vec::new(),
        count: 0,
        touched: if count_only { Touched::off() } else { Touched::new() },
        complete: true,
    };
    for segment in segments {
        match select_segment(segment, query, deadline, &mut found, count_only) {
            Ok(()) => {}
            Err(EvalError::TimedOut) => {
                found.complete = false;
                break;
            }
            Err(EvalError::Segment(err)) => return Err(err),
        }
    }
    Ok(found)
}

fn push_catalog_ids(
    segment: &Segment,
    ids: impl ExactSizeIterator<Item = u32>,
    deadline: Deadline,
    out: &mut Vec<u64>,
    touched: &mut Touched,
) -> EvalResult<()> {
    out.reserve(ids.len());
    for (i, id) in ids.enumerate() {
        if i & 4095 == 0 {
            deadline.check()?;
        }
        out.push(segment.file_id_counted(id, touched)?.0);
    }
    Ok(())
}

fn select_segment(
    segment: &Segment,
    query: &Query,
    deadline: Deadline,
    found: &mut Matches,
    count_only: bool,
) -> EvalResult<()> {
    deadline.check()?;
    if segment.file_count() == 0 {
        return Ok(());
    }
    let window = segment.units().map(|units| u64::from(units.chunking.window));
    let caps = segment.capabilities() & !OF_PACKED;
    let mut plan = compile(query, caps, window);
    if caps & CAP_PACKED != 0 {
        let of_packed = compile(query, caps | OF_PACKED, window);
        if of_packed != plan {
            let packed = Plan::Grams(vec![(Kind::W4, PACKED)]);
            plan = compile_or([plan, compile_and([packed, of_packed])]);
        }
    }
    let mut scratch = Scratch::default();
    let Matches { ids: out, count, touched, .. } = found;
    let mut select = |group, touched: &mut Touched| {
        let view = View { segment, group };
        let matched = eval_plan(view, &plan, false, deadline, &mut scratch, touched)?;
        if count_only {
            *count += match matched {
                MatchSet::Empty => 0,
                MatchSet::All => u64::from(view.files().end - view.files().start),
                MatchSet::Ids(ids) => ids.len() as u64,
            };
            return Ok(());
        }
        match matched {
            MatchSet::Empty => Ok(()),
            MatchSet::All => push_catalog_ids(segment, view.files(), deadline, out, touched),
            MatchSet::Ids(local) => {
                for batch in local.chunks(4096) {
                    deadline.check()?;
                    segment.prefetch_file_ids(batch);
                    push_catalog_ids(segment, batch.iter().copied(), deadline, out, touched)?;
                }
                Ok(())
            }
        }
    };
    match select(None, touched) {
        Err(EvalError::Segment(Error::OutsideSlice)) if !segment.unit_group_bytes().is_empty() => {
            // A missing gram or an empty intersection can stop an original
            // input before it is asked for a gram outside its slice.
            touched.add(segment.unit_group_bytes());
            for group in groups(segment) {
                select(Some(group), touched)?;
            }
            Ok(())
        }
        result => result,
    }
}

#[derive(Clone, Copy)]
struct Group {
    start: (u32, u32),
    end: (u32, u32),
}

impl Group {
    fn files(self) -> Range<u32> {
        self.start.0..self.end.0
    }

    fn ids(self, kind: Kind) -> Range<u32> {
        if kind.lists_units() {
            self.start.1..self.end.1
        } else {
            self.files()
        }
    }
}

fn groups(segment: &Segment) -> impl Iterator<Item = Group> + '_ {
    let end = (segment.file_count(), segment.units().expect("grouped segment").count);
    group_ends(segment.unit_group_bytes())
        .chain([end])
        .scan((0, 0), |start, end| Some(Group { start: std::mem::replace(start, end), end }))
}

#[derive(Clone, Copy)]
struct View<'a> {
    segment: &'a Segment,
    group: Option<Group>,
}

impl View<'_> {
    fn files(self) -> Range<u32> {
        self.group.map_or(0..self.segment.file_count(), Group::files)
    }
}

#[derive(Clone, Debug, PartialEq)]
enum Plan {
    All,
    Empty,
    Grams(Vec<(Kind, u32)>),
    Size(Ranges),
    And {
        grams: Vec<(Kind, u32)>,
        children: Vec<Plan>,
        sizes: Vec<Ranges>,
    },
    Or(Vec<Plan>),
    Min(usize, Vec<Plan>),
    /// The files of the units that match the plan, of grams, `And` and `Or`.
    Near(Box<Plan>),
}

/// Set in the capabilities a plan is compiled for if it is for the packed
/// files only. No segment has this one.
const OF_PACKED: u32 = 1 << 31;

fn literal_grams(lit: &[u8], caps: u32) -> Vec<(Kind, u32)> {
    let mut grams = Vec::new();
    if caps & CAP_G4 != 0 {
        let g4 = lit.windows(4).map(|w| u32::from_be_bytes(w.try_into().unwrap()));
        let g4 = g4.filter(|&gram| caps & OF_PACKED == 0 || is_sampled(gram));
        grams.extend(g4.map(|gram| (Kind::G4, gram)));
    }
    if caps & CAP_G3 != 0 && (lit.len() == 3 || caps & OF_PACKED != 0) {
        grams.extend(lit.windows(3).map(|w| (Kind::G3, u32::from_be_bytes([0, w[0], w[1], w[2]]))));
    }
    if caps & CAP_W4 != 0 {
        grams.extend(
            lit.windows(8)
                .filter_map(|w| wide4(u64::from_be_bytes(w.try_into().unwrap())))
                .map(|key| (Kind::W4, key)),
        );
    }
    grams.sort_unstable();
    grams.dedup();
    grams
}

/// `window` is that of a chunked segment.
fn compile(query: &Query, caps: u32, window: Option<u64>) -> Plan {
    match query {
        Query::All => Plan::All,
        Query::Lit(lit) => {
            let grams = literal_grams(lit, caps);
            if grams.is_empty() {
                Plan::All
            } else {
                Plan::Grams(grams)
            }
        }
        Query::Size(ranges) => {
            if caps & CAP_SIZE == 0 || ranges.contains(&(0, u64::MAX)) {
                Plan::All
            } else if ranges.is_empty() {
                Plan::Empty
            } else {
                Plan::Size(ranges.clone())
            }
        }
        Query::And(args) => compile_and(args.iter().map(|q| compile(q, caps, window))),
        Query::Or(args) => compile_or(args.iter().map(|q| compile(q, caps, window))),
        Query::Min(min, args) => compile_min(*min, args.iter().map(|q| compile(q, caps, window))),
        Query::Near(inner, span) => {
            // Only a span the window covers is sure to lie in one unit, and
            // a literal is never shorter than the bytes it stands for.
            let span = (*span).max(inner.longest_literal() as u64);
            match window {
                Some(window) if span <= window => compile_near(inner, caps),
                _ => compile(inner, caps, window),
            }
        }
    }
}

/// The plan of a node inside a `near` that a chunked segment's window
/// covers. What can be asked of units is put under one `Plan::Near`; the
/// rest, 3-byte literals and whatever is joined with them, is asked of the
/// files, which is never less than the node asks for.
fn compile_near(query: &Query, caps: u32) -> Plan {
    let of_units = |plan| match plan {
        Plan::All | Plan::Empty => plan,
        plan => Plan::Near(Box::new(plan)),
    };
    let (args, all) = match query {
        // Its grams are g4 and w4, which are listed by unit.
        Query::Lit(lit) if lit.len() > 3 => return of_units(compile(query, caps, None)),
        Query::And(args) => (args, true),
        Query::Or(args) => (args, false),
        _ => return compile(query, caps, None),
    };
    let join = |plans: Vec<Plan>| if all { compile_and(plans) } else { compile_or(plans) };
    let (mut units, mut files) = (Vec::new(), Vec::new());
    for plan in args.iter().map(|arg| compile_near(arg, caps)) {
        match plan {
            Plan::Near(inner) => units.push(*inner),
            other => files.push(other),
        }
    }
    if !units.is_empty() {
        files.push(of_units(join(units)));
    }
    join(files)
}

/// At least `min` of `plans`: children that match every file count as met,
/// children that match none are dropped, and the degenerate cases become
/// `And`/`Or`/`All`/`Empty`.
fn compile_min(min: usize, plans: impl IntoIterator<Item = Plan>) -> Plan {
    let mut needed = min;
    let mut kept = Vec::new();
    for plan in plans {
        match plan {
            Plan::All => needed = needed.saturating_sub(1),
            Plan::Empty => {}
            other => kept.push(other),
        }
    }
    if needed == 0 {
        Plan::All
    } else if needed > kept.len() {
        Plan::Empty
    } else if needed == kept.len() {
        compile_and(kept)
    } else if needed == 1 {
        compile_or(kept)
    } else {
        Plan::Min(needed, kept)
    }
}

fn compile_and(plans: impl IntoIterator<Item = Plan>) -> Plan {
    let mut grams = Vec::new();
    let mut children = Vec::new();
    let mut sizes = Vec::new();
    let mut stack: Vec<Plan> = plans.into_iter().collect();
    stack.reverse();
    while let Some(plan) = stack.pop() {
        match plan {
            Plan::Empty => return Plan::Empty,
            Plan::All => {}
            Plan::Grams(g) => grams.extend(g),
            Plan::Size(r) => sizes.push(r),
            Plan::And { grams: g, children: c, sizes: s } => {
                grams.extend(g);
                sizes.extend(s);
                stack.extend(c.into_iter().rev());
            }
            other @ (Plan::Or(_) | Plan::Min(..) | Plan::Near(_)) => children.push(other),
        }
    }
    grams.sort_unstable();
    grams.dedup();
    sizes.sort_unstable();
    sizes.dedup();
    if grams.is_empty() && children.is_empty() && sizes.is_empty() {
        Plan::All
    } else if children.is_empty() && sizes.is_empty() {
        Plan::Grams(grams)
    } else if grams.is_empty() && children.is_empty() && sizes.len() == 1 {
        Plan::Size(sizes.pop().unwrap())
    } else {
        Plan::And { grams, children, sizes }
    }
}

fn compile_or(plans: impl IntoIterator<Item = Plan>) -> Plan {
    let mut kept = Vec::new();
    let mut stack: Vec<Plan> = plans.into_iter().collect();
    stack.reverse();
    while let Some(plan) = stack.pop() {
        match plan {
            Plan::All => return Plan::All,
            Plan::Empty => {}
            Plan::Or(nested) => stack.extend(nested.into_iter().rev()),
            other => kept.push(other),
        }
    }
    match kept.len() {
        0 => Plan::Empty,
        1 => kept.pop().unwrap(),
        _ => Plan::Or(kept),
    }
}

enum MatchSet {
    All,
    Empty,
    Ids(Vec<u32>),
}

impl MatchSet {
    fn from_vec(ids: Vec<u32>) -> Self {
        if ids.is_empty() {
            Self::Empty
        } else {
            Self::Ids(ids)
        }
    }
}

/// The ids that match `plan`: of units if `units`, which takes a chunked
/// segment and a plan from inside a `Near`, and of files otherwise.
fn eval_plan<'a>(
    view: View<'a>,
    plan: &Plan,
    units: bool,
    deadline: Deadline,
    scratch: &mut Scratch<'a>,
    touched: &mut Touched,
) -> EvalResult<MatchSet> {
    deadline.check()?;
    match plan {
        Plan::All => Ok(MatchSet::All),
        Plan::Empty => Ok(MatchSet::Empty),
        Plan::Grams(grams) => eval_grams(view, grams, units, deadline, scratch, touched),
        Plan::Size(ranges) => eval_filesize(view, std::slice::from_ref(ranges), deadline, touched),
        Plan::And { grams, children, sizes } => {
            eval_and(view, grams, children, sizes, units, deadline, scratch, touched)
        }
        Plan::Or(children) => eval_or(view, children, units, deadline, scratch, touched),
        Plan::Min(min, args) => eval_min(view, *min, args, deadline, scratch, touched),
        Plan::Near(inner) => match eval_plan(view, inner, true, deadline, scratch, touched)? {
            MatchSet::Ids(ids) => {
                files_of_units(view.segment, &ids, view.files(), deadline, touched)
            }
            // Every unit is in some file, but not every file has a unit.
            other => Ok(other),
        },
    }
}

/// The files that any of `units` is in.
fn files_of_units(
    segment: &Segment,
    units: &[u32],
    range: Range<u32>,
    deadline: Deadline,
    touched: &mut Touched,
) -> EvalResult<MatchSet> {
    let mut found = vec![0u64; range.len().div_ceil(64)];
    for (i, &unit) in units.iter().enumerate() {
        if i & 4095 == 0 {
            deadline.check()?;
        }
        for file in segment.unit_files(unit, touched)?.0 {
            if !range.contains(&file) {
                return Err(Error::Corrupt("unit file out of range").into());
            }
            let file = file - range.start;
            found[file as usize / 64] |= 1 << (file % 64);
        }
    }
    let mut files = Vec::new();
    for (at, mut word) in found.into_iter().enumerate() {
        while word != 0 {
            files.push(range.start + at as u32 * 64 + word.trailing_zeros());
            word &= word - 1;
        }
    }
    Ok(MatchSet::from_vec(files))
}

/// How many units a list may hold for each file still in hand and be worth
/// taking to its files.
const UNITS_PER_FILE: usize = 64;

#[derive(Default)]
struct Scratch<'a> {
    ids: Vec<u32>,
    // Retained across the per-input replay of a sliced query.
    postings: BTreeMap<(Kind, u32), Option<GroupPosting<'a>>>,
}

struct GroupPosting<'a> {
    posting: Postings<'a>,
    ids: Range<u32>,
    cursors: Range<PostingCursor>,
}

impl<'a> GroupPosting<'a> {
    fn new(posting: Postings<'a>) -> Self {
        Self { posting, ids: 0..0, cursors: PostingCursor::default()..PostingCursor::default() }
    }

    /// Inputs are normally visited in order, so the cursor only moves
    /// forward. A gram can be used again in the same input, and going back
    /// to an earlier input starts again from the front of the list.
    fn slice(&mut self, ids: Range<u32>, touched: &mut Touched) -> Result<PostingRange<'a>> {
        if ids != self.ids {
            let mut start =
                if ids.start < self.ids.end { PostingCursor::default() } else { self.cursors.end };
            if ids.start != self.ids.end {
                start = self.posting.advance(start, ids.start, touched)?;
            }
            let end = self.posting.advance(start, ids.end, touched)?;
            self.ids = ids;
            self.cursors = start..end;
        }
        Ok(self.posting.between(&self.cursors))
    }
}

fn lookup_grams<'a>(
    segment: &'a Segment,
    grams: &[(Kind, u32)],
    deadline: Deadline,
    touched: &mut Touched,
) -> EvalResult<Option<Vec<(Kind, PostingRange<'a>)>>> {
    // A missing gram rules out the conjunction without reading any posting tags.
    let mut pending = Vec::new();
    for &(kind, gram) in grams {
        deadline.check()?;
        let Some(bytes) = segment.posting_bytes(kind, gram, touched)? else {
            return Ok(None);
        };
        pending.push((kind, bytes));
    }
    // Tags are parsed only once every entry resolved, so on a damaged segment a
    // corrupt tag before a missing gram gives an empty match, not `Corrupt`.
    // `verify` still finds it; valid segments give the same result either way.
    if pending.len() > 1 && reader::recent_disk_reads() {
        for &(_, bytes) in &pending {
            deadline.check()?;
            reader::prefetch(&bytes[..bytes.len().min(1)]);
        }
    }
    let mut lists = Vec::with_capacity(pending.len());
    for (kind, bytes) in pending {
        deadline.check()?;
        lists.push((kind, segment.parse_list(kind, bytes, touched)?.whole()));
    }
    Ok(Some(lists))
}

/// The ids in the lists of all of `grams`. Asked for files on a chunked
/// segment, each list of units is taken to their files first: the grams of
/// a file need not share a unit. Asked for units, `grams` has no g3 gram.
///
/// Taking units to files costs a lookup per unit. A list of units much
/// longer than the files still in hand is left out: it would take few of
/// them away, and leaving a list out only keeps more files.
fn eval_grams<'a>(
    view: View<'a>,
    grams: &[(Kind, u32)],
    units: bool,
    deadline: Deadline,
    scratch: &mut Scratch<'a>,
    touched: &mut Touched,
) -> EvalResult<MatchSet> {
    let segment = view.segment;
    if view.group.is_some() {
        let postings = &mut scratch.postings;
        return eval_input_grams(
            view,
            grams.iter().copied(),
            |kind, gram, ids, touched| {
                let posting = match postings.entry((kind, gram)) {
                    Entry::Occupied(entry) => entry.into_mut(),
                    Entry::Vacant(entry) => entry.insert(
                        segment
                            .posting_bytes(kind, gram, touched)?
                            .map(|bytes| {
                                segment.parse_list(kind, bytes, touched).map(GroupPosting::new)
                            })
                            .transpose()?,
                    ),
                };
                Ok(posting.as_mut().map(|posting| posting.slice(ids, touched)).transpose()?)
            },
            units,
            deadline,
            &mut scratch.ids,
            touched,
        );
    }
    let Some(mut lists) = lookup_grams(segment, grams, deadline, touched)? else {
        return Ok(MatchSet::Empty);
    };
    let groups = segment.unit_group_bytes();
    // With one list, or fewer than 128 units in every list, there is nothing
    // to skip once at least one candidate file is in hand.
    if !units
        && !groups.is_empty()
        && lists.len() > 1
        && lists.iter().any(|(kind, list)| kind.lists_units() && skip_unit_list(list.count(), 1))
    {
        return eval_grouped_grams(segment, lists, deadline, &mut scratch.ids, touched);
    }
    intersect_postings(view, &mut lists, units, deadline, &mut scratch.ids, touched)
}

fn eval_input_grams<'a, T>(
    view: View<'_>,
    grams: impl IntoIterator<Item = (Kind, T)>,
    mut lookup: impl FnMut(Kind, T, Range<u32>, &mut Touched) -> EvalResult<Option<PostingRange<'a>>>,
    units: bool,
    deadline: Deadline,
    scratch: &mut Vec<u32>,
    touched: &mut Touched,
) -> EvalResult<MatchSet> {
    let group = view.group.expect("original input");
    let mut lists = Vec::new();
    for (kind, gram) in grams {
        deadline.check()?;
        // A missing local gram stops the conjunction even before an out-of-slice lookup.
        let Some(list) = lookup(kind, gram, group.ids(kind), touched)? else {
            return Ok(MatchSet::Empty);
        };
        if list.count() == 0 {
            return Ok(MatchSet::Empty);
        }
        lists.push((kind, list));
    }
    intersect_postings(view, &mut lists, units, deadline, scratch, touched)
}

fn intersect_postings(
    view: View<'_>,
    lists: &mut [(Kind, PostingRange<'_>)],
    units: bool,
    deadline: Deadline,
    scratch: &mut Vec<u32>,
    touched: &mut Touched,
) -> EvalResult<MatchSet> {
    let chunked = view.segment.units().is_some();
    lists.sort_unstable_by_key(|(_, list)| list.count());
    let mut acc: Option<Vec<u32>> = None;
    for (kind, list) in lists.iter() {
        if acc.as_ref().is_some_and(Vec::is_empty) {
            return Ok(MatchSet::Empty);
        }
        deadline.check()?;
        let of_units = chunked && !units && kind.lists_units();
        if of_units && acc.as_ref().is_some_and(|acc| skip_unit_list(list.count(), acc.len())) {
            continue;
        }
        if !chunked && acc.as_mut().is_some_and(|acc| list.retain_in(acc, touched)) {
            continue;
        }
        list.decode(scratch, touched)?;
        if of_units {
            match files_of_units(view.segment, scratch, view.files(), deadline, touched)? {
                MatchSet::Ids(files) => *scratch = files,
                _ => scratch.clear(),
            }
        }
        match &mut acc {
            None => acc = Some(std::mem::take(scratch)),
            Some(acc) => intersect_in_place(acc, scratch),
        }
    }
    Ok(acc.map_or(MatchSet::All, MatchSet::from_vec))
}

fn skip_unit_list(units: usize, candidates: usize) -> bool {
    units / UNITS_PER_FILE > candidates
}

/// Apply the posting-list shortcut with the counts each input had before
/// compaction. Find each input's ranges before deciding which lists to decode.
fn eval_grouped_grams(
    segment: &Segment,
    lists: Vec<(Kind, PostingRange<'_>)>,
    deadline: Deadline,
    scratch: &mut Vec<u32>,
    touched: &mut Touched,
) -> EvalResult<MatchSet> {
    let mut postings: Vec<_> =
        lists.into_iter().map(|(kind, list)| (kind, GroupPosting::new(list.posting))).collect();
    touched.add(segment.unit_group_bytes());
    let mut found = Vec::new();
    for group in groups(segment) {
        deadline.check()?;
        let view = View { segment, group: Some(group) };
        if let MatchSet::Ids(ids) = eval_input_grams(
            view,
            postings.iter_mut().map(|(kind, posting)| (*kind, posting)),
            |_, posting, ids, touched| Ok(Some(posting.slice(ids, touched)?)),
            false,
            deadline,
            scratch,
            touched,
        )? {
            found.extend(ids);
        }
    }
    Ok(MatchSet::from_vec(found))
}

/// True when `size` is in some range of every entry of `sizes`.
fn size_ok(sizes: &[Ranges], size: u64) -> bool {
    sizes.iter().all(|ranges| ranges.iter().any(|&(lo, hi)| (lo..=hi).contains(&size)))
}

fn eval_filesize(
    view: View<'_>,
    sizes: &[Ranges],
    deadline: Deadline,
    touched: &mut Touched,
) -> EvalResult<MatchSet> {
    let mut ids = Vec::new();
    for id in view.files() {
        if id & 4095 == 0 {
            deadline.check()?;
        }
        let size = view.segment.size_counted(id, touched)?;
        if size_ok(sizes, size) {
            ids.push(id);
        }
    }
    Ok(MatchSet::from_vec(ids))
}

#[allow(clippy::too_many_arguments)]
fn eval_and<'a>(
    view: View<'a>,
    grams: &[(Kind, u32)],
    children: &[Plan],
    sizes: &[Ranges],
    units: bool,
    deadline: Deadline,
    scratch: &mut Scratch<'a>,
    touched: &mut Touched,
) -> EvalResult<MatchSet> {
    let mut acc: Option<Vec<u32>> = if grams.is_empty() {
        None
    } else {
        match eval_grams(view, grams, units, deadline, scratch, touched)? {
            MatchSet::Empty => return Ok(MatchSet::Empty),
            MatchSet::All => None,
            MatchSet::Ids(ids) => Some(ids),
        }
    };

    for child in children {
        if acc.as_ref().is_some_and(Vec::is_empty) {
            return Ok(MatchSet::Empty);
        }
        match eval_plan(view, child, units, deadline, scratch, touched)? {
            MatchSet::Empty => return Ok(MatchSet::Empty),
            MatchSet::All => {}
            MatchSet::Ids(ids) => match &mut acc {
                None => acc = Some(ids),
                Some(cur) => {
                    if cur.len() > ids.len() {
                        let mut next = ids;
                        intersect_in_place(&mut next, cur);
                        *cur = next;
                    } else {
                        intersect_in_place(cur, &ids);
                    }
                }
            },
        }
    }

    if sizes.is_empty() {
        return Ok(acc.map_or(MatchSet::All, MatchSet::from_vec));
    }
    match acc {
        None => eval_filesize(view, sizes, deadline, touched),
        Some(mut ids) => {
            let mut write = 0;
            for read in 0..ids.len() {
                if read & 4095 == 0 {
                    deadline.check()?;
                }
                let id = ids[read];
                let size = view.segment.size_counted(id, touched)?;
                if size_ok(sizes, size) {
                    ids[write] = id;
                    write += 1;
                }
            }
            ids.truncate(write);
            Ok(MatchSet::from_vec(ids))
        }
    }
}

fn eval_or<'a>(
    view: View<'a>,
    children: &[Plan],
    units: bool,
    deadline: Deadline,
    scratch: &mut Scratch<'a>,
    touched: &mut Touched,
) -> EvalResult<MatchSet> {
    let mut lists = Vec::new();
    for child in children {
        match eval_plan(view, child, units, deadline, scratch, touched)? {
            MatchSet::All => return Ok(MatchSet::All),
            MatchSet::Empty => {}
            MatchSet::Ids(ids) => lists.push(ids),
        }
    }
    Ok(MatchSet::from_vec(union_lists(lists, deadline)?))
}

/// Files in at least `min` of `children`. `compile_min` has already folded
/// the degenerate cases; this only counts.
fn eval_min<'a>(
    view: View<'a>,
    min: usize,
    children: &[Plan],
    deadline: Deadline,
    scratch: &mut Scratch<'a>,
    touched: &mut Touched,
) -> EvalResult<MatchSet> {
    let mut needed = min;
    let mut lists = Vec::new();
    for (i, child) in children.iter().enumerate() {
        if needed > lists.len() + (children.len() - i) {
            return Ok(MatchSet::Empty);
        }
        match eval_plan(view, child, false, deadline, scratch, touched)? {
            MatchSet::All => {
                needed -= 1;
                if needed == 0 {
                    return Ok(MatchSet::All);
                }
            }
            MatchSet::Empty => {}
            MatchSet::Ids(ids) => lists.push(ids),
        }
    }
    if needed > lists.len() {
        return Ok(MatchSet::Empty);
    }
    let mut all: Vec<u32> = lists.into_iter().flatten().collect();
    deadline.check()?;
    all.sort_unstable();
    deadline.check()?;
    let mut write = 0;
    let mut i = 0;
    while i < all.len() {
        let id = all[i];
        let mut end = i + 1;
        while end < all.len() && all[end] == id {
            end += 1;
        }
        if end - i >= needed {
            all[write] = id;
            write += 1;
        }
        i = end;
    }
    all.truncate(write);
    Ok(MatchSet::from_vec(all))
}

fn intersect_in_place(a: &mut Vec<u32>, b: &[u32]) {
    if a.is_empty() || b.is_empty() {
        a.clear();
        return;
    }
    if a.len().saturating_mul(16) < b.len() {
        let (mut lo, mut write) = (0, 0);
        for read in 0..a.len() {
            let x = a[read];
            match b[lo..].binary_search(&x) {
                Ok(pos) => {
                    a[write] = x;
                    write += 1;
                    lo += pos + 1;
                }
                Err(pos) => lo += pos,
            }
            if lo >= b.len() {
                break;
            }
        }
        a.truncate(write);
        return;
    }
    let (mut i, mut j, mut write) = (0, 0, 0);
    while i < a.len() && j < b.len() {
        match a[i].cmp(&b[j]) {
            Ordering::Less => i += 1,
            Ordering::Greater => j += 1,
            Ordering::Equal => {
                a[write] = a[i];
                write += 1;
                i += 1;
                j += 1;
            }
        }
    }
    a.truncate(write);
}

fn union_lists(mut lists: Vec<Vec<u32>>, deadline: Deadline) -> EvalResult<Vec<u32>> {
    match lists.len() {
        0 => Ok(Vec::new()),
        1 => Ok(lists.pop().unwrap()),
        2 => {
            let b = lists.pop().unwrap();
            let a = lists.pop().unwrap();
            let mut out = Vec::with_capacity(a.len() + b.len());
            let (mut i, mut j) = (0, 0);
            while i < a.len() && j < b.len() {
                match a[i].cmp(&b[j]) {
                    Ordering::Less => {
                        out.push(a[i]);
                        i += 1;
                    }
                    Ordering::Greater => {
                        out.push(b[j]);
                        j += 1;
                    }
                    Ordering::Equal => {
                        out.push(a[i]);
                        i += 1;
                        j += 1;
                    }
                }
            }
            out.extend_from_slice(&a[i..]);
            out.extend_from_slice(&b[j..]);
            Ok(out)
        }
        _ => {
            let total: usize = lists.iter().map(Vec::len).sum();
            let mut all = Vec::with_capacity(total);
            for list in lists {
                all.extend(list);
            }
            deadline.check()?;
            all.sort_unstable();
            all.dedup();
            deadline.check()?;
            Ok(all)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Builder, CAP_ALL};
    use std::time::Duration;

    #[test]
    fn overlapped_select_matches_serial_and_honours_the_deadline() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = 0x2545_f491_4f6c_dd1d_u64;
        let mut paths = Vec::new();
        for segment in 0..5u64 {
            let mut builder = Builder::new(CAP_ALL, None);
            for file in 0..40u64 {
                let data: Vec<u8> = (0..60 + file * 3)
                    .map(|_| {
                        state ^= state << 13;
                        state ^= state >> 7;
                        state ^= state << 17;
                        b"abcdefg"[state as usize % 7]
                    })
                    .collect();
                builder.add(segment * 1000 + file % 30, &data).unwrap();
            }
            let path = dir.path().join(segment.to_string());
            builder.finish(&path).unwrap();
            paths.push(path);
        }
        let opened: Vec<_> = paths.iter().map(|path| Segment::open(path).unwrap()).collect();
        let segments: Vec<_> = opened.iter().collect();
        let far = Some(Instant::now() + Duration::from_secs(3600));
        for json in [
            r#"{"lit":"61626364"}"#,
            r#"{"and":[{"lit":"6162"},{"lit":"676665"}]}"#,
            r#"{"or":[{"lit":"6767676767"},{"size":[[100,150]]}]}"#,
            r#"{"min":2,"of":[{"lit":"616161"},{"lit":"626262"},{"lit":"636363"}]}"#,
            r#"{"lit":"7a7a7a7a"}"#,
        ] {
            let query = Query::from_json(json).unwrap();
            for deadline in [None, far] {
                let serial = select_ids_with(&segments, &query, deadline, false).unwrap();
                let overlapped = select_ids_with(&segments, &query, deadline, true).unwrap();
                assert!(serial.complete && overlapped.complete, "{json}");
                assert_eq!(serial, overlapped, "{json}");
            }
            let expired = select_ids_with(&segments, &query, Some(Instant::now()), true).unwrap();
            assert!(!expired.complete, "{json}");
        }
    }
}
