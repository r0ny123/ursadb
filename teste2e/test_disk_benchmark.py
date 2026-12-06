import errno
import gzip
import json
import math
import os
import signal
import statistics
import subprocess
import sys
import time
from pathlib import Path
from types import SimpleNamespace

import pytest

from bench.disk import benchmark

BENCHMARK = Path(__file__).resolve().parents[1] / "bench" / "disk" / "benchmark.py"
pytestmark = pytest.mark.skipif(sys.platform != "linux", reason="requires Linux")


@pytest.mark.parametrize("with_sweep", [False, True], ids=["disk", "disk-and-sweep"])
def test_disk_benchmark(tmp_path, with_sweep):
    if with_sweep:
        yara_x = pytest.importorskip("yara_x")
        pytest.importorskip("backports.zstd")

    probe = tmp_path / "probe"
    probe.touch()
    try:
        os.close(os.open(probe, os.O_RDONLY | os.O_DIRECT))
    except OSError as error:
        if error.errno in (errno.EINVAL, errno.EOPNOTSUPP):
            pytest.skip(f"scratch filesystem does not support O_DIRECT: {error}")
        raise

    sizes = tmp_path / "sizes.gz"
    with gzip.open(sizes, "wt", encoding="ascii") as output:
        for number, size in enumerate((65, 8191, 16384, 104857), 1):
            output.write(f"{number:064x}\t{size}\n")
    report = tmp_path / "result.json"
    report.write_text("old report")
    command = [
        sys.executable,
        str(BENCHMARK),
        "--directory",
        str(tmp_path),
        "--output",
        str(report),
        "--sorel-sizes",
        str(sizes),
        "--size-mib",
        "2",
        "--random-reads",
        "64",
        "--sparse-count",
        "4",
        "--grams-per-query",
        "10",
        "--posting-list",
        "6:1024",
        "--posting-list",
        "2:81920",
        "--target-ms",
        "500",
    ]
    if with_sweep:
        pack = tmp_path / "pack.yarc"
        with pack.open("wb") as output:
            yara_x.compile(
                'rule marker { strings: $a = "marker" condition: $a }'
            ).serialize_into(output)
        (tmp_path / "sample").write_bytes(b"marker" * 4096)
        manifest = tmp_path / "files.txt"
        manifest.write_text("sample\n", encoding="ascii")
        command.extend(["--rules", str(pack), "--sweep-files", str(manifest)])

    result = subprocess.run(
        command, capture_output=True, text=True, timeout=30, check=False
    )
    assert result.returncode == 0, result.stderr
    data = json.loads(report.read_text(encoding="utf-8"))
    measurements = data["measurements"]
    assert set(measurements) == {
        "sequential_direct_qd1",
        "sequential_buffered",
        "random_4k_qd1",
        "random_4k_qd32",
        "posting_4k",
        "posting_16k",
        "posting_64k",
        "sparse_fetch",
    } | ({"sweep"} if with_sweep else set())
    assert measurements["sequential_direct_qd1"]["cache"] == "direct"
    assert measurements["sequential_buffered"]["cache"] == "scratch_file_evicted"
    assert "Only the scratch file was evicted" in result.stdout
    assert measurements["random_4k_qd32"]["details"]["queue_depth"] == 32
    for run in measurements["random_4k_qd32"]["runs"]:
        assert 0 < run["mean_in_flight"] <= 32
    for size in (4, 16, 64):
        assert (
            measurements[f"posting_{size}k"]["details"]["bytes_per_run"]
            == size * 1024 * 64
        )
    sparse = measurements["sparse_fetch"]
    assert sparse["cache"] == "scratch_file_evicted"
    assert sparse["details"]["bytes_per_run"] == 129497
    device = tmp_path.stat().st_dev
    storage = data["storage"]
    assert storage["major_minor"] == f"{os.major(device)}:{os.minor(device)}"
    assert storage["filesystem"] and storage["mount_source"]

    for name, measurement in measurements.items():
        assert len(measurement["runs"]) == 3
        for metric, median in measurement["median"].items():
            readings = [run[metric] for run in measurement["runs"]]
            assert median == statistics.median(readings) > 0
            spread = 100 * (max(readings) - min(readings)) / median
            assert measurement["spread_pct"][metric] == pytest.approx(spread)
            assert (metric in measurement["unstable_metrics"]) == (spread > 10)
        if measurement["unstable_metrics"]:
            assert any(
                line.startswith(name) and "spread >10%" in line
                for line in result.stdout.splitlines()
            )

    if with_sweep:
        sweep = measurements["sweep"]
        assert sweep["details"]["raw_bytes"] == 6 * 4096
        assert sweep["details"]["rules"] == 1
        assert sweep["details"]["warmup_passes"] == 1
        assert sweep["details"]["rule_matches"] == 1
        for run in sweep["runs"]:
            assert run["MBps_per_core_cpu"] == pytest.approx(
                6 * 4096 / 1e6 / run["cpu_s"]
            )

    projection = data["projection"]
    assert projection["grams_per_query"] == 10
    assert projection["posting_lists_per_segment"] == 8
    assert projection["requests_per_segment"] == 10
    assert projection["segments_per_disk"] == math.floor(
        500 / projection["ms_per_segment"]
    )
    sequential_MBps = measurements["sequential_direct_qd1"]["median"]["MBps"]
    expected_us = sum(
        count
        * max(
            measurements[f"posting_{size}k"]["median"]["p50_us"],
            size * 1024 / sequential_MBps,
        )
        for size, count in [(4, 6), (16, 2), (64, 2)]
    )
    assert projection["ms_per_segment"] == pytest.approx(expected_us / 1_000)
    assert (
        f"Projected segments per disk: {projection['segments_per_disk']}"
        in result.stdout
    )
    assert not list(tmp_path.glob("ursadb-disk-*"))


