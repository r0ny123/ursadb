# SOREL-20M streamer

`streamer.py` streams zlib-compressed SOREL-20M binaries through a consumer command in batches, so a corpus far larger than the disk can be processed on a small machine. Python 3.11+, standard library only. Samples are written as read-only bytes and never executed.

```sh
python3 bench/sorel/streamer.py \
  --keys sorel_keys.txt.gz --start 0 --count 20000 \
  --work-dir /dev/shm/sorel --ledger sorel-ledger.sqlite \
  --max-bytes 2GiB --batch-size 500 --threads 32 \
  --consumer 'my-indexer --files {manifest}'
```

Each batch is decompressed into `<work-dir>/sorel-batch/`, then the consumer runs (without a shell) with the manifest path appended, unless the command uses `{manifest}` or `{batch_dir}`. The manifest has one `<path>\t<sha256>\t<compressed bytes>\t<raw bytes>` row per sample; `SOREL_MANIFEST`, `SOREL_BATCH_DIR` and `SOREL_BATCH_ID` are also set. When the consumer exits 0 the keys are committed to the ledger and the batch is deleted. Nothing else in `--work-dir` is touched apart from the `sorel-batch.lock` file. SOREL-20M samples are disarmed (their PE headers were changed), so a sample's bytes do not hash to its key; the key is the sha256 of the original file.

After a crash or `kill -9`, rerun the same command: keys already done are skipped and the rest are fetched again. A batch whose consumer finished but was not yet committed is delivered again, so consumers must be idempotent and should deduplicate by SHA-256 (batch ids and contents can differ between runs). The consumer inherits the lock, so a restart waits for a consumer left over from a killed run, and a second streamer on the same work dir waits for the first to finish.

The lock is held through an inherited file descriptor, so a consumer must not exit before its own children, nor leave daemons running that keep inherited descriptors open. The selected keys are held in memory, so run very large ranges in chunks with `--start` and `--count`.

A key that returns 404 is recorded in the ledger's `missing` table and reported. Any other error that persists through retries, or a failing consumer, stops the run with exit status 1 and leaves the keys pending for the next run. `--max-bytes` caps the sample bytes on disk, partial downloads included; a sample larger than the cap stops the run. Each sample's SHA-256 is checked against its key, and a mismatch is retried like a network error. The usual `HTTPS_PROXY` and `NO_PROXY` variables are honoured, and redirects from https to http are refused.
