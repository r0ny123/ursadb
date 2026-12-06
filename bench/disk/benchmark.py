"""Measure local disk reads and a single-core YARA-X sweep on Linux."""

import argparse
import gzip
import json
import math
import mmap
import os
import random
import re
import signal
import stat
import statistics
import sys
import tempfile
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from threading import Barrier
from typing import TypedDict

KIB = 1024
MIB = KIB * KIB
ALIGNMENT = 4 * KIB
POSTING_KIB = (4, 16, 64)
REPEATS = 3
SPREAD_LIMIT_PCT = 10

Reads = list[tuple[int, int]]  # (offset in bytes, length in bytes)


class Measurement(TypedDict):
    runs: list[dict[str, float]]
    median: dict[str, float]
    spread_pct: dict[str, float]
    unstable_metrics: list[str]
    cache: str
    details: dict[str, object]


def sparse_reads(source: Path, count: int, file_bytes: int, seed: int) -> Reads:
    sizes = []
    with gzip.open(source, "rt", encoding="ascii") as rows:
        for number, row in enumerate(rows, 1):
            fields = row.split()
            if len(fields) != 2 or not fields[1].isdecimal() or int(fields[1]) <= 0:
                raise ValueError(
                    f"{source}:{number}: expected a hash and a positive byte size"
                )
            sizes.append(int(fields[1]))
    if count > len(sizes):
        raise ValueError(
            f"requested {count} SOREL files but the size list has {len(sizes)}"
        )

    rng = random.Random(seed)
    sampled = rng.sample(sizes, count)
    blocks = [(size + ALIGNMENT - 1) // ALIGNMENT for size in sampled]
    free_blocks = file_bytes // ALIGNMENT - sum(blocks)
    if free_blocks < 0:
        raise ValueError(
            "sampled SOREL files do not fit; reduce --sparse-count or increase --size-mib"
        )

    # Sorted cuts place non-overlapping files at random offsets in the extent.
    gaps = sorted(rng.randrange(free_blocks + 1) for _ in sampled)
    reads = []
    used = 0
    for size, length, gap in zip(sampled, blocks, gaps):
        reads.append(((used + gap) * ALIGNMENT, size))
        used += length
    rng.shuffle(reads)
    return reads


def fill_file(path: Path, size: int) -> None:
    with path.open("wb") as target:
        for offset in range(0, size, 4 * MIB):
            target.write(os.urandom(min(4 * MIB, size - offset)))
        target.flush()
        os.fsync(target.fileno())


def read_pass(fd: int, reads: Reads, depth: int, latency: bool) -> dict[str, float]:
    block = max(size for _, size in reads)
    ready = Barrier(depth)

    def worker(batch: Reads) -> tuple[int, int, list[int]]:
        try:
            with mmap.mmap(-1, block) as buffer, memoryview(buffer) as view:
                ready.wait()
                latencies = []
                start = time.perf_counter_ns()
                for offset, size in batch:
                    before = time.perf_counter_ns() if latency else 0
                    received = os.preadv(fd, [view[:size]], offset)
                    if latency:
                        latencies.append(time.perf_counter_ns() - before)
                    if received != size:
                        raise OSError(
                            f"short read at {offset}: got {received}, expected {size} bytes"
                        )
                return start, time.perf_counter_ns(), latencies
        except BaseException:
            ready.abort()
            raise

    if depth == 1:
        results = [worker(reads)]
    else:
        with ThreadPoolExecutor(max_workers=depth) as pool:
            try:
                futures = [
                    pool.submit(worker, reads[lane::depth]) for lane in range(depth)
                ]
                results = [future.result() for future in futures]
            finally:
                ready.abort()

    ns = max(stop for _, stop, _ in results) - min(start for start, _, _ in results)
    metrics = {"MBps": sum(size for _, size in reads) * 1_000 / ns}
    if latency:
        ordered = sorted(value for _, _, latencies in results for value in latencies)
        metrics.update(
            IOPS=len(reads) * 1e9 / ns,
            p50_us=ordered[math.ceil(0.50 * len(ordered)) - 1] / 1_000,
            p99_us=ordered[math.ceil(0.99 * len(ordered)) - 1] / 1_000,
            mean_in_flight=sum(ordered) / ns,
        )
    return metrics


def aggregate(
    runs: list[dict[str, float]], cache: str, **details: object
) -> Measurement:
    medians = {key: statistics.median(run[key] for run in runs) for key in runs[0]}
    spreads = {
        key: 100
        * (max(run[key] for run in runs) - min(run[key] for run in runs))
        / value
        for key, value in medians.items()
    }
    return {
        "runs": runs,
        "median": medians,
        "spread_pct": spreads,
        "unstable_metrics": [
            key for key, spread in spreads.items() if spread > SPREAD_LIMIT_PCT
        ],
        "cache": cache,
        "details": details,
    }


def measure_reads(
    path: Path,
    reads: list[Reads],
    depth: int = 1,
    *,
    direct: bool = True,
    latency: bool = True,
) -> Measurement:
    fd = os.open(path, os.O_RDONLY | (os.O_DIRECT if direct else 0))
    runs = []
    try:
        if not direct and latency:
            os.posix_fadvise(fd, 0, 0, os.POSIX_FADV_RANDOM)
        for batch in reads:
            if not direct:
                os.posix_fadvise(fd, 0, 0, os.POSIX_FADV_DONTNEED)
            runs.append(read_pass(fd, batch, depth, latency))
    finally:
        os.close(fd)

    return aggregate(
        runs,
        cache="direct" if direct else "scratch_file_evicted",
        queue_depth=depth,
        operations_per_run=len(reads[0]),
        bytes_per_run=sum(size for _, size in reads[0]),
    )


def random_reads(
    file_bytes: int,
    size: int,
    count: int,
    seed: str,
    *,
    offset: int = 0,
    stride: int = ALIGNMENT,
) -> list[Reads]:
    rng = random.Random(seed)
    offsets = range(offset, file_bytes - size + 1, stride)
    return [[(rng.choice(offsets), size) for _ in range(count)] for _ in range(REPEATS)]


def sweep(rules_path: Path, manifest: Path) -> Measurement:
    try:
        import yara_x
        from backports import zstd
    except ImportError as error:
        raise ValueError(
            "install yara-x and backports.zstd to run the sweep"
        ) from error

    with rules_path.open("rb") as pack:
        rules = yara_x.Rules.deserialize_from(pack)
    rules_count = sum(1 for _ in rules)
    if not rules_count:
        raise ValueError("the compiled sweep pack contains no rules")

    affinity = os.sched_getaffinity(0)
    cpu = min(affinity)
    os.sched_setaffinity(0, {cpu})
    try:
        encoded = []
        raw_bytes = 0
        for line in manifest.read_bytes().splitlines():
            if line:
                data = (manifest.parent / os.fsdecode(line)).read_bytes()
                encoded.append(zstd.compress(data, level=3))
                raw_bytes += len(data)
        if not raw_bytes:
            raise ValueError("the sweep file set must contain at least one byte")

        scanner = yara_x.Scanner(rules)
        scanner.set_timeout(600)
        rule_matches = sum(
            len(scanner.scan(zstd.decompress(frame)).matching_rules)
            for frame in encoded
        )
        runs = []
        for _ in range(REPEATS):
            wall_start = time.perf_counter()
            cpu_start = time.process_time()
            for frame in encoded:
                scanner.scan(zstd.decompress(frame))
            cpu_s = time.process_time() - cpu_start
            wall_s = time.perf_counter() - wall_start
            runs.append(
                {
                    "cpu_s": cpu_s,
                    "wall_s": wall_s,
                    "MBps_per_core_cpu": raw_bytes / 1e6 / cpu_s,
                    "MBps_per_core_wall": raw_bytes / 1e6 / wall_s,
                }
            )
    finally:
        os.sched_setaffinity(0, affinity)

    return aggregate(
        runs,
        cache="memory",
        cpu=cpu,
        files=len(encoded),
        rules=rules_count,
        rule_matches=rule_matches,
        warmup_passes=1,
        raw_bytes=raw_bytes,
        zstd_bytes=sum(map(len, encoded)),
        zstd_level=3,
    )


def projection(
    grams_per_query: int,
    posting_lists: list[tuple[int, int]],
    target_ms: float,
    posting: dict[int, Measurement],
    sequential_MBps: float,
) -> dict[str, object]:
    requests = dict.fromkeys(POSTING_KIB, 0)
    max_request = POSTING_KIB[-1] * KIB
    for count, size in posting_lists:
        full, tail = divmod(size, max_request)
        requests[POSTING_KIB[-1]] += count * full
        if tail:
            bucket = next(kib for kib in POSTING_KIB if tail <= kib * KIB)
            requests[bucket] += count

    latencies = {size: rate["median"]["p50_us"] for size, rate in posting.items()}
    transfer_us = 0.0
    request_us = 0.0
    for size, count in requests.items():
        per_request_transfer_us = size * KIB / sequential_MBps
        transfer_us += count * per_request_transfer_us
        # The measured latency already includes transfer time.
        request_us += count * max(0, latencies[size] - per_request_transfer_us)
    segment_ms = (request_us + transfer_us) / 1_000
    return {
        "segments_per_disk": math.floor(target_ms / segment_ms),
        "ms_per_segment": segment_ms,
        "request_latency_ms": request_us / 1_000,
        "transfer_ms": transfer_us / 1_000,
        "grams_per_query": grams_per_query,
        "posting_lists_per_segment": sum(count for count, _ in posting_lists),
        "posting_lists": [
            {"count": count, "bytes": size} for count, size in posting_lists
        ],
        "requests_per_segment": sum(requests.values()),
        "requests_by_kib": requests,
        "target_ms": target_ms,
        "measured_posting_p50_us_by_kib": latencies,
        "measured_sequential_MBps": sequential_MBps,
    }


def posting_list(value: str) -> tuple[int, int]:
    try:
        count, size = map(int, value.split(":"))
        if count > 0 and size > 0:
            return count, size
    except ValueError:
        pass
    raise argparse.ArgumentTypeError("expected COUNT:BYTES with positive integers")


def storage_details(directory: Path) -> dict[str, str | None]:
    directory = directory.resolve(strict=True)
    device = directory.stat().st_dev
    major_minor = f"{os.major(device)}:{os.minor(device)}"
    mount = Path("/")
    filesystem = source = None
    for line in (
        Path("/proc/self/mountinfo").read_text(errors="surrogateescape").splitlines()
    ):
        fields = line.split()
        if fields[2] != major_minor:
            continue
        mountpoint = Path(unescape_mount_field(fields[4]))
        if directory.is_relative_to(mountpoint) and len(mountpoint.parts) >= len(
            mount.parts
        ):
            mount = mountpoint
            separator = fields.index("-")
            filesystem, source = fields[separator + 1 : separator + 3]

    block_device = Path("/sys/dev/block") / major_minor
    return {
        "major_minor": major_minor,
        "filesystem": filesystem,
        "mount_source": unescape_mount_field(source) if source is not None else None,
        "mount_point": str(mount) if filesystem is not None else None,
        "block_device": block_device.resolve().name if block_device.exists() else None,
    }


def unescape_mount_field(value: str) -> str:
    return re.sub(r"\\([0-7]{3})", lambda match: chr(int(match[1], 8)), value)


def check_output(path: Path) -> None:
    try:
        mode = path.lstat().st_mode
    except FileNotFoundError:
        return
    if not stat.S_ISREG(mode):
        raise ValueError(f"output must be a regular file: {path}")


def write_report(path: Path, report: dict[str, object]) -> None:
    payload = json.dumps(report, indent=2) + "\n"
    fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_NOFOLLOW | os.O_NONBLOCK, 0o666)
    with os.fdopen(fd, "w", encoding="utf-8") as output:
        if not stat.S_ISREG(os.fstat(output.fileno()).st_mode):
            raise ValueError(f"output must be a regular file: {path}")
        output.truncate(0)
        output.write(payload)


