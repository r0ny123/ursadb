//! `ursadb`: build, inspect and query index segments.

use serde_json::{json, Value};
use std::collections::HashMap;
use std::error::Error;
use std::fs::File;
use std::io::{self, BufRead, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};
use ursadb_core::{
    select, BuildOptions, Builder, Chunking, Form, Kind, Query, Segment, CAP_SIZE, SECTION_NAMES,
};

const USAGE: &str = "usage:
  ursadb build SEGMENT MANIFEST [OPTION...]
      MANIFEST lines: CATALOG_ID<tab>PATH, or CATALOG_ID:zstd<tab>PATH for a
      sample stored as checksummed zstd frames, which is read as the bytes
      they hold, or CATALOG_ID:zstd@OFFSET+LENGTH<tab>PATH for such frames
      at that range of a pack file. An interrupted build carries on when the
      same command is run again.
      --partitions A..B[/STEP]  index only these of the 4096 gram partitions
      --workers N               scanning and merging threads (default: one per
                                core, at most 8)
      --run-mib N               pairs a worker sorts at once; peak memory can
                                reach about 2x on skewed input (default 128)
      --fan-in N                runs merged at once (default 256); a resumed
                                build must use the value it started with
      --scratch DIR             where the build makes its working directory;
                                same filesystem as SEGMENT (default: beside it)
      --chunk-bytes N           index chunks of file content of about N bytes,
                                each distinct one once, so that a query can ask
                                for grams within 256 bytes of one another
      --reference               use the in-memory reference builder
  ursadb compact SEGMENT INPUT... [OPTION...]
      Merges the INPUT segments into SEGMENT, their files in the order given.
      An interrupted compaction starts over when the command is run again.
      The INPUTs are taken as they are; `ursadb verify` checks one in full.
      --workers N               partition workers (default: one per core,
                                at most 8)
      --scratch DIR             an existing directory on the filesystem of
                                SEGMENT to work in (default: beside it)
  ursadb fast-copy SEGMENT FAST_DIR
      Copies every section of SEGMENT but its posting lists into FAST_DIR,
      as SEGMENT's file name plus .fast. Lookups read mostly those sections,
      so FAST_DIR can be a small, faster disk. Run it again after replacing
      SEGMENT; an outdated or unreadable copy is ignored.
  ursadb info SEGMENT
  ursadb verify SEGMENT
  ursadb dump-postings SEGMENT g4|w4|g3 [GRAM_HEX]
  ursadb select [--deadline-ms MS] IR_JSON SEGMENT...
  ursadb dump-rules [--deadline-ms MS] RULES_JSONL SEGMENT...
  ursadb bench [--warmup N] [--iters N] [--deadline-ms MS] RULES_JSONL SEGMENT...
  ursadb --help | --version

The commands that read segments take --fast-dir FAST_DIR to use their fast copies.

RULES_JSONL lines are {\"rule\": ANY, \"ir\": IR}; dump-rules prints {\"rule\": ANY, \"ids\": [...]} lines.
Options may come before or after the paths.";

type Result<T> = std::result::Result<T, Box<dyn Error>>;

struct RuleEntry {
    rule: Value,
    ir: Query,
}

/// Takes `--name value` options, and the bare `--reference`, out of `args`.
fn take_options<'a>(args: &mut Vec<&'a str>) -> Result<HashMap<&'a str, &'a str>> {
    let mut options = HashMap::new();
    while let Some(at) = args.iter().position(|arg| arg.starts_with("--")) {
        let name = args.remove(at);
        let value = match name {
            "--reference" => "",
            _ if at < args.len() => args.remove(at),
            _ => return Err(USAGE.into()),
        };
        options.insert(name, value);
    }
    Ok(options)
}

/// The directory `path` is in.
fn beside(path: &Path) -> &Path {
    path.parent().filter(|parent| !parent.as_os_str().is_empty()).unwrap_or(Path::new("."))
}

