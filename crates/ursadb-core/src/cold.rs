//! Whether queries wait for the disk. That is only a hint for when to read
//! ahead and overlap; it never changes results.

#[cfg(target_os = "linux")]
use std::sync::atomic::{AtomicU8, Ordering};

/// How many fault-free queries in a row turn the cold read path off again.
#[cfg(target_os = "linux")]
const COLD_QUERIES: u8 = 8;

/// Queries left before this process stops treating segment reads as cold.
/// Kept per process, not per segment, so segments opened for each query
/// (ursadb with paths) still settle once the page cache is warm. A new process
/// starts cold.
#[cfg(target_os = "linux")]
static COLD_QUERIES_LEFT: AtomicU8 = AtomicU8::new(COLD_QUERIES);

#[cfg(target_os = "linux")]
fn major_faults() -> Option<libc::c_long> {
    let mut usage = std::mem::MaybeUninit::<libc::rusage>::uninit();
    // SAFETY: getrusage fills the structure on success.
    unsafe {
        (libc::getrusage(libc::RUSAGE_THREAD, usage.as_mut_ptr()) == 0)
            .then(|| usage.assume_init().ru_majflt)
    }
}

/// Whether a recent query in this process read segment pages from disk.
pub(crate) fn recent_disk_reads() -> bool {
    #[cfg(target_os = "linux")]
    return COLD_QUERIES_LEFT.load(Ordering::Relaxed) > 0;
    #[cfg(not(target_os = "linux"))]
    true
}

/// Runs `read` and reports whether the calling thread took a major fault.
pub(crate) fn observe_reads<T>(read: impl FnOnce() -> T) -> (T, bool) {
    #[cfg(target_os = "linux")]
    let before = major_faults();
    let result = read();
    #[cfg(target_os = "linux")]
    let faulted = matches!((before, major_faults()), (Some(b), Some(a)) if a > b);
    #[cfg(not(target_os = "linux"))]
    let faulted = false;
    (result, faulted)
}

/// Records one query: a major fault keeps the cold path on for the next
/// [`COLD_QUERIES`] queries, so a short cached lookup does not reset it.
pub(crate) fn note_query(faulted: bool) {
    #[cfg(target_os = "linux")]
    if faulted {
        COLD_QUERIES_LEFT.store(COLD_QUERIES, Ordering::Relaxed);
    } else {
        let _ = COLD_QUERIES_LEFT
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |left| left.checked_sub(1));
    }
    #[cfg(not(target_os = "linux"))]
    let _ = faulted;
}
