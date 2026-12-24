//! Kills builds and compactions again and again: no segment but a whole one is
//! ever in place, and the same command run again finishes the work.

use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use ursadb_core::{select, Query, Segment};

/// A seeded xorshift, the seed printed so that a failure can be replayed.
fn random() -> impl FnMut() -> u64 {
    let seed = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().subsec_nanos() as u64 | 1;
    println!("seed {seed}");
    let mut state = seed;
    move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state >> 8
    }
}

const FILES: usize = 30;

/// Checks that every file's marks are found, each in that file only.
fn check(segment: &Path, files: &[Vec<u8>]) {
    let segment = Segment::open(segment).unwrap();
    segment.verify().unwrap();
    assert_eq!(segment.file_count() as usize, FILES);
    for (id, data) in (500..).zip(files) {
        for at in [0, data.len() / 3, data.len() / 2, data.len() - 20] {
            let query = Query::Lit(data[at..at + 20].to_vec());
            assert_eq!(select(&[&segment], &query, None).unwrap().ids, [id]);
        }
    }
}

/// Runs `command` undisturbed, then over and over with a kill at a random time.
fn kill_often(
    segment: &Path,
    files: &[Vec<u8>],
    random: &mut impl FnMut() -> u64,
    command: impl Fn() -> Command,
) {
    let run = || command().stdout(Stdio::null()).spawn().unwrap();
    let left = || segment.parent().unwrap().read_dir().unwrap().count();
    let start = Instant::now();
    assert!(run().wait().unwrap().success());
    let whole = start.elapsed().as_millis() as u64;
    check(segment, files);
    let settled = left();
    let (mut kills, mut published) = (0, 0);
    for _ in 0..5 {
        std::fs::remove_file(segment).unwrap();
        // Every kill leaves the next run something to go on with.
        for _ in 0..4 {
            let mut child = run();
            std::thread::sleep(Duration::from_millis(random() % (whole + whole / 4 + 1)));
            child.kill().unwrap();
            kills += u32::from(!child.wait().unwrap().success());
            if segment.exists() {
                published += 1;
                check(segment, files);
            }
        }
        assert!(run().wait().unwrap().success());
        check(segment, files);
        assert_eq!(left(), settled, "nothing is left behind");
    }
    println!("killed {kills} times, {published} times after publishing, {whole} ms undisturbed");
    assert!(kills > 0);
}

#[test]
fn killed_runs_are_finished_by_the_next() {
    let dir = tempfile::tempdir().unwrap();
    let mut random = random();
    let files: Vec<Vec<u8>> = (0..FILES)
        .map(|nth| (0..300_000 + 100_000 * (nth % 3)).map(|_| random() as u8).collect())
        .collect();
    let mut manifests = [const { String::new() }; 4];
    for (nth, data) in files.iter().enumerate() {
        let path = dir.path().join(format!("file{nth}"));
        std::fs::write(&path, data).unwrap();
        let line = format!("{}\t{}\n", 500 + nth, path.display());
        manifests[3 * nth / FILES] += &line;
        manifests[3] += &line;
    }
    let ursadb = |command: &str, segment: &Path| {
        let mut ursadb = Command::new(env!("CARGO_BIN_EXE_ursadb"));
        ursadb.arg(command).arg(segment).current_dir(dir.path());
        ursadb
    };
    for chunks in [&[][..], &["--chunk-bytes", "2048"]] {
        for (nth, manifest) in manifests.iter().enumerate() {
            let list = format!("manifest{nth}");
            std::fs::write(dir.path().join(&list), manifest).unwrap();
            let segment = dir.path().join(format!("segment{nth}"));
            let build = || {
                let mut build = ursadb("build", &segment);
                // Little memory, so that there are pieces to merge.
                build.arg(&list).args(["--memory-mib", "1", "--workers", "3"]).args(chunks);
                build
            };
            if nth == 3 {
                kill_often(&segment, &files, &mut random, build);
            } else {
                assert!(build().stdout(Stdio::null()).status().unwrap().success());
            }
        }
        let compacted = dir.path().join("compacted");
        kill_often(&compacted, &files, &mut random, || {
            let mut compact = ursadb("compact", &compacted);
            compact.args(["segment0", "segment1", "segment2"]);
            compact
        });
        for name in ["segment0", "segment1", "segment2", "segment3", "compacted"] {
            std::fs::remove_file(dir.path().join(name)).unwrap();
        }
    }
}