fn build(segment: &str, manifest: &str, mut flags: HashMap<&str, &str>) -> Result<()> {
    let mut inputs = Vec::new();
    for line in std::fs::read_to_string(manifest)?.lines() {
        let (id, path) = line.split_once('\t').ok_or("manifest line without a tab")?;
        let (id, form) = match id.split_once(":zstd") {
            None => (id, Form::Raw),
            Some((id, "")) => (id, Form::Zstd),
            Some((id, range)) => {
                let (offset, len) = range
                    .strip_prefix('@')
                    .and_then(|range| range.split_once('+'))
                    .ok_or("manifest range is not @OFFSET+LENGTH")?;
                (id, Form::Pack { offset: offset.parse()?, len: len.parse()? })
            }
        };
        inputs.push((id.parse()?, PathBuf::from(path), form));
    }
    let slice = flags.remove("--partitions").map(str::parse).transpose()?;
    let mut options = BuildOptions { slice, ..Default::default() };
    for (name, option) in [("--workers", &mut options.workers), ("--fan-in", &mut options.fan_in)] {
        *option = flags.remove(name).map_or(Ok(*option), str::parse)?;
    }
    if let Some(mib) = flags.remove("--run-mib") {
        options.run_bytes = mib.parse::<usize>()? << 20;
    }
    if let Some(bytes) = flags.remove("--chunk-bytes") {
        options.chunking = Some(Chunking::with_average(bytes.parse()?)?);
    }
    let reference = flags.remove("--reference").is_some();
    let scratch = flags.remove("--scratch").map_or(beside(Path::new(segment)), Path::new);
    if !flags.is_empty() {
        return Err(USAGE.into());
    }
    if reference {
        let mut builder = match options.chunking {
            Some(chunking) => Builder::chunked(options.caps, options.slice, chunking)?,
            None => Builder::new(options.caps, options.slice),
        };
        for (id, path, form) in inputs {
            let mut data = Vec::new();
            ursadb_core::open_input(&path, form)
                .and_then(|mut input| input.read_to_end(&mut data))
                .map_err(|e| format!("{}: {e}", ursadb_core::input_name(&path, form)))?;
            builder.add(id, &data)?;
        }
        return Ok(builder.finish(Path::new(segment))?);
    }
    let stats = ursadb_core::build(Path::new(segment), scratch, &inputs, &options)?;
    let written = stats.spilled + stats.merged + stats.output;
    let times = |bytes: u64| bytes as f64 / stats.segment as f64;
    println!("files\t{}", inputs.len());
    println!("segment bytes\t{}", stats.segment);
    println!(
        "written bytes\t{written}\t{:.2}x segment\tspills {} + merge passes {} + output {}",
        times(written),
        stats.spilled,
        stats.merged,
        stats.output
    );
    println!(
        "peak scratch bytes\t{}\t{:.2}x segment",
        stats.peak_scratch,
        times(stats.peak_scratch)
    );
    if let Some(units) = Segment::open(Path::new(segment))?.units() {
        print_units(&units);
    }
    Ok(())
}

/// How much of the input repeats is what chunk-level storage would save.
fn print_units(units: &ursadb_core::Units) {
    let Chunking { min, avg, max, window, .. } = units.chunking;
    println!("units\t{}\tchunks of {min}..{max} bytes, about {avg}\twindow {window}", units.count);
    println!(
        "input bytes\t{}\tin distinct chunks {}\t{:.2}x",
        units.input_bytes,
        units.unique_bytes,
        units.input_bytes as f64 / units.unique_bytes.max(1) as f64
    );
}

fn compact(output: &str, inputs: &[&str], mut flags: HashMap<&str, &str>) -> Result<()> {
    let workers = flags.remove("--workers").map(str::parse).transpose()?;
    let output = Path::new(output);
    let scratch = flags.remove("--scratch").map_or(beside(output), Path::new);
    if !flags.is_empty() {
        return Err(USAGE.into());
    }
    let open = |path: &&str| Segment::open(Path::new(path)).map_err(|e| format!("{path}: {e}"));
    let inputs = inputs.iter().map(open).collect::<std::result::Result<Vec<_>, _>>()?;
    match workers {
        Some(workers) => ursadb_core::compact_with_workers(output, scratch, &inputs, workers)?,
        None => ursadb_core::compact(output, scratch, &inputs)?,
    }
    println!("files\t{}", inputs.iter().map(|input| u64::from(input.file_count())).sum::<u64>());
    println!("segment bytes\t{}", std::fs::metadata(output)?.len());
    Ok(())
}