def test_buffered_pass_evicts_only_synced_scratch_file(tmp_path, monkeypatch):
    events = []
    path = tmp_path / "scratch"

    def fsync(fd):
        events.append(("sync", os.fstat(fd).st_ino))

    def advise(fd, offset, length, advice):
        assert (offset, length) == (0, 0)
        assert advice == os.POSIX_FADV_DONTNEED
        events.append(("evict", os.fstat(fd).st_ino))

    def read_pass(fd, *_args):
        events.append(("read", os.fstat(fd).st_ino))
        return {"MBps": 1.0}

    monkeypatch.setattr(os, "fsync", fsync)
    monkeypatch.setattr(os, "posix_fadvise", advise)
    monkeypatch.setattr(benchmark, "read_pass", read_pass)
    benchmark.fill_file(path, 1024)
    benchmark.measure_reads(path, [[(0, 1024)]] * 3, direct=False, latency=False)

    inode = path.stat().st_ino
    assert events == [(event, inode) for event in ["sync", *["evict", "read"] * 3]]


def test_posting_and_random_offsets_are_disjoint(tmp_path, monkeypatch):
    workloads = []
    sizes = tmp_path / "sizes.gz"
    with gzip.open(sizes, "wt") as output:
        output.write("0 1024\n")

    def measure_reads(_path, reads, *_args, **_kwargs):
        workloads.append(reads)
        return benchmark.aggregate([{"MBps": 1.0}], cache="direct")

    monkeypatch.setattr(benchmark, "measure_reads", measure_reads)
    monkeypatch.setattr(
        sys,
        "argv",
        [
            str(BENCHMARK),
            "--directory",
            str(tmp_path),
            "--output",
            str(tmp_path / "result.json"),
            "--size-mib",
            "1",
            "--sorel-sizes",
            str(sizes),
            "--sparse-count",
            "1",
        ],
    )
    benchmark.main()
    random_reads, random_qd32, posting_reads = workloads[2:5]
    assert random_reads == random_qd32
    assert {offset for batch in random_reads for offset, _ in batch}.isdisjoint(
        offset for batch in posting_reads for offset, _ in batch
    )


def test_projection_and_sparse_fetch_are_optional(tmp_path, monkeypatch):
    report = {}

    def write_report(_path, data):
        report.update(data)

    monkeypatch.setattr(benchmark, "write_report", write_report, raising=False)
    monkeypatch.setattr(
        benchmark,
        "measure_reads",
        lambda *_args, **_kwargs: benchmark.aggregate([{"MBps": 1.0}], cache="direct"),
    )
    monkeypatch.setattr(
        sys,
        "argv",
        [
            str(BENCHMARK),
            "--directory",
            str(tmp_path),
            "--size-mib",
            "1",
            "--output",
            str(tmp_path / "result.json"),
        ],
    )
    benchmark.main()
    assert "projection" not in report
    assert "sparse_fetch" not in report["measurements"]


def test_mean_in_flight_uses_request_durations(monkeypatch):
    times = iter([0, 10, 20, 30, 60, 100])
    monkeypatch.setattr(time, "perf_counter_ns", lambda: next(times))
    monkeypatch.setattr(os, "preadv", lambda _fd, views, _offset: len(views[0]))
    metrics = benchmark.read_pass(0, [(0, 4), (4, 4)], depth=1, latency=True)
    assert metrics["mean_in_flight"] == pytest.approx(0.4)


def test_projection_costs_lists_separately():
    posting = {
        size: benchmark.aggregate([{"p50_us": latency}], cache="direct")
        for size, latency in [(4, 20.0), (16, 60.0), (64, 120.0)]
    }
    projected = benchmark.projection(20, [(12, 4096), (2, 81920)], 1, posting, 1024)
    assert projected["requests_per_segment"] == 16
    assert projected["ms_per_segment"] == pytest.approx(0.6)
    assert projected["transfer_ms"] == pytest.approx(0.208)
    assert projected["request_latency_ms"] == pytest.approx(0.392)
    assert projected["segments_per_disk"] == 1


