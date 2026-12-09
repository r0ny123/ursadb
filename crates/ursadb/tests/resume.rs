//! Builds through the command line, killed again and again or short of
//! descriptors; the segment must come out the same.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

fn ursadb(segment: &Path, manifest: &Path, extra: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_ursadb"));
    command.arg("build").arg(segment).arg(manifest).args(extra).stdout(Stdio::null());
    command
}

/// A seeded xorshift, the seed printed so that a failure can be replayed.
fn random() -> impl FnMut() -> u64 {
    let seed = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().subsec_nanos() as u64 | 1;
    println!("seed {seed}");
    let mut state = seed;
    move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    }
}

/// Writes `count` random files of `len` bytes into `dir`, lists them and
/// builds the reference segment. Returns the list and the segment.
fn corpus(dir: &Path, random: &mut impl FnMut() -> u64, count: usize, len: usize) -> [PathBuf; 2] {
    let mut manifest = String::new();
    for i in 0..count {
        let data: Vec<u8> = (0..len).map(|_| (random() >> 32) as u8).collect();
        let path = dir.join(format!("file{i}"));
        std::fs::write(&path, data).unwrap();
        manifest += &format!("{}\t{}\n", 500 + i, path.display());
    }
    let list = dir.join("manifest");
    std::fs::write(&list, manifest).unwrap();
    let reference = dir.join("reference");
    assert!(ursadb(&reference, &list, &["--reference"]).status().unwrap().success());
    [list, reference]
}

#[test]
fn killed_build_resumes_to_the_same_segment() {
    let dir = tempfile::tempdir().unwrap();
    let mut random = random();
    let [list, reference] = corpus(dir.path(), &mut random, 32, 200_000);

    // Small runs and a small fan-in, so that kills land in scanning, in merge
    // passes and in the final merge alike.
    let segment = dir.path().join("segment");
    let options = ["--workers", "3", "--run-mib", "1", "--fan-in", "4"];
    let (mut kills, mut done) = (0, false);
    while kills < 12 && !done {
        let mut build = ursadb(&segment, &list, &options).spawn().unwrap();
        std::thread::sleep(Duration::from_millis(random() % 1200));
        build.kill().unwrap();
        done = build.wait().unwrap().success();
        kills += u32::from(!done);
    }
    println!("killed {kills} times");
    assert!(done || ursadb(&segment, &list, &options).status().unwrap().success());
    assert!(std::fs::read(&segment).unwrap() == std::fs::read(&reference).unwrap());
    // Nothing is left beside the inputs but their list and the two segments.
    assert_eq!(dir.path().read_dir().unwrap().count(), 32 + 3);
}

/// Kills land while several workers merge partitions ahead of the one being
/// appended, each after a later checkpoint than the last.
#[test]
fn killed_final_merge_resumes_to_the_same_segment() {
    let dir = tempfile::tempdir().unwrap();
    let mut random = random();
    let [list, reference] = corpus(dir.path(), &mut random, 24, 400_000);
    let segment = dir.path().join("segment");
    let checkpoint = dir.path().join("s2-build-segment/checkpoint");
    let options = ["--workers", "4"];
    let (mut kills, mut done) = (0, false);
    while kills < 8 && !done {
        // Each kill comes a little after a new checkpoint, so that every
        // attempt gets further.
        let saved = || std::fs::metadata(&checkpoint).and_then(|m| m.modified()).ok();
        let before = saved();
        let mut build = ursadb(&segment, &list, &options).spawn().unwrap();
        let start = Instant::now();
        while saved() == before && build.try_wait().unwrap().is_none() {
            assert!(start.elapsed() < Duration::from_secs(60), "no new checkpoint");
            std::thread::sleep(Duration::from_millis(2));
        }
        std::thread::sleep(Duration::from_millis(random() % 200));
        build.kill().unwrap();
        done = build.wait().unwrap().success();
        kills += u32::from(!done);
    }
    println!("killed {kills} times in the final merge");
    assert!(kills > 0, "the final merge was never interrupted");
    assert!(done || ursadb(&segment, &list, &options).status().unwrap().success());
    assert!(std::fs::read(&segment).unwrap() == std::fs::read(&reference).unwrap());
    assert_eq!(dir.path().read_dir().unwrap().count(), 24 + 3);
}

/// Workers share one descriptor per run: four of them merging some twenty
/// runs fit in a limit of 64, which a descriptor per worker and run would not.
#[test]
fn final_merge_fits_a_small_descriptor_limit() {
    let dir = tempfile::tempdir().unwrap();
    let [list, reference] = corpus(dir.path(), &mut random(), 20, 200_000);
    let segment = dir.path().join("segment");
    let status = Command::new("sh")
        .args(["-c", "ulimit -n 64 && exec \"$0\" \"$@\"", env!("CARGO_BIN_EXE_ursadb"), "build"])
        .args([&segment, &list])
        .args(["--workers", "4", "--run-mib", "1"])
        .stdout(Stdio::null())
        .status()
        .unwrap();
    assert!(status.success());
    assert!(std::fs::read(&segment).unwrap() == std::fs::read(&reference).unwrap());
}
