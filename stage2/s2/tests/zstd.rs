//! Samples stored as zstd frames index as the bytes they hold.

use std::path::Path;
use std::process::{Command, Output};

fn build(segment: &Path, manifest: &Path, reference: bool) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_s2"));
    command.arg("build").arg(segment).arg(manifest);
    if reference {
        command.arg("--reference");
    }
    command.output().unwrap()
}

/// Lists `files` in a manifest and builds it with both builders.
fn segments(dir: &Path, name: &str, files: &[(String, Vec<u8>)]) -> Vec<Output> {
    let mut manifest = String::new();
    for (i, (file, data)) in files.iter().enumerate() {
        let path = dir.join(format!("{name}-{file}"));
        std::fs::write(&path, data).unwrap();
        manifest += &format!("{}\t{}\n", 500 + i, path.display());
    }
    let list = dir.join(format!("{name}.manifest"));
    std::fs::write(&list, manifest).unwrap();
    [false, true]
        .into_iter()
        .map(|reference| build(&dir.join(format!("{name}-{reference}.s2seg")), &list, reference))
        .collect()
}

#[test]
fn stored_samples_build_the_segment_of_their_raw_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let text: Vec<u8> = (0..300_000u32).flat_map(|i| (i % 251).to_le_bytes()).collect();
    let contents = [Vec::new(), b"x".to_vec(), b"some text, some more text".repeat(999), text];
    let raw: Vec<_> =
        contents.iter().enumerate().map(|(i, c)| (i.to_string(), c.clone())).collect();
    let packed: Vec<_> = contents
        .iter()
        .enumerate()
        .map(|(i, c)| {
            // The last one as two frames, as a streaming writer may leave it.
            let (head, tail) = c.split_at(if i == 3 { c.len() / 3 } else { c.len() });
            let mut frames = zstd::encode_all(head, 3).unwrap();
            if !tail.is_empty() {
                frames.extend(zstd::encode_all(tail, 3).unwrap());
            }
            (format!("{i}.zst"), frames)
        })
        .collect();
    let expected = segments(dir.path(), "raw", &raw);
    let found = segments(dir.path(), "packed", &packed);
    for reference in [false, true] {
        assert!(expected[reference as usize].status.success());
        assert!(found[reference as usize].status.success());
        let read = |name: &str| {
            std::fs::read(dir.path().join(format!("{name}-{reference}.s2seg"))).unwrap()
        };
        assert_eq!(read("raw"), read("packed"));
    }
}

#[test]
fn a_damaged_stored_sample_fails_the_build() {
    let dir = tempfile::tempdir().unwrap();
    let frame = zstd::encode_all(&b"some text, some more text".repeat(999)[..], 3).unwrap();
    let mut unframed = frame.clone();
    unframed[0] ^= 0xff;
    // A header claiming 5 GiB of content, then one raw byte.
    let mut huge = vec![0x28, 0xb5, 0x2f, 0xfd, 0xe0];
    huge.extend((5u64 << 30).to_le_bytes());
    huge.extend([9, 0, 0, b'x']);
    let cases = [
        ("empty", Vec::new()),
        ("short", frame[..frame.len() - 4].to_vec()),
        ("unframed", unframed),
        ("huge", huge),
    ];
    for (name, data) in cases {
        for built in segments(dir.path(), name, &[("0.zst".into(), data.clone())]) {
            assert!(!built.status.success(), "{name}");
        }
    }
}
