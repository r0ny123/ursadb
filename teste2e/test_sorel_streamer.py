import hashlib
import importlib
import os
import random
import sqlite3
import subprocess
import sys
import threading
import time
import urllib.request
import zlib
from contextlib import closing
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

import pytest

STREAMER = Path(__file__).resolve().parents[1] / "bench" / "sorel" / "streamer.py"
sys.path.insert(0, str(STREAMER.parent))
streamer = importlib.import_module("streamer")

# Consumer used by the tests: checks every sample, flags overlapping runs and
# redelivery of already committed keys, logs the keys, then lingers a little.
CONSUMER = r"""
import hashlib, os, sqlite3, sys, time
log, ledger, busy, linger, manifest = sys.argv[1:6]
rows = [line.split("\t") for line in open(manifest).read().splitlines()]
notes = []
try:
    os.close(os.open(busy, os.O_CREAT | os.O_EXCL))
except FileExistsError:
    notes.append("OVERLAP")
db = sqlite3.connect(ledger)
if db.execute("SELECT count(*) FROM sqlite_master WHERE name='done'").fetchone()[0]:
    for path, sha, _, _ in rows:
        if db.execute("SELECT 1 FROM done WHERE sha256=?", (sha,)).fetchone():
            notes.append("REDELIVERED " + sha)
db.close()
for path, sha, _, _ in rows:
    if hashlib.sha256(open(path, "rb").read()).hexdigest() != sha:
        notes.append("CORRUPT " + sha)
with open(log, "a") as f:
    f.write("".join(n + "\n" for n in notes) + "".join(r[1] + "\n" for r in rows))
time.sleep(float(linger))
os.unlink(busy)
"""


class Server(ThreadingHTTPServer):
    daemon_threads = True


@pytest.fixture
def server(monkeypatch):
    monkeypatch.setenv("no_proxy", "*")

    class Handler(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"  # keep-alive, like S3

        def do_GET(self):
            sha = self.path.rsplit("/", 1)[-1]
            body = srv.objects.get(sha, b"")
            if srv.flaky.get(sha, 0) > 0:
                srv.flaky[sha] -= 1
                self.send_response(503)
                self.send_header("Retry-After", "0")
                body = b""
            else:
                self.send_response(200 if sha in srv.objects else 404)
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, *args):
            pass

    srv = Server(("127.0.0.1", 0), Handler)
    srv.objects, srv.flaky = {}, {}
    srv.url = f"http://127.0.0.1:{srv.server_address[1]}/bin/"
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    yield srv
    srv.shutdown()
    srv.server_close()


def add_samples(srv, sizes):
    raws = [random.Random(i).randbytes(size) for i, size in enumerate(sizes)]
    srv.objects.update({hashlib.sha256(r).hexdigest(): zlib.compress(r) for r in raws})
    return [hashlib.sha256(r).hexdigest() for r in raws]


def setup(tmp_path, srv, keys, linger=0.0, **opts):
    (tmp_path / "keys.txt").write_text("".join(f"{k}\t1\n" for k in keys))
    (tmp_path / "consumer.py").write_text(CONSUMER)
    log, ledger, busy = (tmp_path / n for n in ("consumed.log", "ledger.db", "busy"))
    script = tmp_path / "consumer.py"
    opts = {
        "keys": tmp_path / "keys.txt",
        "base_url": srv.url,
        "work_dir": tmp_path / "work",
        "ledger": ledger,
        "consumer": f"{sys.executable} {script} {log} {ledger} {busy} {linger}",
        "batch_size": 5,
        "threads": 4,
        **opts,
    }
    return [a for k, v in opts.items() for a in ("--" + k.replace("_", "-"), str(v))]


def consumed(tmp_path):
    path = tmp_path / "consumed.log"
    return path.read_text().splitlines() if path.exists() else []


def table(tmp_path, name):
    with closing(sqlite3.connect(tmp_path / "ledger.db")) as db:
        return {r[0] for r in db.execute(f"SELECT sha256 FROM {name}")}


def test_kill_9_and_restart_loses_nothing(server, tmp_path):
    keys = add_samples(server, [random.Random(i).randint(1000, 20000) for i in range(60)])
    argv = setup(tmp_path, server, keys, linger=0.3, batch_size=6)
    cmd = [sys.executable, str(STREAMER), *argv]
    rng, waited = random.Random(1), 0
    for i in range(8):
        errfile = tmp_path / f"err{i}"
        with open(errfile, "w") as err:
            proc = subprocess.Popen(cmd, stderr=err)
            if i % 2:  # kill while a consumer is running, leaving it orphaned
                deadline = time.monotonic() + 10
                while not (tmp_path / "busy").exists() and proc.poll() is None:
                    assert time.monotonic() < deadline
                    time.sleep(0.005)
            else:
                time.sleep(rng.uniform(0.05, 0.6))
            proc.kill()
            proc.wait()
        waited += "waiting for another streamer" in errfile.read_text()
    assert subprocess.run(cmd, timeout=60, check=False).returncode == 0
    log = consumed(tmp_path)
    assert [line for line in log if not streamer.SHA_RE.fullmatch(line)] == []
    assert set(log) == set(keys) == table(tmp_path, "done")
    assert len(log) - len(keys) <= 8 * 6  # at most one batch redelivered per kill
    assert waited >= 1  # some restart had to wait for an orphaned consumer
    assert sorted(os.listdir(tmp_path / "work")) == ["sorel-batch.lock"]