fn info(segment: &Segment) -> Result<()> {
    let caps = segment.capabilities();
    let names = Kind::ALL.iter().filter(|kind| caps & kind.cap() != 0).map(|kind| kind.name());
    let names: Vec<_> = names.chain((caps & CAP_SIZE != 0).then_some("size")).collect();
    println!("version\t{}", ursadb_core::VERSION);
    println!("capabilities\t{}", names.join(","));
    if let Some(slice) = segment.slice() {
        println!("partitions\t{slice}");
    }
    println!("files\t{}", segment.file_count());
    if let Some(units) = segment.units() {
        print_units(&units);
    }
    println!("bytes\t{}", segment.byte_len());
    println!("fast copy\t{}", if segment.has_fast_copy() { "in use" } else { "none" });
    let len = |id: usize| segment.sections()[id].map_or(0, |section| section.len);
    for kind in Kind::ALL {
        let id = 2 * kind as usize;
        println!("{}\tpostings {}\tdirectory {}", kind.name(), len(id), len(id + 1));
    }
    println!("section\toffset\tbytes\tcrc32c");
    for section in segment.section_table() {
        let name = SECTION_NAMES
            .get(section.id as usize)
            .map_or(format!("#{}", section.id), |name| name.to_string());
        println!("{name}\t{}\t{}\t{:08x}", section.offset, section.len, section.crc);
    }
    Ok(())
}

fn dump_postings(segment: &Segment, kind: &str, gram: Option<&str>) -> Result<()> {
    let kind = Kind::ALL.into_iter().find(|k| k.name() == kind).ok_or("unknown gram kind")?;
    let mut out = BufWriter::new(io::stdout().lock());
    let mut ids = Vec::new();
    let mut print = |gram: u32, postings: ursadb_core::Postings| -> Result<()> {
        postings.decode(&mut ids)?;
        let ids: Vec<_> = ids.iter().map(u32::to_string).collect();
        Ok(writeln!(out, "{gram:08x}\t{}", ids.join(" "))?)
    };
    if let Some(gram) = gram {
        let gram = u32::from_str_radix(gram, 16)?;
        if u64::from(gram) >> kind.key_bits() != 0 {
            let digits = kind.key_bits() / 4;
            return Err(format!("{} grams are at most {digits} hex digits", kind.name()).into());
        }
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
        let parse = || -> Result<RuleEntry> {
            let mut row: Value = serde_json::from_str(&line)?;
            let ir = Query::from_value(row.get("ir").ok_or("missing \"ir\"")?)?;
            let rule = row.get_mut("rule").ok_or("missing \"rule\"")?.take();
            Ok(RuleEntry { rule, ir })
        };
        rules.push(parse().map_err(|e| format!("line {}: {e}", no + 1))?);
    }
    Ok(rules)
}

fn open_segment(path: &str, fast_dir: Option<&str>) -> Result<Segment> {
    let segment = match fast_dir {
        Some(dir) => Segment::open_with_fast_copy(Path::new(path), Path::new(dir)),
        None => Segment::open(Path::new(path)),
    };
    segment.map_err(|e| format!("{path}: {e}").into())
}

fn open_segments(paths: &[&str], fast_dir: Option<&str>) -> Result<Vec<Segment>> {
    paths.iter().map(|path| open_segment(path, fast_dir)).collect()
}

/// Takes the value of a numeric option out of `flags`.
fn take_number<T: std::str::FromStr>(
    flags: &mut HashMap<&str, &str>,
    name: &str,
) -> Result<Option<T>>
where
    T::Err: Error + 'static,
{
    Ok(flags.remove(name).map(str::parse).transpose()?)
}

/// The `--deadline-ms` option, the only one `select` and `dump-rules` take
/// besides `--fast-dir`.
fn take_deadline(mut flags: HashMap<&str, &str>) -> Result<Option<u64>> {
    let deadline_ms = take_number(&mut flags, "--deadline-ms")?;
    if !flags.is_empty() {
        return Err(USAGE.into());
    }
    Ok(deadline_ms)
}

