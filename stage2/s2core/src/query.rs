//! Stage-2 query IR, planner and evaluator.
//!
//! Queries are trees of `And`, `Or`, `MinOf`, `Literal`, `Filesize` and `All`.
//! Literals follow the segment gram rules:
//!
//! * byte literals of 4+ bytes become the conjunction of their `g4` 4-grams;
//! * wide literals use `w4` on printable-ASCII UTF-16LE windows and fall back
//!   to `g4` on raw bytes for any other wide window (and for 2-3 byte wide
//!   literals);
//! * `g3` is used only for literals shorter than 4 bytes (3 raw bytes);
//! * any literal or node that yields no usable constraint widens to all files.

use crate::{Error, Kind, Postings, Result, Segment, CAP_G3, CAP_G4, CAP_SIZE, CAP_W4};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::cmp::Ordering;
use std::time::Instant;

/// Comparison operator for `filesize` leaves.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SizeOp {
    Lt,
    Le,
    Gt,
    Ge,
    Eq,
}

impl SizeOp {
    /// Returns true when `size` satisfies `size <op> bound`.
    pub fn accepts(self, size: u64, bound: u64) -> bool {
        match self {
            Self::Lt => size < bound,
            Self::Le => size <= bound,
            Self::Gt => size > bound,
            Self::Ge => size >= bound,
            Self::Eq => size == bound,
        }
    }
}

mod hex_bytes {
    use super::*;

    pub fn serialize<S: Serializer>(bytes: &[u8], s: S) -> std::result::Result<S::Ok, S::Error> {
        let mut out = String::with_capacity(bytes.len() * 2);
        for &b in bytes {
            use std::fmt::Write;
            let _ = write!(out, "{b:02x}");
        }
        s.serialize_str(&out)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> std::result::Result<Vec<u8>, D::Error> {
        let s = String::deserialize(d)?;
        if !s.len().is_multiple_of(2) {
            return Err(serde::de::Error::custom("hex literal must have even length"));
        }
        let mut out = Vec::with_capacity(s.len() / 2);
        for chunk in s.as_bytes().chunks_exact(2) {
            let hi = nibble(chunk[0]).ok_or_else(|| serde::de::Error::custom("invalid hex"))?;
            let lo = nibble(chunk[1]).ok_or_else(|| serde::de::Error::custom("invalid hex"))?;
            out.push((hi << 4) | lo);
        }
        Ok(out)
    }

    fn nibble(b: u8) -> Option<u8> {
        match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            b'A'..=b'F' => Some(b - b'A' + 10),
            _ => None,
        }
    }
}

/// Translator IR for stage-2 candidate selection.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Query {
    All,
    Literal {
        #[serde(with = "hex_bytes")]
        bytes: Vec<u8>,
        #[serde(default)]
        wide: bool,
    },
    And {
        args: Vec<Query>,
    },
    Or {
        args: Vec<Query>,
    },
    MinOf {
        min: usize,
        args: Vec<Query>,
    },
    Filesize {
        cmp: SizeOp,
        value: u64,
    },
}

impl Query {
    pub fn from_json(json: &str) -> Result<Self> {
        serde_json::from_str(json).map_err(|err| Error::Query(err.to_string()))
    }

    pub fn to_json(&self) -> Result<String> {
        serde_json::to_string(self).map_err(|err| Error::Query(err.to_string()))
    }

    pub fn literal(bytes: impl Into<Vec<u8>>) -> Self {
        Self::Literal { bytes: bytes.into(), wide: false }
    }

    pub fn wide(bytes: impl Into<Vec<u8>>) -> Self {
        Self::Literal { bytes: bytes.into(), wide: true }
    }

    pub fn and(args: impl Into<Vec<Query>>) -> Self {
        Self::And { args: args.into() }
    }

    pub fn or(args: impl Into<Vec<Query>>) -> Self {
        Self::Or { args: args.into() }
    }

    pub fn min_of(min: usize, args: impl Into<Vec<Query>>) -> Self {
        Self::MinOf { min, args: args.into() }
    }

    pub fn filesize(cmp: SizeOp, value: u64) -> Self {
        Self::Filesize { cmp, value }
    }
}

