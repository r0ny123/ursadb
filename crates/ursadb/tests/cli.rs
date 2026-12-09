//! Edges of the command line: help, version, lookups of one gram and fast copies.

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
    let built = ursadb(&["build", &segment, manifest.to_str().unwrap(), "--reference"]);
    assert!(built.status.success());
    segment
}

#[test]
fn dump_postings_refuses_a_gram_wider_than_its_kind() {
    let dir = tempfile::tempdir().unwrap();
    let segment = &abcd(dir.path());
    let out = ursadb(&["dump-postings", segment, "g4", "41424344"]);
    assert!(out.status.success() && out.stdout == b"41424344\t0\n");
    let out = ursadb(&["dump-postings", segment, "g3", "414243"]);
    assert!(out.status.success() && out.stdout == b"00414243\t0\n");
    let out = ursadb(&["dump-postings", segment, "g3", "41424344"]);
    assert!(!out.status.success() && out.stdout.is_empty());
    assert!(String::from_utf8_lossy(&out.stderr).contains("6 hex digits"));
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
    assert!(String::from_utf8_lossy(&out.stdout).contains("fast copy\tin use"));
    let ir = dir.path().join("ir.json");
    std::fs::write(&ir, r#"{"lit":"41424344"}"#).unwrap();
    let out = ursadb(&["select", "--fast-dir", fast, ir.to_str().unwrap(), segment]);
    assert!(out.status.success() && out.stdout == b"complete\ttrue\n7\n");
}