fn cmd_select(args: &[&str], mut flags: HashMap<&str, &str>) -> Result<()> {
    let fast_dir = flags.remove("--fast-dir");
    let deadline_ms = take_deadline(flags)?;
    let [ir_path, seg_paths @ ..] = args else {
        return Err(USAGE.into());
    };
    if seg_paths.is_empty() {
        return Err(USAGE.into());
    }
    let query = Query::from_json(&read_text(ir_path)?)?;
    let segments = open_segments(seg_paths, fast_dir)?;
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

fn cmd_dump_rules(args: &[&str], mut flags: HashMap<&str, &str>) -> Result<()> {
    let fast_dir = flags.remove("--fast-dir");
    let deadline_ms = take_deadline(flags)?;
    let [rules_path, seg_paths @ ..] = args else {
        return Err(USAGE.into());
    };
    if seg_paths.is_empty() {
        return Err(USAGE.into());
    }
    let rules = read_rules(rules_path)?;
    let segments = open_segments(seg_paths, fast_dir)?;
    let refs: Vec<&Segment> = segments.iter().collect();
    let mut out = BufWriter::new(io::stdout().lock());
    for entry in &rules {
        let deadline = deadline_ms.map(|ms| Instant::now() + Duration::from_millis(ms));
        let res = select(&refs, &entry.ir, deadline)?;
        if !res.complete {
            return Err(format!("rule {} exceeded deadline", entry.rule).into());
        }
        writeln!(out, "{}", json!({"rule": entry.rule, "ids": res.ids}))?;
    }
    Ok(())
}

fn percentile_ms(sorted_ns: &[u128], p: usize) -> f64 {
    if sorted_ns.is_empty() {
        return 0.0;
    }
    let idx = (sorted_ns.len() - 1) * p / 100;
    sorted_ns[idx] as f64 / 1_000_000.0
}

fn cmd_bench(args: &[&str], mut flags: HashMap<&str, &str>) -> Result<()> {
    let warmup: usize = take_number(&mut flags, "--warmup")?.unwrap_or(1);
    let iters: usize = take_number(&mut flags, "--iters")?.unwrap_or(10);
    let deadline_ms: Option<u64> = take_number(&mut flags, "--deadline-ms")?;
    let fast_dir = flags.remove("--fast-dir");
    if !flags.is_empty() {
        return Err(USAGE.into());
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
    let segments = open_segments(seg_paths, fast_dir)?;
    let refs: Vec<&Segment> = segments.iter().collect();
    let run_one = |query: &Query| -> Result<(u128, bool)> {
        let deadline = deadline_ms.map(|ms| Instant::now() + Duration::from_millis(ms));
        let start = Instant::now();
        let res = select(&refs, query, deadline)?;
        Ok((start.elapsed().as_nanos(), res.complete))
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
        "rules={}\titers={}\tsamples={}\tp50_ms={:.3}\tp95_ms={:.3}\tp99_ms={:.3}\tmax_ms={:.3}\tincomplete={}",
        rules.len(),
        iters,
        timings.len(),
        percentile_ms(&timings, 50),
        percentile_ms(&timings, 95),
        percentile_ms(&timings, 99),
        percentile_ms(&timings, 100),
        incomplete,
    );
    Ok(())
}

fn run(mut args: Vec<&str>) -> Result<()> {
    match args[..] {
        ["--help" | "-h" | "help"] => {
            println!("{USAGE}");
            return Ok(());
        }
        ["--version" | "-V"] => {
            println!(
                "ursadb {} (segment version {})",
                env!("CARGO_PKG_VERSION"),
                ursadb_core::VERSION
            );
            return Ok(());
        }
        _ => {}
    }
    let mut flags = take_options(&mut args)?;
    if matches!(args.first(), Some(&"build" | &"compact" | &"select" | &"dump-rules" | &"bench")) {
        return match args[..] {
            ["build", segment, manifest] => build(segment, manifest, flags),
            ["compact", output, ref inputs @ ..] if !inputs.is_empty() => {
                compact(output, inputs, flags)
            }
            ["select", ref rest @ ..] => cmd_select(rest, flags),
            ["dump-rules", ref rest @ ..] => cmd_dump_rules(rest, flags),
            ["bench", ref rest @ ..] => cmd_bench(rest, flags),
            _ => Err(USAGE.into()),
        };
    }
    let fast_dir = flags.remove("--fast-dir");
    if !flags.is_empty() {
        return Err(USAGE.into());
    }
    match args[..] {
        ["fast-copy", segment, dir] if fast_dir.is_none() => {
            let copy = Segment::write_fast_copy(Path::new(segment), Path::new(dir))?;
            println!("fast copy\t{}\t{}", copy.display(), std::fs::metadata(&copy)?.len());
            Ok(())
        }
        ["info", segment] => info(&open_segment(segment, fast_dir)?),
        ["verify", segment] => Ok(open_segment(segment, fast_dir)?.verify()?),
        ["dump-postings", segment, kind, ref gram @ ..] if gram.len() <= 1 => {
            dump_postings(&open_segment(segment, fast_dir)?, kind, gram.first().copied())
        }
        _ => Err(USAGE.into()),
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(args.iter().map(String::as_str).collect()) {
        Ok(()) => ExitCode::SUCCESS,
        // A reader that stopped early, like `head`, is not an error.
        Err(error)
            if error
                .downcast_ref::<io::Error>()
                .is_some_and(|e| e.kind() == io::ErrorKind::BrokenPipe) =>
        {
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("ursadb: {error}");
            ExitCode::FAILURE
        }
    }
}