/// Result of querying one or more segments.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SelectResult {
    /// Sorted, distinct candidate catalog file ids.
    pub ids: Vec<u64>,
    /// False if the deadline ran out before all segments finished.
    pub complete: bool,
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
    let deadline = Deadline(deadline);
    let mut ids = Vec::new();
    for segment in segments {
        match select_segment(segment, query, deadline, &mut ids) {
            Ok(()) => {}
            Err(EvalError::TimedOut) => {
                ids.sort_unstable();
                ids.dedup();
                return Ok(SelectResult { ids, complete: false });
            }
            Err(EvalError::Segment(err)) => return Err(err),
        }
    }
    ids.sort_unstable();
    ids.dedup();
    Ok(SelectResult { ids, complete: true })
}

fn push_catalog_ids(
    segment: &Segment,
    ids: impl ExactSizeIterator<Item = u32>,
    deadline: Deadline,
    out: &mut Vec<u64>,
) -> EvalResult<()> {
    out.reserve(ids.len());
    for (i, id) in ids.enumerate() {
        if i & 4095 == 0 {
            deadline.check()?;
        }
        out.push(segment.file_id(id)?.0);
    }
    Ok(())
}

fn select_segment(
    segment: &Segment,
    query: &Query,
    deadline: Deadline,
    out: &mut Vec<u64>,
) -> EvalResult<()> {
    deadline.check()?;
    if segment.file_count() == 0 {
        return Ok(());
    }
    let plan = compile(query, segment.capabilities());
    let mut scratch = Vec::new();
    match eval_plan(segment, &plan, deadline, &mut scratch)? {
        MatchSet::Empty => Ok(()),
        MatchSet::All => push_catalog_ids(segment, 0..segment.file_count(), deadline, out),
        MatchSet::Ids(local) => push_catalog_ids(segment, local.into_iter(), deadline, out),
    }
}

#[derive(Clone, Debug)]
enum Plan {
    All,
    Empty,
    Grams(Vec<(Kind, u32)>),
    Filesize(SizeOp, u64),
    And { grams: Vec<(Kind, u32)>, children: Vec<Plan>, sizes: Vec<(SizeOp, u64)> },
    Or(Vec<Plan>),
    MinOf { min: usize, args: Vec<Plan> },
}

fn push_raw_g4(raw: &[u8], out: &mut Vec<(Kind, u32)>) {
    out.extend(raw.windows(4).map(|w| (Kind::G4, u32::from_be_bytes(w.try_into().unwrap()))));
}

fn literal_grams(bytes: &[u8], wide: bool, caps: u32) -> Vec<(Kind, u32)> {
    let mut grams = Vec::new();
    if !wide {
        match bytes.len() {
            0..=2 => {}
            3 => {
                if caps & CAP_G3 != 0 {
                    grams.push((Kind::G3, u32::from_be_bytes([0, bytes[0], bytes[1], bytes[2]])));
                }
            }
            _ => {
                if caps & CAP_G4 != 0 {
                    push_raw_g4(bytes, &mut grams);
                }
            }
        }
    } else if bytes.len() >= 2 {
        let raw: Vec<u8> = bytes.iter().flat_map(|&b| [b, 0]).collect();
        if bytes.len() < 4 {
            if caps & CAP_G4 != 0 {
                push_raw_g4(&raw, &mut grams);
            }
        } else {
            let slots = raw.len() - 3;
            let mut covered = vec![false; slots];
            let mut needed = vec![false; slots];
            for (i, win) in bytes.windows(4).enumerate() {
                if caps & CAP_W4 != 0 && win.iter().all(|&c| (0x20..=0x7e).contains(&c)) {
                    grams.push((Kind::W4, u32::from_be_bytes(win.try_into().unwrap())));
                    covered[2 * i..=2 * i + 4].fill(true);
                } else {
                    needed[2 * i..=2 * i + 4].fill(true);
                }
            }
            if caps & CAP_G4 != 0 {
                for (j, w) in raw.windows(4).enumerate() {
                    if needed[j] && !covered[j] {
                        grams.push((Kind::G4, u32::from_be_bytes(w.try_into().unwrap())));
                    }
                }
            }
        }
    }
    grams.sort_unstable();
    grams.dedup();
    grams
}

