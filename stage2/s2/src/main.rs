//! `s2`: build, inspect and query stage-2 index segments.

use s2core::{select, Builder, Kind, Query, Segment, CAP_ALL, CAP_SIZE, SECTION_NAMES};
use serde::Deserialize;
use std::error::Error;
use std::fs::File;
use std::io::{self, BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

const USAGE: &str = "usage:
  s2 build SEGMENT MANIFEST          MANIFEST lines: CATALOG_ID<tab>PATH
  s2 info SEGMENT
  s2 verify SEGMENT
  s2 dump-postings SEGMENT g4|w4|g3 [GRAM_HEX]
  s2 select [--deadline-ms MS] IR_JSON SEGMENT...
  s2 dump-rules [--deadline-ms MS] RULES_JSONL SEGMENT...
  s2 bench [--warmup N] [--iters N] [--cold] [--deadline-ms MS] RULES_JSONL SEGMENT...";

type Result<T> = std::result::Result<T, Box<dyn Error>>;

#[derive(Deserialize)]
struct RuleEntry {
    rule: String,
    ir: Query,
}

fn build(segment: &str, manifest: &str) -> Result<()> {
    let mut builder = Builder::new(CAP_ALL);
    for line in std::fs::read_to_string(manifest)?.lines() {
        let (id, path) = line.split_once('\t').ok_or("manifest line without a tab")?;
        let data = std::fs::read(path).map_err(|e| format!("{path}: {e}"))?;
        builder.add(id.parse()?, &data)?;
    }
    Ok(builder.finish(Path::new(segment))?)
}

fn info(segment: &Segment) -> Result<()> {
    let caps = segment.capabilities();
    let names = Kind::ALL.iter().filter(|kind| caps & kind.cap() != 0).map(|kind| kind.name());
    let names: Vec<_> = names.chain((caps & CAP_SIZE != 0).then_some("size")).collect();
    println!("version\t{}", s2core::VERSION);
    println!("capabilities\t{}", names.join(","));
    println!("files\t{}", segment.file_count());
    println!("bytes\t{}", segment.byte_len());
    let len = |id: usize| segment.sections()[id].map_or(0, |section| section.len);
    for kind in Kind::ALL {
        let id = 2 * kind as usize;
        println!("{}\tpostings {}\tdirectory {}", kind.name(), len(id), len(id + 1));
    }
    println!("section\toffset\tbytes\tcrc32c");
    for (name, section) in SECTION_NAMES.iter().zip(segment.sections()) {
        if let Some(section) = section {
            println!("{name}\t{}\t{}\t{:08x}", section.offset, section.len, section.crc);
        }
    }
    Ok(())
}

fn dump_postings(segment: &Segment, kind: &str, gram: Option<&str>) -> Result<()> {
    let kind = Kind::ALL.into_iter().find(|k| k.name() == kind).ok_or("unknown gram kind")?;
    let mut out = BufWriter::new(io::stdout().lock());
    let mut ids = Vec::new();
    let mut print = |gram: u32, postings: s2core::Postings| -> Result<()> {
        postings.decode(&mut ids)?;
        let ids: Vec<_> = ids.iter().map(u32::to_string).collect();
        Ok(writeln!(out, "{gram:08x}\t{}", ids.join(" "))?)
    };
    if let Some(gram) = gram {
        let gram = u32::from_str_radix(gram, 16)?;
        if let Some(postings) = segment.postings(kind, gram)? {
            print(gram, postings)?;
        }
    } else {
        let mut cursor = segment.cursor(kind)?;
        while let Some((gram, postings)) = cursor.next()? {
            print(gram, postings)?;
        }
    }
    Ok(())
}

fn read_text(path: &str) -> Result<String> {
    if path == "-" {
        io::read_to_string(io::stdin()).map_err(Into::into)
    } else {
        std::fs::read_to_string(path).map_err(Into::into)
    }
}

fn read_rules(path: &str) -> Result<Vec<RuleEntry>> {
    let reader: Box<dyn BufRead> = if path == "-" {
        Box::new(BufReader::new(io::stdin().lock()))
    } else {
        Box::new(BufReader::new(File::open(path)?))
    };
    let mut rules = Vec::new();
    for (no, line) in reader.lines().enumerate() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let entry: RuleEntry =
            serde_json::from_str(&line).map_err(|e| format!("line {}: {e}", no + 1))?;
        rules.push(entry);
    }
    Ok(rules)
}

fn open_segments(paths: &[&str]) -> Result<Vec<Segment>> {
    paths.iter().map(|p| Segment::open(Path::new(p)).map_err(Into::into)).collect()
}