def arguments() -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.ArgumentDefaultsHelpFormatter
    )
    parser.add_argument(
        "--sorel-sizes",
        type=Path,
        help="gzip text file with SHA-256 and size columns for optional sparse fetch",
    )
    parser.add_argument(
        "--directory",
        type=Path,
        default=Path.cwd(),
        help="directory on the filesystem to measure",
    )
    parser.add_argument(
        "--output",
        type=Path,
        default=Path("disk-benchmark.json"),
        help="JSON output path",
    )
    parser.add_argument(
        "--size-mib",
        type=int,
        default=1024,
        help="scratch file size in MiB, at most 2048",
    )
    parser.add_argument(
        "--random-reads",
        type=int,
        default=16384,
        help="requests per random or posting workload",
    )
    parser.add_argument(
        "--sparse-count",
        type=int,
        default=256,
        help="number of whole files sampled for sparse fetch",
    )
    parser.add_argument(
        "--seed",
        type=int,
        default=12,
        help="seed for sampling, layout and random offsets",
    )
    parser.add_argument(
        "--rules", type=Path, help="compiled YARA-X pack for the optional sweep"
    )
    parser.add_argument(
        "--sweep-files", type=Path, help="manifest of raw sweep paths, one per line"
    )
    parser.add_argument(
        "--grams-per-query",
        type=int,
        help="number of distinct grams demanded by the query",
    )
    parser.add_argument(
        "--posting-list",
        type=posting_list,
        action="append",
        metavar="COUNT:BYTES",
        help="posting lists of a given byte size touched in one segment; repeat for each size",
    )
    parser.add_argument(
        "--target-ms",
        type=float,
        help="time budget for one cold query in milliseconds",
    )
    args = parser.parse_args()
    if sys.platform != "linux":
        parser.error("this benchmark requires Linux")
    if sys.version_info < (3, 11):
        parser.error("this benchmark requires Python 3.11 or later")
    if (
        not 1 <= args.size_mib <= 2048
        or args.random_reads < 32
        or args.sparse_count < 1
    ):
        parser.error(
            "use 1–2048 MiB, at least 32 random reads and at least one sparse file"
        )
    if (args.rules is None) != (args.sweep_files is None):
        parser.error("--rules and --sweep-files must be given together")
    projection_args = (args.grams_per_query, args.posting_list, args.target_ms)
    if any(value is not None for value in projection_args):
        if any(value is None for value in projection_args):
            parser.error(
                "--grams-per-query, --posting-list and --target-ms must be given together"
            )
        if sum(count for count, _ in args.posting_list) > args.grams_per_query:
            parser.error("posting-list count cannot exceed the query's gram count")
        if not math.isfinite(args.target_ms) or args.target_ms <= 0:
            parser.error("--target-ms must be positive and finite")
    return args