fn compile(query: &Query, caps: u32) -> Plan {
    match query {
        Query::All => Plan::All,
        Query::Literal { bytes, wide } => {
            let grams = literal_grams(bytes, *wide, caps);
            if grams.is_empty() {
                Plan::All
            } else {
                Plan::Grams(grams)
            }
        }
        Query::Filesize { cmp, value } => {
            if caps & CAP_SIZE == 0 {
                return Plan::All;
            }
            match (*cmp, *value) {
                (SizeOp::Ge, 0) => Plan::All,
                (SizeOp::Lt, 0) => Plan::Empty,
                _ => Plan::Filesize(*cmp, *value),
            }
        }
        Query::And { args } => compile_and(args.iter().map(|q| compile(q, caps))),
        Query::Or { args } => {
            if args.is_empty() {
                return Plan::All;
            }
            compile_or(args.iter().map(|q| compile(q, caps)))
        }
        Query::MinOf { min, args } => {
            if *min == 0 || args.is_empty() {
                return Plan::All;
            }
            let mut needed = *min;
            let mut kept = Vec::with_capacity(args.len());
            for child in args {
                match compile(child, caps) {
                    Plan::All => {
                        needed = needed.saturating_sub(1);
                        if needed == 0 {
                            return Plan::All;
                        }
                    }
                    Plan::Empty => {}
                    other => kept.push(other),
                }
            }
            if needed > kept.len() {
                Plan::Empty
            } else if needed == kept.len() {
                compile_and(kept)
            } else if needed == 1 {
                compile_or(kept)
            } else {
                Plan::MinOf { min: needed, args: kept }
            }
        }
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
            Plan::Filesize(op, v) => sizes.push((op, v)),
            Plan::And { grams: g, children: c, sizes: s } => {
                grams.extend(g);
                sizes.extend(s);
                stack.extend(c.into_iter().rev());
            }
            other @ (Plan::Or(_) | Plan::MinOf { .. }) => children.push(other),
        }
    }
    grams.sort_unstable();
    grams.dedup();
    sizes.sort_unstable_by_key(|&(op, v)| (op as u8, v));
    sizes.dedup();
    if grams.is_empty() && children.is_empty() && sizes.is_empty() {
        Plan::All
    } else if children.is_empty() && sizes.is_empty() {
        Plan::Grams(grams)
    } else if grams.is_empty() && children.is_empty() && sizes.len() == 1 {
        Plan::Filesize(sizes[0].0, sizes[0].1)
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

fn eval_plan(
    segment: &Segment,
    plan: &Plan,
    deadline: Deadline,
    scratch: &mut Vec<u32>,
) -> EvalResult<MatchSet> {
    deadline.check()?;
    match plan {
        Plan::All => Ok(MatchSet::All),
        Plan::Empty => Ok(MatchSet::Empty),
        Plan::Grams(grams) => eval_grams(segment, grams, deadline, scratch),
        Plan::Filesize(op, value) => eval_filesize(segment, &[(*op, *value)], deadline),
        Plan::And { grams, children, sizes } => {
            eval_and(segment, grams, children, sizes, deadline, scratch)
        }
        Plan::Or(children) => eval_or(segment, children, deadline, scratch),
        Plan::MinOf { min, args } => eval_min_of(segment, *min, args, deadline, scratch),
    }
}

fn lookup_grams<'a>(
    segment: &'a Segment,
    grams: &[(Kind, u32)],
    deadline: Deadline,
) -> EvalResult<Option<Vec<Postings<'a>>>> {
    let mut lists = Vec::with_capacity(grams.len());
    for &(kind, gram) in grams {
        deadline.check()?;
        let Some(list) = segment.postings(kind, gram)? else {
            return Ok(None);
        };
        lists.push(list);
    }
    lists.sort_unstable_by_key(Postings::count);
    Ok(Some(lists))
}

fn eval_grams(
    segment: &Segment,
    grams: &[(Kind, u32)],
    deadline: Deadline,
    scratch: &mut Vec<u32>,
) -> EvalResult<MatchSet> {
    let Some(lists) = lookup_grams(segment, grams, deadline)? else {
        return Ok(MatchSet::Empty);
    };
    let mut iter = lists.into_iter();
    let Some(first) = iter.next() else {
        return Ok(MatchSet::All);
    };
    deadline.check()?;
    let mut acc = Vec::new();
    first.decode(&mut acc)?;
    for list in iter {
        if acc.is_empty() {
            return Ok(MatchSet::Empty);
        }
        deadline.check()?;
        list.decode(scratch)?;
        intersect_in_place(&mut acc, scratch);
    }
    Ok(MatchSet::from_vec(acc))
}

