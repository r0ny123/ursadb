//! Kills a build again and again; the segment must come out the same.

use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn s2(segment: &Path, manifest: &Path, extra: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_s2"));
    command.arg("build").arg(segment).arg(manifest).args(extra).stdout(Stdio::null());
    command
}

#[test]
fn killed_build_resumes_to_the_same_segment() {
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
    let mut manifest = String::new();
    for i in 0..32 {
        let data: Vec<u8> = (0..200_000).map(|_| (random() >> 32) as u8).collect();
        let path = dir.path().join(format!("file{i}"));
        std::fs::write(&path, data).unwrap();
        manifest += &format!("{}\t{}\n", 500 + i, path.display());
    }
    let list = dir.path().join("manifest");
    std::fs::write(&list, manifest).unwrap();
    let reference = dir.path().join("reference");
    assert!(s2(&reference, &list, &["--reference"]).status().unwrap().success());

    // Small runs and a small fan-in, so that kills land in scanning, in merge
    // passes and in the final merge alike.
    let segment = dir.path().join("segment");
    let options = ["--workers", "3", "--run-mib", "1", "--fan-in", "4"];
    let (mut kills, mut done) = (0, false);
    while kills < 12 && !done {
        let mut build = s2(&segment, &list, &options).spawn().unwrap();
        std::thread::sleep(Duration::from_millis(random() % 1200));
        build.kill().unwrap();
        done = build.wait().unwrap().success();
        kills += u32::from(!done);
    }
    println!("killed {kills} times");
    assert!(done || s2(&segment, &list, &options).status().unwrap().success());
    assert!(std::fs::read(&segment).unwrap() == std::fs::read(&reference).unwrap());
    // Nothing is left beside the inputs but their list and the two segments.
    assert_eq!(dir.path().read_dir().unwrap().count(), 32 + 3);
}
