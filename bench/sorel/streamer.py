"""Stream SOREL-20M binaries through a consumer command in disk-capped batches.

Each batch is downloaded and zlib-decompressed into <work-dir>/sorel-batch,
handed to the consumer, recorded in a SQLite ledger once the consumer exits 0,
and deleted. A restart after a crash skips keys recorded as done and redoes the
rest, so a batch whose consumer finished but whose commit was lost is delivered
again: consumers must be idempotent, keyed by sample SHA-256.
"""

from __future__ import annotations

import argparse
import email.utils
import fcntl
import gzip
import hashlib
import http.client
import os
import random
import re
import shlex
import shutil
import sqlite3
import subprocess
import sys
import threading
import time
import urllib.error
import urllib.request
import zlib
from collections import deque
from concurrent.futures import ThreadPoolExecutor, wait
from pathlib import Path

DEFAULT_BASE_URL = "https://sorel-20m.s3.amazonaws.com/09-DEC-2020/binaries/"
CHUNK = 64 * 1024
ATTEMPTS = 6
TIMEOUT = 60
RETRY_CODES = {408, 429, 500, 502, 503, 504}
SHA_RE = re.compile(r"[0-9a-f]{64}")


class Fatal(Exception):
    """Stops the run; keys not yet committed stay pending for a rerun."""


class Full(Exception):
    """Writing more would pass the disk cap while other downloads hold space."""


class Corrupt(Exception):
    """The decompressed bytes do not hash to the key."""


class NoDowngradeRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        if req.full_url.startswith("https:") and not newurl.startswith("https:"):
            raise Fatal(f"refusing redirect from https to {newurl}")
        return super().redirect_request(req, fp, code, msg, headers, newurl)


def log(msg: str) -> None:
    print(msg, file=sys.stderr, flush=True)


def parse_size(text: str) -> int:
    m = re.fullmatch(r"(\d+)\s*([kmgt]?)(i?b)?", text.strip().lower())
    if not m:
        raise argparse.ArgumentTypeError(f"bad size: {text!r}")
    return int(m[1]) * 1024 ** " kmgt".index(m[2] or " ")


def retry_after(value: str | None) -> float | None:
    if not value:
        return None
    try:
        seconds = float(value)
    except ValueError:
        try:
            seconds = email.utils.parsedate_to_datetime(value).timestamp() - time.time()
        except (TypeError, ValueError):
            return None
    return min(max(seconds, 0.0), 300.0)


def load_keys(path: Path, start: int, count: int | None) -> list[str]:
    opener = gzip.open if path.name.endswith(".gz") else open
    keys = []
    with opener(path, "rt") as f:
        for i, line in enumerate(f):
            if count is not None and i >= start + count:
                break
            if i < start or not line.strip():
                continue
            sha = line.split()[0].lower()
            if not SHA_RE.fullmatch(sha):
                raise Fatal(f"{path}:{i + 1}: not a sha256: {sha!r}")
            keys.append(sha)
    return list(dict.fromkeys(keys))


def open_ledger(path: Path) -> sqlite3.Connection:
    db = sqlite3.connect(path)
    db.execute("PRAGMA journal_mode=WAL")
    db.execute("PRAGMA synchronous=FULL")
    db.execute(
        "CREATE TABLE IF NOT EXISTS done"
        " (sha256 TEXT PRIMARY KEY, batch INTEGER NOT NULL, raw_bytes INTEGER NOT NULL)"
    )
    db.execute("CREATE TABLE IF NOT EXISTS missing (sha256 TEXT PRIMARY KEY)")
    db.commit()
    return db


def recorded(db: sqlite3.Connection, keys: list[str], table: str) -> set[str]:
    found: set[str] = set()
    for i in range(0, len(keys), 500):
        part = keys[i : i + 500]
        sql = f"SELECT sha256 FROM {table} WHERE sha256 IN ({','.join('?' * len(part))})"
        found.update(row[0] for row in db.execute(sql, part))
    return found


