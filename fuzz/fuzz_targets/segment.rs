//! Opens arbitrary bytes as a segment and reads everything it can.
//!
//! A damaged segment must come out as an error, never a panic, a hang or
//! a read outside the map. The harness recomputes the checksums so damage
//! gets past them and into the decoders. When `verify` accepts a segment,
//! every lookup has to return what the cursor walk returned.
#![no_main]

use libfuzzer_sys::fuzz_target;
use ursadb_core::{select, Kind, Query, Segment};
use std::io::Write;
use std::time::{Duration, Instant};

fuzz_target!(|data: &[u8]| {
    let mut data = data.to_vec();
    reseal(&mut data);
    let mut file = tempfile::NamedTempFile::new().unwrap();
    file.write_all(&data).unwrap();
    let Ok(segment) = Segment::open(file.path()) else {
        return;
    };
    let verified = segment.verify().is_ok();
    for id in 0..segment.file_count().min(64) {
        let _ = segment.size(id);
        let _ = segment.file_id(id);
    }
    for kind in Kind::ALL {
        let Ok(mut cursor) = segment.cursor(kind) else {
            continue;
        };
        for _ in 0..256 {
            let Ok(Some((gram, postings))) = cursor.next() else {
                break;
            };
            let walked = postings.to_vec();
            let found = segment.postings(kind, gram);
            if verified {
                let found = found.unwrap().map(|list| list.to_vec().unwrap());
                assert_eq!(found, Some(walked.unwrap()), "{kind:?} {gram:08x}");
            }
        }
    }
    let all = Query::from_json(r#""all""#).unwrap();
    let deadline = Some(Instant::now() + Duration::from_secs(1));
    let _ = select(&[&segment], &all, deadline);
});

fn u64_at(bytes: &[u8], at: usize) -> usize {
    u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap()) as usize
}

/// Recomputes the section and header checksums, where the header is whole.
fn reseal(bytes: &mut [u8]) {
    if bytes.len() < 12 {
        return;
    }
    let header_len = 32 + 24 * u16::from_le_bytes([bytes[10], bytes[11]]) as usize + 8;
    if bytes.len() < header_len {
        return;
    }
    for entry in (32..header_len - 8).step_by(24) {
        let (offset, len) = (u64_at(bytes, entry + 8), u64_at(bytes, entry + 16));
        if let Some(section) = offset.checked_add(len).and_then(|end| bytes.get(offset..end)) {
            let crc = crc32c::crc32c(section);
            bytes[entry + 4..entry + 8].copy_from_slice(&crc.to_le_bytes());
        }
    }
    let crc = crc32c::crc32c(&bytes[..header_len - 4]);
    bytes[header_len - 4..header_len].copy_from_slice(&crc.to_le_bytes());
}
