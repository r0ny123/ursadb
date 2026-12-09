//! Samples stored as zstd frames index as the bytes they hold.

use std::path::Path;
use std::process::{Command, Output};

/// `data` as one checksummed zstd frame.
fn frame(data: &[u8]) -> Vec<u8> {
    let mut encoder = zstd::Encoder::new(Vec::new(), 3).unwrap();
    encoder.include_checksum(true).unwrap();
    std::io::Write::write_all(&mut encoder, data).unwrap();
    encoder.finish().unwrap()
}

/// Writes `files` (name, content, stored), lists them in a manifest and
/// builds it with both builders.
fn segments(dir: &Path, name: &str, files: &[(&str, Vec<u8>, bool)]) -> Vec<Output> {
    let mut manifest = String::new();
    for (i, (file, data, stored)) in files.iter().enumerate() {
        let path = dir.join(format!("{name}-{file}"));
        std::fs::write(&path, data).unwrap();
        let marker = if *stored { ":zstd" } else { "" };
        manifest += &format!("{}{marker}\t{}\n", 500 + i, path.display());
    }
    let list = dir.join(format!("{name}.manifest"));
    std::fs::write(&list, manifest).unwrap();
    [false, true]
        .into_iter()
        .map(|reference| {
            let mut command = Command::new(env!("CARGO_BIN_EXE_ursadb"));
            command.arg("build").arg(dir.join(format!("{name}-{reference}.seg"))).arg(&list);
            if reference {
                command.arg("--reference");
            }
            command.output().unwrap()
        })
        .collect()
}

fn same_segments(dir: &Path, expected: &[(&str, Vec<u8>, bool)], found: &[(&str, Vec<u8>, bool)]) {
    for built in
        segments(dir, "expected", expected).into_iter().chain(segments(dir, "found", found))
    {
        assert!(built.status.success(), "{}", String::from_utf8_lossy(&built.stderr));
    }
    for reference in [false, true] {
        let read = |name: &str| std::fs::read(dir.join(format!("{name}-{reference}.seg"))).unwrap();
        assert_eq!(read("expected"), read("found"));
    }
}

#[test]
fn stored_samples_build_the_segment_of_their_raw_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let text: Vec<u8> = (0..300_000u32).flat_map(|i| (i % 251).to_le_bytes()).collect();
    let contents = [Vec::new(), b"x".to_vec(), b"some text, some more text".repeat(999), text];
    let names = ["0", "1", "2", "3"];
    let raw: Vec<_> = names.iter().zip(&contents).map(|(n, c)| (*n, c.clone(), false)).collect();
    let stored: Vec<_> = names
        .iter()
        .zip(&contents)
        .map(|(n, c)| {
            // The last one as two frames, as a streaming writer may leave it.
            let (head, tail) = c.split_at(if *n == "3" { c.len() / 3 } else { c.len() });
            let mut frames = frame(head);
            if !tail.is_empty() {
                frames.extend(frame(tail));
            }
            (*n, frames, true)
        })
        .collect();
    same_segments(dir.path(), &raw, &stored);
}

#[test]
fn an_unmarked_zstd_file_is_a_raw_file() {
    let dir = tempfile::tempdir().unwrap();
    let packed = frame(b"some text, some more text");
    same_segments(dir.path(), &[("a", packed.clone(), false)], &[("a.zst", packed, false)]);
}

#[test]
fn a_damaged_stored_sample_fails_the_build() {
    let dir = tempfile::tempdir().unwrap();
    let data = b"some text, some more text".repeat(999);
    let good = frame(&data);
    let mut checksum = good.clone();
    *checksum.last_mut().unwrap() ^= 0xff;
    let mut unframed = good.clone();
    unframed[0] ^= 0xff;
    // A header claiming 5 GiB of content, then one raw byte.
    let mut huge = vec![0x28, 0xb5, 0x2f, 0xfd, 0xe4];
    huge.extend((5u64 << 30).to_le_bytes());
    huge.extend([9, 0, 0, b'x']);
    let cases = [
        ("empty", Vec::new()),
        ("short", good[..good.len() - 8].to_vec()),
        ("trailing", [good.clone(), good[..3].to_vec()].concat()),
        ("checksum", checksum),
        ("unchecked", zstd::encode_all(&data[..], 3).unwrap()),
        ("unframed", unframed),
        ("huge", huge),
    ];
    for (name, data) in cases {
        for built in segments(dir.path(), name, &[("0", data.clone(), true)]) {
            assert!(!built.status.success(), "{name}");
        }
    }
}

/// Builds `ranges` (offset, length) of the pack at `pack` with both builders.
fn pack_segments(dir: &Path, name: &str, pack: &Path, ranges: &[(usize, usize)]) -> Vec<Output> {
    let mut manifest = String::new();
    for (i, (offset, len)) in ranges.iter().enumerate() {
        manifest += &format!("{}:zstd@{offset}+{len}\t{}\n", 500 + i, pack.display());
    }
    let list = dir.join(format!("{name}.manifest"));
    std::fs::write(&list, manifest).unwrap();
    [false, true]
        .into_iter()
        .map(|reference| {
            let mut command = Command::new(env!("CARGO_BIN_EXE_ursadb"));
            command.arg("build").arg(dir.join(format!("{name}-{reference}.seg"))).arg(&list);
            if reference {
                command.arg("--reference");
            }
            command.output().unwrap()
        })
        .collect()
}

#[test]
fn packed_samples_build_the_segment_of_their_raw_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let contents = [b"x".to_vec(), b"some text, some more text".repeat(999), b"tail".repeat(5000)];
    let raw: Vec<_> =
        ["0", "1", "2"].iter().zip(&contents).map(|(n, c)| (*n, c.clone(), false)).collect();
    for built in segments(dir.path(), "raw", &raw) {
        assert!(built.status.success(), "{}", String::from_utf8_lossy(&built.stderr));
    }
    // Junk between the samples, and the last one as two frames.
    let (mut pack, mut ranges) = (b"junk".to_vec(), Vec::new());
    for (i, data) in contents.iter().enumerate() {
        let mut frames = frame(data);
        if i == 2 {
            frames = [frame(&data[..7]), frame(&data[7..])].concat();
        }
        ranges.push((pack.len(), frames.len()));
        pack.extend(frames);
        pack.extend(b"junk");
    }
    let path = dir.path().join("samples.pack");
    std::fs::write(&path, &pack).unwrap();
    for built in pack_segments(dir.path(), "pack", &path, &ranges) {
        assert!(built.status.success(), "{}", String::from_utf8_lossy(&built.stderr));
    }
    for reference in [false, true] {
        let read =
            |name: &str| std::fs::read(dir.path().join(format!("{name}-{reference}.seg"))).unwrap();
        assert_eq!(read("raw"), read("pack"));
    }
    // A range that is off by a byte either way fails, naming the range.
    let (offset, len) = ranges[1];
    for (name, bad) in
        [("short", (offset, len - 1)), ("long", (offset, len + 1)), ("off", (offset + 1, len))]
    {
        for built in pack_segments(dir.path(), name, &path, &[ranges[0], bad]) {
            assert!(!built.status.success(), "{name}");
            let stderr = String::from_utf8_lossy(&built.stderr);
            assert!(
                stderr.contains(&format!("samples.pack@{}+{}: ", bad.0, bad.1)),
                "{name}: {stderr}"
            );
        }
    }
}