class Stager:
    """Downloads samples into one directory, sharing a byte cap between threads."""

    def __init__(self, base_url: str, cap: int) -> None:
        self.base = base_url if base_url.endswith("/") else base_url + "/"
        self.cap = cap
        self.used = 0
        self.dir = Path()
        self.lock = threading.Lock()
        self.opener = urllib.request.build_opener(NoDowngradeRedirect)

    def take(self, n: int, own: int, sha: str) -> None:
        with self.lock:
            if self.used + n > self.cap:
                if self.used == own:
                    raise Fatal(f"{sha}: sample is larger than --max-bytes")
                raise Full
            self.used += n

    def give(self, n: int) -> None:
        with self.lock:
            self.used -= n

    def fetch(self, sha: str) -> tuple[int, int] | None:
        """Return (compressed, raw) byte counts, or None if the key does not exist."""
        last = ""
        for attempt in range(ATTEMPTS):
            delay = None
            try:
                return self._download(sha)
            except urllib.error.HTTPError as e:
                e.close()
                if e.code == 404:
                    return None
                if e.code not in RETRY_CODES:
                    raise Fatal(f"{sha}: HTTP {e.code}") from None
                last = f"HTTP {e.code}"
                delay = retry_after(e.headers.get("Retry-After"))
            except (OSError, EOFError, zlib.error, http.client.HTTPException, Corrupt) as e:
                last = repr(e)
            if attempt + 1 < ATTEMPTS:
                if delay is None:
                    delay = min(30, 2**attempt) * random.uniform(0.5, 1)
                time.sleep(delay)
        raise Fatal(f"{sha}: giving up after {ATTEMPTS} attempts: {last}")

    def _download(self, sha: str) -> tuple[int, int]:
        part = self.dir / f"{sha}.part"
        comp = raw = 0
        try:
            with (
                self.opener.open(self.base + sha, timeout=TIMEOUT) as resp,
                open(os.open(part, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o400), "wb") as out,
            ):
                z, h = zlib.decompressobj(), hashlib.sha256()
                while not z.eof and (chunk := resp.read(CHUNK)):
                    comp += len(chunk)
                    data = z.decompress(chunk, CHUNK)
                    while data:
                        self.take(len(data), raw, sha)
                        raw += len(data)
                        h.update(data)
                        out.write(data)
                        data = z.decompress(z.unconsumed_tail, CHUNK)
                if not z.eof:
                    raise EOFError("truncated zlib stream")
                if h.hexdigest() != sha:
                    raise Corrupt("sha256 mismatch")
            part.rename(self.dir / sha)
        except BaseException:
            part.unlink(missing_ok=True)
            self.give(raw)
            raise
        return comp, raw


def consumer_argv(command: str, manifest: Path, batch_dir: Path, batch: int) -> list[str]:
    argv = shlex.split(command)
    if not argv:
        raise Fatal("--consumer is empty")
    explicit = any("{manifest}" in a or "{batch_dir}" in a for a in argv)
    subs = {"{manifest}": manifest, "{batch_dir}": batch_dir, "{batch_id}": batch}
    for old, new in subs.items():
        argv = [a.replace(old, str(new)) for a in argv]
    return argv if explicit else [*argv, str(manifest)]


def lock_work_dir(work: Path) -> int:
    work.mkdir(parents=True, exist_ok=True)
    fd = os.open(work / "sorel-batch.lock", os.O_RDWR | os.O_CREAT, 0o600)
    try:
        fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except BlockingIOError:
        log("waiting for another streamer or a leftover consumer on this work dir")
        fcntl.flock(fd, fcntl.LOCK_EX)
    return fd


def clear(path: Path) -> None:
    if path.is_symlink():
        raise Fatal(f"{path} is a symlink; refusing to delete it")
    if path.exists():
        shutil.rmtree(path)


