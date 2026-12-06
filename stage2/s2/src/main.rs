//! `s2`: build and inspect stage-2 index segments.

use s2core::{BuildOptions, Builder, Kind, Segment, CAP_SIZE, SECTION_NAMES};
use std::collections::HashMap;
use std::error::Error;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

const USAGE: &str = "usage:
  s2 build SEGMENT MANIFEST [OPTION...]
      MANIFEST lines: CATALOG_ID<tab>PATH. An interrupted build carries on
      when the same command is run again.
      --partitions A..B[/STEP]  index only these of the 4096 gram partitions
      --workers N               scanning threads (default: one per core, at most 8)
      --run-mib N               pairs a worker sorts at once (default 128)
      --fan-in N                runs merged at once (default 256); a resumed
                                build must use the value it started with
      --scratch DIR             where the build makes its working directory;
                                same filesystem as SEGMENT (default: beside it)
      --reference               use the in-memory reference builder
  s2 compact SEGMENT INPUT... [OPTION]
      Merges the INPUT segments into SEGMENT, their files in the order given.
      An interrupted compaction starts over when the command is run again.
      The INPUTs are taken as they are; `s2 verify` checks one in full.
      --scratch DIR             an existing directory on the filesystem of
                                SEGMENT to work in (default: beside it)
  s2 info SEGMENT
  s2 verify SEGMENT
  s2 dump-postings SEGMENT g4|w4|g3 [GRAM_HEX]";

type Result<T> = std::result::Result<T, Box<dyn Error>>;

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
        inputs.push((id.parse()?, PathBuf::from(path)));
    }
    let slice = flags.remove("--partitions").map(str::parse).transpose()?;
    let mut options = BuildOptions { slice, ..Default::default() };
    for (name, option) in [("--workers", &mut options.workers), ("--fan-in", &mut options.fan_in)] {
        *option = flags.remove(name).map_or(Ok(*option), str::parse)?;
    }
    if let Some(mib) = flags.remove("--run-mib") {
        options.run_bytes = mib.parse::<usize>()? << 20;
    }
    let reference = flags.remove("--reference").is_some();
    let scratch = flags.remove("--scratch").map_or(beside(Path::new(segment)), Path::new);
    if !flags.is_empty() {
        return Err(USAGE.into());
    }
    if reference {
        let mut builder = Builder::new(options.caps, options.slice);
        for (id, path) in inputs {
            let data = std::fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
            builder.add(id, &data)?;
        }
        return Ok(builder.finish(Path::new(segment))?);
    }
    let stats = s2core::build(Path::new(segment), scratch, &inputs, &options)?;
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
    Ok(())
}

fn compact(output: &str, inputs: &[&str], scratch: Option<&str>) -> Result<()> {
    let open = |path: &&str| Segment::open(Path::new(path)).map_err(|e| format!("{path}: {e}"));
    let inputs = inputs.iter().map(open).collect::<std::result::Result<Vec<_>, _>>()?;
    let output = Path::new(output);
    s2core::compact(output, scratch.map_or(beside(output), Path::new), &inputs)?;
    println!("files\t{}", inputs.iter().map(|input| u64::from(input.file_count())).sum::<u64>());
    println!("segment bytes\t{}", std::fs::metadata(output)?.len());
    Ok(())
}

fn info(segment: &Segment) -> Result<()> {
    let caps = segment.capabilities();
    let names = Kind::ALL.iter().filter(|kind| caps & kind.cap() != 0).map(|kind| kind.name());
    let names: Vec<_> = names.chain((caps & CAP_SIZE != 0).then_some("size")).collect();
    println!("version\t{}", s2core::VERSION);
    println!("capabilities\t{}", names.join(","));
    if let Some(slice) = segment.slice() {
        println!("partitions\t{slice}");
    }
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
    let mut out = BufWriter::new(std::io::stdout().lock());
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

fn run(mut args: Vec<&str>) -> Result<()> {
    let mut flags = take_options(&mut args)?;
    match args[..] {
        ["build", segment, manifest] => build(segment, manifest, flags),
        ["compact", output, ref inputs @ ..] if !inputs.is_empty() => {
            let scratch = flags.remove("--scratch");
            if !flags.is_empty() {
                return Err(USAGE.into());
            }
            compact(output, inputs, scratch)
        }
        _ if !flags.is_empty() => Err(USAGE.into()),
        ["info", segment] => info(&Segment::open(Path::new(segment))?),
        ["verify", segment] => Ok(Segment::open(Path::new(segment))?.verify()?),
        ["dump-postings", segment, kind, ref gram @ ..] if gram.len() <= 1 => {
            dump_postings(&Segment::open(Path::new(segment))?, kind, gram.first().copied())
        }
        _ => Err(USAGE.into()),
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(args.iter().map(String::as_str).collect()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("s2: {error}");
            ExitCode::FAILURE
        }
    }
}
