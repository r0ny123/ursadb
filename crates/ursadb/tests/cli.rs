//! Edges of the command line: help, version and lookups of one gram.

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

#[test]
fn dump_postings_refuses_a_gram_wider_than_its_kind() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("file");
    std::fs::write(&file, b"ABCD").unwrap();
    let manifest = dir.path().join("manifest");
    std::fs::write(&manifest, format!("7\t{}\n", file.display())).unwrap();
    let segment = dir.path().join("segment");
    let segment = segment.to_str().unwrap();
    let built = ursadb(&["build", segment, manifest.to_str().unwrap(), "--reference"]);
    assert!(built.status.success());

    let out = ursadb(&["dump-postings", segment, "g4", "41424344"]);
    assert!(out.status.success() && out.stdout == b"41424344\t0\n");
    let out = ursadb(&["dump-postings", segment, "g3", "414243"]);
    assert!(out.status.success() && out.stdout == b"00414243\t0\n");
    let out = ursadb(&["dump-postings", segment, "g3", "41424344"]);
    assert!(!out.status.success() && out.stdout.is_empty());
    assert!(String::from_utf8_lossy(&out.stderr).contains("6 hex digits"));
}