def stream(args: argparse.Namespace) -> None:
    lock = lock_work_dir(args.work_dir)
    batch_dir = args.work_dir.absolute() / "sorel-batch"
    db = open_ledger(args.ledger)
    pool = ThreadPoolExecutor(args.threads)
    try:
        keys = load_keys(args.keys, args.start, args.count)
        skip = recorded(db, keys, "done") | recorded(db, keys, "missing")
        pending = deque(k for k in keys if k not in skip)
        log(f"{len(keys)} keys, {len(pending)} not yet done or missing")
        stager = Stager(args.base_url, args.max_bytes)
        batch = db.execute("SELECT coalesce(max(batch), 0) FROM done").fetchone()[0]
        solo = False  # after a batch where nothing fit, retry one sample at a time
        while pending:
            clear(batch_dir)
            batch_dir.mkdir(mode=0o700)
            stager.dir, stager.used = batch_dir, 0
            size = min(1 if solo else args.batch_size, len(pending))
            todo = [pending.popleft() for _ in range(size)]
            t0 = time.monotonic()
            futures = {sha: pool.submit(stager.fetch, sha) for sha in todo}
            wait(futures.values())
            got, retry, missing = [], [], []
            for sha, fut in futures.items():
                try:
                    res = fut.result()
                except Full:
                    retry.append(sha)
                    continue
                if res is None:
                    missing.append((sha,))
                else:
                    got.append((sha, *res))
            pending.extendleft(reversed(retry))
            if missing:
                with db:
                    db.executemany("INSERT OR IGNORE INTO missing VALUES (?)", missing)
                for (sha,) in missing:
                    log(f"missing (HTTP 404): {sha}")
            solo = not got
            if not got:
                continue
            batch += 1
            t1 = time.monotonic()
            manifest = batch_dir / "manifest.tsv"
            manifest.write_text("".join(f"{batch_dir / s}\t{s}\t{c}\t{r}\n" for s, c, r in got))
            env = dict(
                os.environ,
                SOREL_MANIFEST=str(manifest),
                SOREL_BATCH_DIR=str(batch_dir),
                SOREL_BATCH_ID=str(batch),
            )
            argv = consumer_argv(args.consumer, manifest, batch_dir, batch)
            # The consumer inherits the lock: a restart waits for an orphaned consumer.
            try:
                rc = subprocess.run(argv, env=env, pass_fds=(lock,), check=False).returncode
            except OSError as e:
                raise Fatal(f"cannot run consumer: {e}") from None
            if rc != 0:
                raise Fatal(f"consumer exited with status {rc} on batch {batch}")
            with db:
                db.executemany(
                    "INSERT OR IGNORE INTO done VALUES (?, ?, ?)",
                    [(s, batch, r) for s, _, r in got],
                )
            comp, raw = sum(g[1] for g in got) / 1e6, sum(g[2] for g in got) / 1e6
            log(
                f"batch {batch}: {len(got)} samples, {comp:.1f} MB compressed,"
                f" {raw:.1f} MB raw, download {comp / max(t1 - t0, 1e-6):.1f} MB/s,"
                f" consumer {time.monotonic() - t1:.1f} s, {len(pending)} left"
            )
        done, gone = recorded(db, keys, "done"), recorded(db, keys, "missing")
        log(f"finished: {len(done)} done, {len(gone)} missing (HTTP 404, see ledger)")
    finally:
        pool.shutdown(cancel_futures=True)
        clear(batch_dir)
        db.close()
        os.close(lock)


def main(argv: list[str] | None = None) -> int:
    p = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    add = p.add_argument
    add("--keys", type=Path, required=True, help="one sha256 per line, .gz ok")
    add("--start", type=int, default=0, help="first row of --keys to use")
    add("--count", type=int, default=None, help="number of rows to use")
    add("--base-url", default=DEFAULT_BASE_URL, help="http(s):// or file:// prefix")
    add("--work-dir", type=Path, required=True, help="gets sorel-batch{,.lock}")
    add("--ledger", type=Path, required=True, help="SQLite file of done keys")
    add("--consumer", required=True, help="run per batch without a shell")
    add("--batch-size", type=int, default=500)
    add("--max-bytes", type=parse_size, default="2GiB", help="disk cap, e.g. 2GiB")
    add("--threads", type=int, default=32)
    args = p.parse_args(argv)
    if args.start < 0 or min(args.batch_size, args.threads, args.max_bytes) < 1:
        p.error("--start must be >= 0; --batch-size, --threads and --max-bytes >= 1")
    try:
        stream(args)
    except Fatal as e:
        log(f"stopped: {e}")
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
