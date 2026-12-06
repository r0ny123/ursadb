//! `s2`: build and inspect stage-2 index segments.

use s2core::{Builder, Kind, Segment, CAP_ALL, CAP_SIZE, SECTION_NAMES};
use std::error::Error;
use std::io::{BufWriter, Write};
use std::path::Path;
use std::process::ExitCode;

const USAGE: &str = "usage:
  s2 build SEGMENT MANIFEST          MANIFEST lines: CATALOG_ID<tab>PATH
  s2 info SEGMENT
  s2 verify SEGMENT
  s2 dump-postings SEGMENT g4|w4|g3 [GRAM_HEX]";

type Result<T> = std::result::Result<T, Box<dyn Error>>;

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

fn run(args: &[&str]) -> Result<()> {
    match args {
        ["build", segment, manifest] => build(segment, manifest),
        ["info", segment] => info(&Segment::open(Path::new(segment))?),
        ["verify", segment] => Ok(Segment::open(Path::new(segment))?.verify()?),
        ["dump-postings", segment, kind, gram @ ..] if gram.len() <= 1 => {
            dump_postings(&Segment::open(Path::new(segment))?, kind, gram.first().copied())
        }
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
