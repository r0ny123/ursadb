//! Edges of the command line: help, version, memory options and fast copies.

use std::path::Path;
use std::process::{Command, Output};

fn ursadb(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_ursadb")).args(args).output().unwrap()
}

#[test]
fn help_and_version_succeed() {
    for flag in ["--help", "-h"] {
        let out = ursadb(&[flag]);
        assert!(out.status.success() && out.stdout.starts_with(b"usage:"));
    }
    let out = ursadb(&["--version"]);
    assert!(out.status.success() && out.stdout.starts_with(b"ursadb "));
}

/// Builds a segment of one file, "ABCD", with catalog id 7.
fn abcd(dir: &Path) -> String {
    let file = dir.join("file");
    std::fs::write(&file, b"ABCD").unwrap();
    let manifest = dir.join("manifest");
    std::fs::write(&manifest, format!("7\t{}\n", file.display())).unwrap();
    let segment = dir.join("segment").to_str().unwrap().to_owned();
    let built = ursadb(&["build", &segment, manifest.to_str().unwrap()]);
    assert!(built.status.success());
    segment
}

#[test]
fn build_takes_its_options() {
    let dir = tempfile::tempdir().unwrap();
    let segment = abcd(dir.path());
    let manifest = dir.path().join("manifest");
    let build = |options: &[&str]| {
        std::fs::remove_file(&segment).unwrap_or_default();
        ursadb(&[&["build", &segment, manifest.to_str().unwrap()], options].concat())
    };
    assert!(build(&["--memory-mib", "64", "--workers", "2"]).status.success());
    for wrong in [&["--memory-mib", "much"][..], &["--memory-mib"], &["--run-mib", "64"]] {
        assert!(!build(wrong).status.success());
    }
    // A scratch directory that is missing is made.
    let scratch = dir.path().join("a/b");
    assert!(build(&["--scratch", scratch.to_str().unwrap()]).status.success());
}

#[test]
fn errors_name_the_file() {
    let out = ursadb(&["build", "segment", "/no/manifest"]);
    assert!(out.stderr.starts_with(b"ursadb: /no/manifest: No such file"), "{out:?}");
}

/// An input is only open while a thread reads it.
#[test]
fn many_segments_are_merged_with_few_open_files() {
    let dir = tempfile::tempdir().unwrap();
    let segment = abcd(dir.path());
    let compact = format!(
        "ulimit -n 24; exec \"$0\" compact {segment}2 --workers 4{}",
        format!(" {segment}").repeat(40)
    );
    let out = Command::new("sh").args(["-c", &compact, env!("CARGO_BIN_EXE_ursadb")]).output();
    let out = out.unwrap();
    assert!(out.status.success(), "{out:?}");
}

#[test]
fn lookups_use_a_fast_copy() {
    let dir = tempfile::tempdir().unwrap();
    let segment = &abcd(dir.path());
    let fast = dir.path().join("fast");
    std::fs::create_dir(&fast).unwrap();
    let fast = fast.to_str().unwrap();
    assert!(ursadb(&["fast-copy", segment, fast]).status.success());
    let out = ursadb(&["info", segment, "--fast-dir", fast]);
    let info = String::from_utf8_lossy(&out.stdout);
    assert!(info.contains("fast copy\tin use") && info.contains("digest\t"), "{info}");
    let ir = dir.path().join("ir.json");
    std::fs::write(&ir, r#"{"lit":"41424344"}"#).unwrap();
    let out = ursadb(&["select", "--fast-dir", fast, ir.to_str().unwrap(), segment]);
    assert!(out.status.success() && out.stdout == b"complete\ttrue\n7\n");
}
