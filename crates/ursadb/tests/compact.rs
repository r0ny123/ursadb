//! Kills a compaction again and again; no segment but the whole one is ever published.

use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

fn ursadb(args: &[&Path]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_ursadb"));
    command.args(args).stdout(Stdio::null());
    command
}

#[test]
fn compact_workers_produce_the_same_sliced_segment() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let sample = root.join("sample");
    // Cross block, partition and mid-node boundaries in the directory.
    let data: Vec<_> =
        (0u32..32_000).flat_map(|n| n.wrapping_mul(0x9e3779b9).to_le_bytes()).collect();
    std::fs::write(&sample, data).unwrap();
    let manifest = root.join("manifest");
    let line = format!("101\t{}\n", sample.display());
    let left = root.join("left");
    let right = root.join("right");
    let reference = root.join("reference");
    let build = |segment: &Path, lines: &str| {
        std::fs::write(&manifest, lines).unwrap();
        assert!(ursadb(&[Path::new("build"), segment, &manifest])
            .args(["--reference", "--partitions", "2..4096/7"])
            .status()
            .unwrap()
            .success());
    };
    build(&left, &line);
    build(&right, &line.replace("101\t", "102\t"));
    build(&reference, &(line.clone() + &line.replace("101\t", "102\t")));
    let expected = std::fs::read(reference).unwrap();
    for workers in ["1", "4"] {
        let output = root.join(workers);
        assert!(ursadb(&[Path::new("compact"), &output, &left, &right])
            .args(["--workers", workers])
            .status()
            .unwrap()
            .success());
        assert_eq!(std::fs::read(output).unwrap(), expected);
    }
}

#[test]
fn killed_compaction_never_publishes_a_partial_segment() {
    kills_during_compaction(false);
}

#[test]
fn killed_chunked_compaction_never_publishes_a_partial_segment() {
    kills_during_compaction(true);
}

fn kills_during_compaction(chunked: bool) {
    let dir = tempfile::tempdir().unwrap();
    let seed = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().subsec_nanos() as u64 | 1;
    println!("seed {seed}");
    let mut state = seed;
    let mut random = move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    // Three segments of 8 files each, and the one segment of all 24.
    let mut manifests = vec![String::new(); 4];
    for i in 0..24 {
        let data: Vec<u8> = (0..100_000).map(|_| (random() >> 32) as u8).collect();
        let path = dir.path().join(format!("file{i}"));
        std::fs::write(&path, data).unwrap();
        let line = format!("{}\t{}\n", 500 + i, path.display());
        manifests[i / 8] += &line;
        manifests[3] += &line;
    }
    let inputs = ["part0", "part1", "part2"];
    let names = inputs.iter().chain((!chunked).then_some(&"reference"));
    for (name, manifest) in names.zip(manifests) {
        let list = dir.path().join("manifest");
        std::fs::write(&list, manifest).unwrap();
        let segment = dir.path().join(name);
        let mut build = ursadb(&[Path::new("build"), &segment, &list]);
        build.arg("--reference");
        if chunked {
            build.args(["--chunk-bytes", "2048"]);
        }
        assert!(build.status().unwrap().success());
        std::fs::remove_file(list).unwrap();
    }
    let read = |name: &str| std::fs::read(dir.path().join(name)).unwrap();
    let before = inputs.map(read);

    let segment = dir.path().join("segment");
    let parts = inputs.map(|name| dir.path().join(name));
    let compact = || ursadb(&[Path::new("compact"), &segment, &parts[0], &parts[1], &parts[2]]);
    // Once undisturbed, to know how long there is to aim at.
    let start = Instant::now();
    assert!(compact().status().unwrap().success());
    let whole = start.elapsed().as_millis() as u64;
    let reference = if chunked { read("segment") } else { read("reference") };
    assert!(ursadb(&[Path::new("verify"), &segment]).status().unwrap().success());
    // Nothing is left beside the files and segments.
    let settled = || {
        assert!(read("segment") == reference);
        assert_eq!(dir.path().read_dir().unwrap().count(), 24 + 4 + usize::from(!chunked));
    };
    settled();
    let mut published = 0;
    for _ in 0..10 {
        std::fs::remove_file(&segment).unwrap_or_default();
        let mut run = compact().spawn().unwrap();
        std::thread::sleep(Duration::from_millis(random() % (whole + whole / 4 + 1)));
        run.kill().unwrap();
        let done = run.wait().unwrap().success();
        // Whatever is at the segment's path, at any time, is all of it.
        if segment.exists() {
            assert!(read("segment") == reference);
            published += 1;
            // Killed between publishing and tidying up, the next call tidies up.
            assert!(
                done || !dir.path().join("s2-compact-segment").exists() || {
                    compact().status().unwrap().success()
                }
            );
            settled();
        }
    }
    println!("published {published} times of 10, {whole} ms undisturbed");
    // Over what the last kill left.
    std::fs::remove_file(&segment).unwrap_or_default();
    assert!(compact().status().unwrap().success());
    settled();
    assert!(inputs.map(read) == before, "inputs are only read");
}