def main() -> None:
    args = arguments()
    check_output(args.output)
    file_bytes = args.size_mib * MIB
    space = os.statvfs(args.directory)
    if file_bytes > space.f_bavail * space.f_frsize:
        raise ValueError(
            "not enough free space for the scratch file; reduce --size-mib"
        )
    storage = storage_details(args.directory)
    load_start = os.getloadavg()
    sparse = (
        sparse_reads(args.sorel_sizes, args.sparse_count, file_bytes, args.seed)
        if args.sorel_sizes is not None
        else None
    )
    sequential = [(offset, MIB) for offset in range(0, file_bytes, MIB)]
    # Interleave random and posting blocks so the 4 KiB workloads never share offsets.
    random_4k = random_reads(
        file_bytes,
        ALIGNMENT,
        args.random_reads,
        f"{args.seed}:random",
        stride=2 * ALIGNMENT,
    )
    rates: dict[str, Measurement] = {}
    posting: dict[int, Measurement] = {}
    with tempfile.TemporaryDirectory(prefix="ursadb-disk-", dir=args.directory) as tmp:
        path = Path(tmp) / "data"
        fill_file(path, file_bytes)
        rates["sequential_direct_qd1"] = measure_reads(
            path, [sequential] * REPEATS, latency=False
        )
        rates["sequential_buffered"] = measure_reads(
            path, [sequential] * REPEATS, direct=False, latency=False
        )
        for depth in (1, 32):
            rates[f"random_4k_qd{depth}"] = measure_reads(path, random_4k, depth)
        for size in POSTING_KIB:
            offset, stride = (ALIGNMENT, 2 * ALIGNMENT) if size == 4 else (0, ALIGNMENT)
            batches = random_reads(
                file_bytes,
                size * KIB,
                args.random_reads,
                f"{args.seed}:posting:{size}",
                offset=offset,
                stride=stride,
            )
            posting[size] = rates[f"posting_{size}k"] = measure_reads(path, batches)
        if sparse is not None:
            rates["sparse_fetch"] = measure_reads(
                path, [sparse] * REPEATS, direct=False
            )
    if args.rules is not None:
        rates["sweep"] = sweep(args.rules, args.sweep_files)

    cache_note = (
        "Only the scratch file was evicted from the Linux page cache. "
        "Device and hypervisor caches can still affect reads."
    )
    report: dict[str, object] = {
        "file_bytes": file_bytes,
        "storage": storage,
        "cache_note": cache_note,
        "seed": args.seed,
        "load_avg_start": load_start,
        "load_avg_end": os.getloadavg(),
        "spread_limit_pct": SPREAD_LIMIT_PCT,
        "measurements": rates,
    }
    projected = None
    if args.posting_list is not None:
        projected = projection(
            args.grams_per_query,
            args.posting_list,
            args.target_ms,
            posting,
            rates["sequential_direct_qd1"]["median"]["MBps"],
        )
        report["projection"] = projected
    write_report(args.output, report)
    print(cache_note)
    for name, result in rates.items():
        metrics = ", ".join(
            f"{key} {value:.2f}" for key, value in result["median"].items()
        )
        unstable = ", ".join(result["unstable_metrics"])
        flag = f" [spread >{SPREAD_LIMIT_PCT}%: {unstable}]" if unstable else ""
        print(f"{name} ({result['cache']}): {metrics}{flag}")
    if projected is not None:
        print(
            f"Projected segments per disk: {projected['segments_per_disk']} ({projected['ms_per_segment']:.2f} ms/segment)"
        )
    print(f"JSON: {args.output}")


def exit_on_signal(signum: int, _frame: object) -> None:
    sys.exit(128 + signum)


if __name__ == "__main__":
    try:
        signal.signal(signal.SIGINT, exit_on_signal)
        signal.signal(signal.SIGTERM, exit_on_signal)
        main()
    except (OSError, ValueError) as error:
        sys.exit(f"benchmark: {error}")