def test_disk_cap_holds_including_partials(server, tmp_path, capsys):
    keys = add_samples(server, [random.Random(i).randint(30_000, 120_000) for i in range(40)])
    big = hashlib.sha256(bytes(1 << 20)).hexdigest()  # 1 MiB of zeros: over the cap
    server.objects[big] = zlib.compress(bytes(1 << 20))
    cap = 300_000
    argv = setup(tmp_path, server, [*keys, big], batch_size=10, threads=8, max_bytes=cap)
    peak, stop, batch = [0], threading.Event(), tmp_path / "work" / "sorel-batch"

    def watch():  # samples and partial downloads on disk, manifest excluded
        while not stop.is_set():
            try:
                files = [e for e in os.scandir(batch) if e.name != "manifest.tsv"]
                peak[0] = max(peak[0], sum(e.stat().st_size for e in files))
            except OSError:
                pass

    t = threading.Thread(target=watch)
    t.start()
    try:
        assert streamer.main(argv) == 1  # the oversized sample stops the run
    finally:
        stop.set()
        t.join()
    assert f"{big}: sample is larger than --max-bytes" in capsys.readouterr().err
    assert 0 < peak[0] <= cap
    assert table(tmp_path, "done") == set(keys)
    assert big not in table(tmp_path, "done") | table(tmp_path, "missing")


def test_no_connection_leak_across_batches(server, tmp_path):
    keys = add_samples(server, [2000] * 40)
    counts = tmp_path / "fds"
    # The consumer records how many fds the streamer (its parent) holds per batch.
    count_fds = f"sh -c 'ls /proc/$PPID/fd | wc -l >> {counts}'"
    argv = setup(tmp_path, server, keys, batch_size=1, consumer=count_fds)
    assert streamer.main(argv) == 0
    seen = [int(n) for n in counts.read_text().split()]
    assert len(seen) == 40 and max(seen) - min(seen) < 5
    assert len(table(tmp_path, "done")) == 40


def test_transient_failure_stops_run_and_rerun_retries(server, tmp_path, capsys):
    keys = add_samples(server, [3000] * 12)
    server.flaky[keys[3]] = 100
    argv = setup(tmp_path, server, keys + keys[:4])  # duplicates collapse
    assert streamer.main(argv) == 1
    assert "giving up" in capsys.readouterr().err
    assert keys[3] not in table(tmp_path, "done") | table(tmp_path, "missing")
    server.flaky[keys[3]] = 3  # recovers after three 503s with Retry-After: 0
    start = time.monotonic()
    assert streamer.main(argv) == 0
    assert time.monotonic() - start < 5
    log = consumed(tmp_path)
    assert table(tmp_path, "done") == set(keys) == set(log) and len(log) == len(keys)


def test_404_is_recorded_and_reported_not_done(server, tmp_path, capsys):
    keys = add_samples(server, [3000] * 4)
    absent = "ab" * 32
    argv = setup(tmp_path, server, [*keys, absent])
    for _ in range(2):
        assert streamer.main(argv) == 0
        assert "1 missing" in capsys.readouterr().err
    assert table(tmp_path, "missing") == {absent}
    assert table(tmp_path, "done") == set(keys)


def test_foreign_files_in_work_dir_survive(server, tmp_path):
    work = tmp_path / "work"
    (work / "sub").mkdir(parents=True)
    (work / "notes.txt").write_text("mine")
    (work / "sub" / "x").write_text("mine")
    argv = setup(tmp_path, server, add_samples(server, [3000] * 7))
    assert streamer.main(argv) == 0
    left = sorted(p.name for p in work.rglob("*"))
    assert left == ["notes.txt", "sorel-batch.lock", "sub", "x"]


def test_consumer_failure_removes_samples_and_keeps_keys_pending(server, tmp_path):
    argv = setup(tmp_path, server, add_samples(server, [3000] * 3), consumer="false")
    assert streamer.main(argv) == 1
    assert not (tmp_path / "work" / "sorel-batch").exists()
    assert table(tmp_path, "done") == set()


def test_missing_consumer_stops_cleanly(server, tmp_path, capsys):
    argv = setup(tmp_path, server, add_samples(server, [3000]), consumer="/nonexistent/consumer")
    assert streamer.main(argv) == 1
    assert "stopped: cannot run consumer" in capsys.readouterr().err


def test_content_must_match_its_sha256(server, tmp_path, monkeypatch, capsys):
    monkeypatch.setattr(streamer, "ATTEMPTS", 2)
    keys = add_samples(server, [3000])
    server.objects[keys[0]] = zlib.compress(b"something else")
    assert streamer.main(setup(tmp_path, server, keys)) == 1
    assert "sha256 mismatch" in capsys.readouterr().err
    assert table(tmp_path, "done") == set()


def test_https_to_http_redirect_is_refused():
    req = urllib.request.Request("https://example.invalid/a")
    handler = streamer.NoDowngradeRedirect()
    with pytest.raises(streamer.Fatal):
        handler.redirect_request(req, None, 302, "", {}, "http://example.invalid/b")