fn parse_deadline_flag<'a>(args: &'a [&'a str]) -> Result<(Option<u64>, &'a [&'a str])> {
    match args {
        ["--deadline-ms", ms, rest @ ..] => Ok((Some(ms.parse()?), rest)),
        _ => Ok((None, args)),
    }
}

fn cmd_select(args: &[&str]) -> Result<()> {
    let (deadline_ms, rest) = parse_deadline_flag(args)?;
    let [ir_path, seg_paths @ ..] = rest else {
        return Err(USAGE.into());
    };
    if seg_paths.is_empty() {
        return Err(USAGE.into());
    }
    let query = Query::from_json(&read_text(ir_path)?)?;
    let segments = open_segments(seg_paths)?;
    let refs: Vec<&Segment> = segments.iter().collect();
    let deadline = deadline_ms.map(|ms| Instant::now() + Duration::from_millis(ms));
    let res = select(&refs, &query, deadline)?;
    let mut out = BufWriter::new(io::stdout().lock());
    writeln!(out, "complete\t{}", res.complete)?;
    for id in res.ids {
        writeln!(out, "{id}")?;
    }
    Ok(())
}

fn cmd_dump_rules(args: &[&str]) -> Result<()> {
    let (deadline_ms, rest) = parse_deadline_flag(args)?;
    let [rules_path, seg_paths @ ..] = rest else {
        return Err(USAGE.into());
    };
    if seg_paths.is_empty() {
        return Err(USAGE.into());
    }
    let rules = read_rules(rules_path)?;
    let segments = open_segments(seg_paths)?;
    let refs: Vec<&Segment> = segments.iter().collect();
    let mut out = BufWriter::new(io::stdout().lock());
    for entry in &rules {
        let deadline = deadline_ms.map(|ms| Instant::now() + Duration::from_millis(ms));
        let res = select(&refs, &entry.ir, deadline)?;
        if !res.complete {
            return Err(format!("rule '{}' exceeded deadline", entry.rule).into());
        }
        let ids: Vec<_> = res.ids.iter().map(u64::to_string).collect();
        writeln!(out, "{}\t{}", entry.rule, ids.join(" "))?;
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn drop_page_cache(paths: &[PathBuf]) -> Result<()> {
    use std::os::fd::AsRawFd;
    for path in paths {
        let file = File::open(path)?;
        // POSIX_FADV_DONTNEED advises the kernel to evict clean cached pages.
        let rc = unsafe { libc::posix_fadvise(file.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED) };
        if rc != 0 {
            return Err(io::Error::from_raw_os_error(rc).into());
        }
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn drop_page_cache(_paths: &[PathBuf]) -> Result<()> {
    Ok(())
}

fn percentile_ms(sorted_ns: &[u128], p: usize) -> f64 {
    if sorted_ns.is_empty() {
        return 0.0;
    }
    let idx = (sorted_ns.len() - 1) * p / 100;
    sorted_ns[idx] as f64 / 1_000_000.0
}

fn cmd_bench(mut args: &[&str]) -> Result<()> {
    let mut warmup = 1usize;
    let mut iters = 10usize;
    let mut cold = false;
    let mut deadline_ms = None;
    loop {
        match args {
            ["--warmup", n, rest @ ..] => {
                warmup = n.parse()?;
                args = rest;
            }
            ["--iters", n, rest @ ..] => {
                iters = n.parse()?;
                args = rest;
            }
            ["--cold", rest @ ..] => {
                cold = true;
                args = rest;
            }
            ["--deadline-ms", ms, rest @ ..] => {
                deadline_ms = Some(ms.parse()?);
                args = rest;
            }
            _ => break,
        }
    }
    let [rules_path, seg_paths @ ..] = args else {
        return Err(USAGE.into());
    };
    if seg_paths.is_empty() || iters == 0 {
        return Err(USAGE.into());
    }
    let rules = read_rules(rules_path)?;
    if rules.is_empty() {
        return Err("no rules in input".into());
    }
    let path_bufs: Vec<PathBuf> = seg_paths.iter().map(PathBuf::from).collect();
    let warm_segments = if cold { Vec::new() } else { open_segments(seg_paths)? };

    let run_one = |query: &Query| -> Result<(u128, bool)> {
        let deadline = deadline_ms.map(|ms| Instant::now() + Duration::from_millis(ms));
        if cold {
            drop_page_cache(&path_bufs)?;
            let start = Instant::now();
            let opened: Vec<Segment> =
                path_bufs.iter().map(|p| Segment::open(p)).collect::<s2core::Result<_>>()?;
            let refs: Vec<&Segment> = opened.iter().collect();
            let res = select(&refs, query, deadline)?;
            Ok((start.elapsed().as_nanos(), res.complete))
        } else {
            let refs: Vec<&Segment> = warm_segments.iter().collect();
            let start = Instant::now();
            let res = select(&refs, query, deadline)?;
            Ok((start.elapsed().as_nanos(), res.complete))
        }
    };

    for _ in 0..warmup {
        for entry in &rules {
            let _ = run_one(&entry.ir)?;
        }
    }

    let mut timings = Vec::with_capacity(iters * rules.len());
    let mut incomplete = 0usize;
    for _ in 0..iters {
        for entry in &rules {
            let (ns, complete) = run_one(&entry.ir)?;
            timings.push(ns);
            if !complete {
                incomplete += 1;
            }
        }
    }
    timings.sort_unstable();
    println!(
        "rules={}\titers={}\tsamples={}\tmode={}\tp50_ms={:.3}\tp95_ms={:.3}\tp99_ms={:.3}\tmax_ms={:.3}\tincomplete={}",
        rules.len(),
        iters,
        timings.len(),
        if cold { "cold" } else { "warm" },
        percentile_ms(&timings, 50),
        percentile_ms(&timings, 95),
        percentile_ms(&timings, 99),
        percentile_ms(&timings, 100),
        incomplete,
    );
    Ok(())
}

fn run(args: &[&str]) -> Result<()> {
    match args {
        ["build", segment, manifest] => build(segment, manifest),
        ["info", segment] => info(&Segment::open(Path::new(segment))?),
        ["verify", segment] => Ok(Segment::open(Path::new(segment))?.verify()?),
        ["dump-postings", segment, kind, gram @ ..] if gram.len() <= 1 => {
            dump_postings(&Segment::open(Path::new(segment))?, kind, gram.first().copied())
        }
        ["select", rest @ ..] => cmd_select(rest),
        ["dump-rules", rest @ ..] => cmd_dump_rules(rest),
        ["bench", rest @ ..] => cmd_bench(rest),
        _ => Err(USAGE.into()),
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("s2: {error}");
            ExitCode::FAILURE
        }
    }
}