@pytest.mark.parametrize(
    ("options", "message"),
    [
        (["--grams-per-query", "2"], "must be given together"),
        (["--posting-list", "2:0"], "expected COUNT:BYTES"),
        (
            ["--grams-per-query", "1", "--posting-list", "2:512", "--target-ms", "10"],
            "posting-list count cannot exceed",
        ),
    ],
)
def test_projection_rejects_invalid_inputs(monkeypatch, capsys, options, message):
    monkeypatch.setattr(sys, "argv", [str(BENCHMARK), *options])
    with pytest.raises(SystemExit):
        benchmark.arguments()
    assert message in capsys.readouterr().err


def test_requires_python_311(monkeypatch, capsys):
    monkeypatch.setattr(sys, "argv", [str(BENCHMARK)])
    monkeypatch.setattr(sys, "version_info", (3, 10))
    with pytest.raises(SystemExit):
        benchmark.arguments()
    assert "requires Python 3.11" in capsys.readouterr().err


def test_rejects_scratch_file_larger_than_free_space(tmp_path, monkeypatch):
    monkeypatch.setattr(
        os, "statvfs", lambda _path: SimpleNamespace(f_bavail=1, f_frsize=4096)
    )
    monkeypatch.setattr(
        sys, "argv", [str(BENCHMARK), "--directory", str(tmp_path), "--size-mib", "1"]
    )
    with pytest.raises(ValueError, match="not enough free space"):
        benchmark.main()
    assert not list(tmp_path.glob("ursadb-disk-*"))


@pytest.mark.parametrize("kind", ["symlink", "fifo", "directory"])
def test_output_rejects_non_regular_files(tmp_path, kind):
    target = tmp_path / "target"
    target.write_text("keep me")
    output = tmp_path / "output"
    if kind == "symlink":
        output.symlink_to(target)
    elif kind == "fifo":
        os.mkfifo(output)
    else:
        output.mkdir()
    result = subprocess.run(
        [sys.executable, str(BENCHMARK), "--output", str(output), "--size-mib", "1"],
        capture_output=True,
        text=True,
        timeout=5,
        check=False,
    )
    assert result.returncode != 0
    assert "output must be a regular file" in result.stderr
    assert target.read_text() == "keep me"


@pytest.mark.parametrize("signum", [signal.SIGINT, signal.SIGTERM])
def test_signal_removes_scratch_file(tmp_path, signum):
    sizes = tmp_path / "sizes.gz"
    with gzip.open(sizes, "wt") as output:
        output.write("0 1024\n")
    command = [
        sys.executable,
        str(BENCHMARK),
        "--directory",
        str(tmp_path),
        "--output",
        str(tmp_path / "result.json"),
        "--size-mib",
        "64",
        "--sorel-sizes",
        str(sizes),
        "--sparse-count",
        "1",
    ]
    with subprocess.Popen(
        command, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE
    ) as process:
        try:
            deadline = time.monotonic() + 5
            while (
                not list(tmp_path.glob("ursadb-disk-*/data")) and process.poll() is None
            ):
                assert time.monotonic() < deadline, "scratch file was never created"
                time.sleep(0.001)
            assert process.poll() is None
            process.send_signal(signum)
            assert process.wait(timeout=5) == 128 + signum
        finally:
            if process.poll() is None:
                process.kill()
    assert not list(tmp_path.glob("ursadb-disk-*"))


def test_sweep_warms_up_before_timing(tmp_path, monkeypatch):
    yara_x = pytest.importorskip("yara_x")
    pytest.importorskip("backports.zstd")
    pack = tmp_path / "pack.yarc"
    with pack.open("wb") as output:
        yara_x.compile("rule match { condition: true }").serialize_into(output)
    (tmp_path / "sample").write_bytes(b"sample")
    manifest = tmp_path / "files.txt"
    manifest.write_text("sample\n")

    events = []
    scanner = yara_x.Scanner
    clock = time.process_time

    class Scanner:
        def __init__(self, rules):
            self.scanner = scanner(rules)

        def set_timeout(self, seconds):
            self.scanner.set_timeout(seconds)

        def scan(self, data):
            events.append("scan")
            return self.scanner.scan(data)

    def process_time():
        events.append("clock")
        return clock()

    monkeypatch.setattr(yara_x, "Scanner", Scanner)
    monkeypatch.setattr(time, "process_time", process_time)
    benchmark.sweep(pack, manifest)
    assert events == ["scan", *["clock", "scan", "clock"] * 3]