fn eval_filesize(
    segment: &Segment,
    sizes: &[(SizeOp, u64)],
    deadline: Deadline,
) -> EvalResult<MatchSet> {
    let mut ids = Vec::new();
    for id in 0..segment.file_count() {
        if id & 4095 == 0 {
            deadline.check()?;
        }
        let size = segment.size(id)?;
        if sizes.iter().all(|&(op, bound)| op.accepts(size, bound)) {
            ids.push(id);
        }
    }
    Ok(MatchSet::from_vec(ids))
}

fn eval_and(
    segment: &Segment,
    grams: &[(Kind, u32)],
    children: &[Plan],
    sizes: &[(SizeOp, u64)],
    deadline: Deadline,
    scratch: &mut Vec<u32>,
) -> EvalResult<MatchSet> {
    let mut acc: Option<Vec<u32>> = if grams.is_empty() {
        None
    } else {
        match eval_grams(segment, grams, deadline, scratch)? {
            MatchSet::Empty => return Ok(MatchSet::Empty),
            MatchSet::All => None,
            MatchSet::Ids(ids) => Some(ids),
        }
    };

    for child in children {
        if acc.as_ref().is_some_and(Vec::is_empty) {
            return Ok(MatchSet::Empty);
        }
        match eval_plan(segment, child, deadline, scratch)? {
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
        None => eval_filesize(segment, sizes, deadline),
        Some(mut ids) => {
            let mut write = 0;
            for read in 0..ids.len() {
                if read & 4095 == 0 {
                    deadline.check()?;
                }
                let id = ids[read];
                let size = segment.size(id)?;
                if sizes.iter().all(|&(op, bound)| op.accepts(size, bound)) {
                    ids[write] = id;
                    write += 1;
                }
            }
            ids.truncate(write);
            Ok(MatchSet::from_vec(ids))
        }
    }
}

fn eval_or(
    segment: &Segment,
    children: &[Plan],
    deadline: Deadline,
    scratch: &mut Vec<u32>,
) -> EvalResult<MatchSet> {
    let mut lists = Vec::new();
    for child in children {
        match eval_plan(segment, child, deadline, scratch)? {
            MatchSet::All => return Ok(MatchSet::All),
            MatchSet::Empty => {}
            MatchSet::Ids(ids) => lists.push(ids),
        }
    }
    Ok(MatchSet::from_vec(union_lists(lists, deadline)?))
}

fn eval_min_of(
    segment: &Segment,
    min: usize,
    children: &[Plan],
    deadline: Deadline,
    scratch: &mut Vec<u32>,
) -> EvalResult<MatchSet> {
    let mut needed = min;
    let mut remaining = children.len();
    let mut lists = Vec::new();
    for child in children {
        if needed > remaining + lists.len() {
            return Ok(MatchSet::Empty);
        }
        match eval_plan(segment, child, deadline, scratch)? {
            MatchSet::All => {
                needed -= 1;
                remaining -= 1;
                if needed == 0 {
                    return Ok(MatchSet::All);
                }
            }
            MatchSet::Empty => {
                remaining -= 1;
            }
            MatchSet::Ids(ids) => {
                remaining -= 1;
                lists.push(ids);
            }
        }
    }
    if needed > lists.len() {
        return Ok(MatchSet::Empty);
    }
    if needed == lists.len() {
        lists.sort_unstable_by_key(Vec::len);
        let mut iter = lists.into_iter();
        let mut acc = iter.next().unwrap();
        for other in iter {
            if acc.is_empty() {
                return Ok(MatchSet::Empty);
            }
            deadline.check()?;
            intersect_in_place(&mut acc, &other);
        }
        return Ok(MatchSet::from_vec(acc));
    }
    if needed == 1 {
        return Ok(MatchSet::from_vec(union_lists(lists, deadline)?));
    }
    let total: usize = lists.iter().map(Vec::len).sum();
    let mut all = Vec::with_capacity(total);
    for list in lists {
        all.extend(list);
    }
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
