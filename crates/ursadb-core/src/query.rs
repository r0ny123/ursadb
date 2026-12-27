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
//! Each four bytes of a literal are looked up in the one row they belong in,
//! which often tells whether the next four are there as well. The shortest row
//! comes first, and the files it leaves are what the next one is asked about.
//! A 3-byte literal takes a whole row, or a part of 256 rows that are
//! neighbours; a shorter one matches every file. Packed files are only asked
//! for what they store of a literal, and must have all of its three-byte values
//! in one tile, 256 bytes of it at a time.
//!
//! The rows of a chunked segment hold units, not files (see
//! [`crate::units`]). A literal that fits in the segment's window lies whole
//! in a unit, so its values are looked for in the same unit; a longer one is
//! asked for in stretches that do. Outside `near`, every literal is taken to
//! the files of its units before anything is combined, so a node means what
//! it does on any other segment. A `near` whose span is at most the
//! window is evaluated on units as a whole, and its result is the files
//! of the units that satisfy it: N bytes that lie in a file lie whole in one
//! of its units. A longer span makes the `near` its node, as does a segment
//! that is not chunked.

use crate::cold;
use crate::layout::*;
use crate::reader::{Touched, Wanted};
use crate::set::Set;
use crate::{Error, Result, Segment};
use serde_json::Value;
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

    /// Adds all literals of the node.
    fn literals<'a>(&'a self, found: &mut Vec<&'a [u8]>) {
        match self {
            Self::Lit(literal) => found.push(literal),
            Self::And(args) | Self::Or(args) | Self::Min(_, args) => {
                args.iter().for_each(|arg| arg.literals(found));
            }
            Self::Near(inner, _) => inner.literals(found),
            Self::All | Self::Size(_) => {}
        }
    }

    /// The length of the longest literal in the node.
    fn longest_literal(&self) -> usize {
        let mut literals = Vec::new();
        self.literals(&mut literals);
        literals.iter().map(|literal| literal.len()).max().unwrap_or(0)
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
    /// The bytes of the distinct pages of the segment files the query read.
    /// That is what it reads from disk with a cold page cache, not counting
    /// read-ahead.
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
    let mut found = select_all(segments, query, deadline, false)?;
    found.ids.sort_unstable();
    found.ids.dedup();
    Ok(SelectResult {
        ids: found.ids,
        complete: found.complete,
        bytes_touched: found.bytes_touched,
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
    let found = select_all(segments, query, deadline, true)?;
    Ok((found.count, found.complete))
}

struct Matches {
    ids: Vec<u64>,
    count: u64,
    bytes_touched: u64,
    complete: bool,
}

/// Walks up to four groups of segments at once if they are read from disk.
/// Each group stops at the deadline by itself, so a timed out result holds a
/// prefix of every group rather than of all segments.
fn select_all(
    segments: &[&Segment],
    query: &Query,
    deadline: Option<Instant>,
    count_only: bool,
) -> Result<Matches> {
    let overlap = cfg!(target_os = "linux") && cold::recent_disk_reads();
    let faulted = AtomicBool::new(false);
    let evaluate = |group: &[&Segment]| {
        let (result, group_faulted) =
            cold::observe_reads(|| select_group(group, query, Deadline(deadline), count_only));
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
                found.bytes_touched += more.bytes_touched;
                found.complete &= more.complete;
            }
            Ok(found)
        })
    } else {
        evaluate(segments)
    };
    cold::note_query(faulted.into_inner());
    result
}

fn select_group(
    segments: &[&Segment],
    query: &Query,
    deadline: Deadline,
    count_only: bool,
) -> Result<Matches> {
    let mut found = Matches { ids: Vec::new(), count: 0, bytes_touched: 0, complete: true };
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

/// A query made ready for one segment.
enum Plan<'a> {
    All,
    /// Of three bytes and more, with what to look up for more than three.
    Literal(&'a [u8], Vec<Probe>),
    Size(&'a Ranges),
    /// At least this many of the plans; one for `or`, all for `and`.
    AtLeast(usize, Vec<Costed<'a>>),
    /// The files of the units that match the plan.
    Units(Box<Plan<'a>>),
}

/// A plan, and the [`cost`] of finding that nothing matches it.
type Costed<'a> = (u64, Plan<'a>);

/// Entries of one row that a literal needs.
struct Probe {
    /// The row's number.
    number: u32,
    wanted: Wanted,
    cost: u64,
}

impl Probe {
    /// Whether what is known is behind a byte that is not, in so long a row
    /// that this takes a read in every one of up to 256 places.
    fn is_scattered(&self) -> bool {
        self.wanted.byte(0).is_none() && self.cost >= cost(1 << 20, self.wanted)
    }
}

/// How much there is of a row with so many entries for what is wanted: a known
/// byte leaves about one in 16.
fn cost(entries: u64, wanted: Wanted) -> u64 {
    let known = (0..2).filter(|&nth| wanted.byte(nth).is_some()).count();
    entries << (8 - 4 * known)
}

/// The rows that tell whether a literal of three bytes and more is there, and
/// the entries to look for in each. A file with the literal has them all, or
/// for three bytes at least one.
fn look_ups(literal: &[u8]) -> Vec<(u32, Wanted)> {
    let of = |row: [u8; 3], first, second| {
        let number = row_of(row);
        (number, Wanted::new([first, second, Some(number as u8 % 64)]))
    };
    if let &[x, y, z] = literal {
        if Sides::of([x, y, z]).count() > 0 {
            return vec![of([x, y, z], None, None)];
        }
        // Then `z` is lower than `y`, and wherever it is in the middle of a
        // row behind `y`, that row has the byte before.
        return (0..=255).map(|after| of([y, z, after], Some(x), None)).collect();
    }
    let look_up = |at: usize| {
        let row = |at: usize| literal[at..].first_chunk().copied().unwrap();
        let at = if Sides::of(row(at)).after { at } else { at + 1 };
        let sides = Sides::of(row(at));
        let before = at.checked_sub(1).filter(|_| sides.before).map(|at| literal[at]);
        let after = literal.get(at + 3).copied().filter(|_| sides.after);
        match sides.before {
            true => of(row(at), before, after),
            false => of(row(at), after, None),
        }
    };
    (0..literal.len() - 3).map(look_up).collect()
}

/// A size takes a look at every file that is left, so it goes last.
const LAST: u64 = u64::MAX;

fn select_segment(
    segment: &Segment,
    query: &Query,
    deadline: Deadline,
    found: &mut Matches,
    count_only: bool,
) -> EvalResult<()> {
    deadline.check()?;
    let cold = cold::recent_disk_reads();
    if cold {
        let mut literals = Vec::new();
        query.literals(&mut literals);
        let long = literals.iter().filter(|literal| literal.len() >= 3);
        let numbers: Vec<_> = long.flat_map(|literal| look_ups(literal)).map(|row| row.0).collect();
        segment.prefetch_directory(&numbers);
    }
    let mut touched = segment.touched();
    let mut packed = Set::none(segment.header.columns);
    for file in segment.tile_files(&mut touched)?.chunks_exact(4).map(le32) {
        if file >= segment.file_count() {
            return Err(Error::Corrupt("file of a tile").into());
        }
        packed.add(file);
    }
    let mut lookup = Lookup { segment, deadline, touched, packed, cold };
    let result = lookup.select(query, found, count_only);
    found.bytes_touched += lookup.touched.pages * PAGE_U64;
    result
}

/// Evaluates a query on one segment.
struct Lookup<'a> {
    segment: &'a Segment,
    deadline: Deadline,
    touched: Touched,
    packed: Set,
    cold: bool,
}

impl Lookup<'_> {
    fn select(&mut self, query: &Query, found: &mut Matches, count_only: bool) -> EvalResult<()> {
        let (_, plan) = self.plan(query, false)?;
        let files = self.evaluate(&plan, &Set::all(self.segment.file_count()))?;
        if count_only {
            found.count += files.len() as u64;
            return Ok(());
        }
        self.prefetch_numbers(Section::CatalogIds, &files);
        for (nth, file) in files.ids().enumerate() {
            if nth % 4096 == 0 {
                self.deadline.check()?;
            }
            found.ids.push(self.segment.catalog_id(file, &mut self.touched)?);
        }
        Ok(())
    }

    /// `in_units` within a `near` that is evaluated on units.
    fn plan<'q>(&mut self, query: &'q Query, in_units: bool) -> EvalResult<Costed<'q>> {
        let window = self.segment.units().map(|units| units.chunking.window as usize);
        Ok(match query {
            Query::All => (LAST, Plan::All),
            Query::Lit(bytes) if bytes.len() < 3 => (LAST, Plan::All),
            Query::Lit(bytes) => match window {
                Some(window) if !in_units => {
                    // No row and its entries tell of more than five bytes.
                    let last = bytes.len().saturating_sub(window);
                    let starts = (0..last).step_by(window - 4).chain([last]);
                    let stretch = |from: usize| -> EvalResult<_> {
                        let (cost, plan) =
                            self.literal_plan(&bytes[from..bytes.len().min(from + window)])?;
                        Ok((cost, Plan::Units(Box::new(plan))))
                    };
                    let plans = starts.map(stretch).collect::<EvalResult<Vec<_>>>()?;
                    at_least(plans.len(), plans)
                }
                _ => self.literal_plan(bytes)?,
            },
            Query::Size(ranges) => (if ranges.is_empty() { 0 } else { LAST }, Plan::Size(ranges)),
            Query::And(args) => at_least(args.len(), self.plans(args, in_units)?),
            Query::Or(args) => at_least(1, self.plans(args, in_units)?),
            Query::Min(min, args) => at_least(*min, self.plans(args, in_units)?),
            Query::Near(inner, span) => {
                // A literal is never shorter than the bytes it stands for.
                let span = (*span).max(inner.longest_literal() as u64);
                // A unit cannot tell the size of a file, say.
                let too_wide = window.is_none_or(|window| span > window as u64);
                if in_units || too_wide || !inner.is_local() {
                    return self.plan(inner, in_units);
                }
                match self.plan(inner, true)? {
                    (cost, Plan::All) => (cost, Plan::All),
                    (cost, plan) => (cost, Plan::Units(Box::new(plan))),
                }
            }
        })
    }

    fn plans<'q>(&mut self, args: &'q [Query], in_units: bool) -> EvalResult<Vec<Costed<'q>>> {
        args.iter().map(|arg| self.plan(arg, in_units)).collect()
    }

    fn literal_plan<'q>(&mut self, bytes: &'q [u8]) -> EvalResult<Costed<'q>> {
        self.deadline.check()?;
        let mut rows = look_ups(bytes);
        if bytes.len() == 3 && rows.len() > 1 && self.segment.header.row_bits == SMALL_ROW_BITS {
            // One of its rows stands for 64 of these.
            rows.retain(|row| row.0.is_multiple_of(64));
            rows.iter_mut().for_each(|row| row.1 = Wanted::new([Some(bytes[0]), None, None]));
        }
        let mut probes = Vec::with_capacity(rows.len());
        for (number, wanted) in rows {
            let size = self.segment.size_byte(number, &mut self.touched)?;
            probes.push(Probe { number, wanted, cost: cost(entries_about(size), wanted) });
        }
        if bytes.len() == 3 {
            // This says nothing yet about the packed files.
            let tiles = cost(PAGE_U64, Wanted::default());
            let cost = probes.iter().map(|probe| probe.cost).sum::<u64>() + tiles;
            return Ok((cost, Plan::Literal(bytes, probes)));
        }
        probes.sort_unstable_by_key(|probe| (probe.cost, probe.number, probe.wanted));
        probes.dedup_by_key(|probe| (probe.number, probe.wanted));
        // The other rows nearly always tell as much.
        if !probes.iter().all(Probe::is_scattered) {
            probes.retain(|probe| !probe.is_scattered());
        }
        Ok((probes[0].cost, Plan::Literal(bytes, probes)))
    }

    /// Which of `want` match the plan.
    fn evaluate(&mut self, plan: &Plan, want: &Set) -> EvalResult<Set> {
        self.deadline.check()?;
        match plan {
            Plan::All => Ok(want.clone()),
            Plan::Literal(bytes, probes) if bytes.len() == 3 => {
                self.three_bytes(bytes, probes, want)
            }
            Plan::Literal(bytes, probes) => self.literal(bytes, probes, want),
            Plan::Size(ranges) => {
                let mut found = want.clone();
                self.prefetch_numbers(Section::Sizes, want);
                for file in want.ids() {
                    let size = self.segment.size(file, &mut self.touched)?;
                    if !ranges.iter().any(|&(low, high)| (low..=high).contains(&size)) {
                        found.remove(file);
                    }
                }
                Ok(found)
            }
            Plan::AtLeast(1, plans) => {
                let (mut found, mut left) = (Set(vec![0; want.0.len()]), want.clone());
                for (_, plan) in plans {
                    let more = self.evaluate(plan, &left)?;
                    found.update(&more, |a, b| a | b);
                    left.update(&more, |a, b| a & !b);
                    if left.is_empty() {
                        break;
                    }
                }
                Ok(found)
            }
            Plan::AtLeast(min, plans) if *min == plans.len() => {
                let mut left = self.evaluate(&plans[0].1, want)?;
                for (_, plan) in &plans[1..] {
                    if left.is_empty() {
                        break;
                    }
                    left = self.evaluate(plan, &left)?;
                }
                Ok(left)
            }
            Plan::AtLeast(min, plans) => self.at_least(*min, plans, want),
            Plan::Units(plan) => {
                let units = self.evaluate(plan, &Set::all(self.segment.header.columns))?;
                let mut files = Set::none(self.segment.file_count());
                for (nth, unit) in units.ids().enumerate() {
                    if nth % 4096 == 0 {
                        self.deadline.check()?;
                    }
                    for file in self.segment.unit_files(unit, &mut self.touched)?.chunks_exact(4) {
                        let file = le32(file);
                        if file >= self.segment.file_count() {
                            return Err(Error::Corrupt("files of a unit").into());
                        }
                        files.add(file);
                    }
                }
                files.update(want, |a, b| a & b);
                Ok(files)
            }
        }
    }

    fn at_least(&mut self, min: usize, plans: &[Costed], want: &Set) -> EvalResult<Set> {
        let mut open = want.clone();
        // What at least 0, 1, 2 and so on of the plans up to now match.
        let mut reached = vec![want.clone()];
        for (nth, (_, plan)) in plans.iter().enumerate() {
            let more = self.evaluate(plan, &open)?;
            let to_come = plans.len() - nth - 1;
            // Less than this is too little even if all the plans to come match.
            let least = min.saturating_sub(to_come);
            if nth < min {
                reached.push(Set(vec![0; want.0.len()]));
            }
            for votes in (least.max(1)..reached.len()).rev() {
                let (fewer, votes) = reached.split_at_mut(votes);
                votes[0].add_both(&fewer[fewer.len() - 1], &more);
            }
            open.clone_from(&reached[least]);
            if nth + 1 >= min {
                open.update(&reached[min], |a, b| a & !b);
            }
            if open.is_empty() {
                break;
            }
        }
        Ok(reached.into_iter().nth(min).unwrap_or(Set(vec![0; want.0.len()])))
    }

    /// The columns with all values of a literal of more than three bytes.
    fn literal(&mut self, bytes: &[u8], probes: &[Probe], want: &Set) -> EvalResult<Set> {
        let mut left = want.clone();
        let mut found = Set(vec![0; want.0.len()]);
        let mut any_plain = true;
        for probe in probes {
            let common = is_common(bytes_of(probe.number));
            // Only packed files are left, which do not store this row.
            if !any_plain && !common {
                continue;
            }
            self.deadline.check()?;
            found.0.fill(0);
            self.look_up(probe, &left, &mut found)?;
            if !common {
                found.update(&self.packed, |a, b| a | b);
            }
            left.update(&found, |a, b| a & b);
            if left.is_empty() {
                return Ok(left);
            }
            any_plain = left.0.iter().zip(&self.packed.0).any(|(left, packed)| left & !packed != 0);
        }
        let packed = self.packed_among(&left);
        self.keep_in_tiles(bytes, packed, &mut left)?;
        Ok(left)
    }

    /// Adds the columns with the entries that a probe asks for, at least
    /// those in `want`.
    fn look_up(&mut self, probe: &Probe, want: &Set, found: &mut Set) -> Result<()> {
        let row = self.segment.row(probe.number, &mut self.touched)?;
        let value_len = self.segment.value_len(probe.number);
        let (wanted, among) = (probe.wanted, want.range());
        self.segment.columns(row, value_len, wanted, among, &mut self.touched, found)
    }

    fn three_bytes(&mut self, bytes: &[u8], probes: &[Probe], want: &Set) -> EvalResult<Set> {
        let mut found = Set(vec![0; want.0.len()]);
        for probe in probes.iter().filter(|probe| probe.cost > 0) {
            self.look_up(probe, want, &mut found)?;
        }
        found.update(want, |a, b| a & b);
        // The few rows a packed file has do not tell: its tiles do.
        let packed = self.packed_among(want);
        packed.iter().for_each(|&file| found.add(file));
        self.keep_in_tiles(bytes, packed, &mut found)?;
        Ok(found)
    }

    /// The packed files among these columns, which are files if there are any.
    fn packed_among(&self, want: &Set) -> Vec<u32> {
        if self.segment.header.tiles == 0 {
            return Vec::new();
        }
        let mut packed = self.packed.clone();
        packed.update(want, |a, b| a & b);
        packed.ids().collect()
    }

    /// Removes the `packed` files from `left` that have no tile with all
    /// three-byte values of some stretch of the literal.
    fn keep_in_tiles(
        &mut self,
        literal: &[u8],
        packed: Vec<u32>,
        left: &mut Set,
    ) -> EvalResult<()> {
        if packed.is_empty() {
            return Ok(());
        }
        let owners = self.segment.tile_files(&mut self.touched)?;
        let values: Vec<_> = literal.windows(3).collect();
        for stretch in values.chunks(OVERLAP - 2) {
            let mut tiles = Set::none(self.segment.header.tiles);
            for (tile, file) in owners.chunks_exact(4).map(le32).enumerate() {
                if self.packed.has(file) && left.has(file) {
                    tiles.add(tile as u32);
                }
            }
            for value in stretch {
                self.deadline.check()?;
                let number = row_of([value[0], value[1], value[2]]);
                let row = self.segment.tile_row(number, &mut self.touched)?;
                tiles.update_from(row, |a, b| a & b);
                if tiles.is_empty() {
                    break;
                }
            }
            packed.iter().for_each(|&file| left.remove(file));
            for tile in tiles.ids() {
                left.add(le32(&owners[4 * tile as usize..]));
            }
            if tiles.is_empty() {
                break;
            }
        }
        Ok(())
    }

    /// Asks for the numbers of these files if they are many.
    fn prefetch_numbers(&self, section: Section, files: &Set) {
        if self.cold && files.len() >= 32 {
            let (first, last) = (files.ids().next().unwrap(), files.ids().last().unwrap());
            let at = self.segment.header.section(section).offset + 8 * u64::from(first);
            self.segment.prefetch(at, 8 * u64::from(last - first + 1));
        }
    }
}

/// Joins plans, cheapest first. What matches everything counts as met.
fn at_least<'a>(min: usize, mut plans: Vec<Costed<'a>>) -> Costed<'a> {
    let before = plans.len();
    plans.retain(|(_, plan)| !matches!(plan, Plan::All));
    let min = min.saturating_sub(before - plans.len());
    if min == 0 {
        return (LAST, Plan::All);
    }
    plans.sort_by_key(|plan| plan.0);
    if plans.len() == 1 {
        return plans.pop().unwrap();
    }
    // Nothing matches once so many have failed that too few are left.
    (plans[plans.len() - min].0, Plan::AtLeast(min, plans))
}
