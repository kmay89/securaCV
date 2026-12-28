# Demo: end-to-end witness loop

## Purpose

The demo exercises a complete, local witness loop: synthetic frames/events are
recorded, the log and vault are sealed, an export bundle is produced, and the
results are verified. It is meant as a stable “hello world” path for the
Privacy Witness Kernel without changing any invariants.

## Commands

1) Run the demo:

```bash
cargo run --bin demo
```

2) Verify the log independently:

```bash
cargo run --bin log_verify -- --db demo_witness.db
```

The kernel keys its database from the device seed. The demo writes its seed
(a fixed one, in `src/bin/demo.rs`; nothing secret) to
`demo_witness.ed25519.seed` beside the database, where `witnessd` keeps a
device's, and `log_verify` and `export_verify` open the log with it. A seed
file beside the database opens it and nothing more: the verdict reads
`SELF-CONSISTENT, IDENTITY UNVERIFIED` until a key is pinned from outside
(`docs/operator_guide.md`).

The demo can be run again in the same directory: it adds to the same log,
writes the bundle again and seals one more frame, under a vault envelope of
its own.

## Real input (file or RTSP)

Use these when you want to drive the demo from a real video source.

**Local file ingest (requires `ingest-file-ffmpeg` feature):**

```bash
cargo run --features ingest-file-ffmpeg --bin demo -- \
  --file /path/to/video.mp4
```

**RTSP ingest (requires `rtsp-gstreamer` or `rtsp-ffmpeg` feature):**

```bash
cargo run --features rtsp-gstreamer --bin demo -- \
  --rtsp rtsp://user:pass@camera.example/stream
```

3) Optional (not needed for the demo): export from the DB with `export_events`.
The ruleset has to be the demo's, or the kernel refuses to read old events
under a new one (Invariant VI); the seed file beside the database supplies
the key:

```bash
cargo run --bin export_events -- \
  --db-path demo_witness.db \
  --ruleset-id ruleset:demo \
  --self-export \
  --output demo_out/self_export.json
```

`--self-export` is the owner's own export, authorized by holding the device
seed. An export for someone else takes `--break-glass-token <file>` in its
place, from the policy → request → approve → authorize flow in
`docs/operator_guide.md`.

## Tract backend demo (ONNX, optional)

The tract backend requires a **local** ONNX model and a build with the
`backend-tract` feature enabled.

1) Fetch the recommended model (Apache-2.0 licensed, small/CPU-friendly). This downloads and
   SHA-256-verifies it into `vendor/models/`:

```bash
bash scripts/fetch_detection_model.sh
```

2) Run the demo with the tract backend:

```bash
cargo run --features backend-tract --bin demo -- \
  --detector-backend tract \
  --tract-model vendor/models/tinyyolov2-8.onnx
```

**Exact CLI fields required for tract in the demo:**

- `--detector-backend tract` (select the backend)
- `--tract-model <path>` (local ONNX model path)
- **Input size**: the demo feeds frames at **320x320**; the model must accept
  `1x3x320x320` RGB inputs.
- **Thresholds**: the tract backend uses a fixed confidence threshold of **0.5**
  (not configurable via CLI today).

## Expected artifacts

After a successful run you should see:

- `./demo_witness.db` (sealed log + receipts)
- `./demo_witness.ed25519.seed` (the demo's device seed, mode 0600; it opens
  the log for the verify commands)
- `./vault/envelopes/` (or your `--vault` path)
- `./demo_out/export_bundle.json` (export bundle)

Example summary output (values may vary):

```
demo summary:
  input: synthetic (stub://demo)
  frames processed: 50
  candidates produced: 49
  events written: 49
  log db: demo_witness.db
  device seed file: demo_witness.ed25519.seed
  vault path: vault/envelopes
  export bundle: demo_out/export_bundle.json
  verify: OK
```

## Tamper test (manual)

1. Run the demo once to generate artifacts.
2. Flip a byte in the export bundle:

```bash
python - <<'PY'
from pathlib import Path
path = Path("demo_out/export_bundle.json")
data = bytearray(path.read_bytes())
data[len(data) // 2] ^= 0xFF
path.write_bytes(data)
print("tampered", path)
PY
```

3. Re-run the demo in verify-only mode (no new events):

```bash
cargo run --bin demo -- --seconds 0 --fps 1
```

The demo should report `verify: FAIL` and exit non-zero.

## Troubleshooting

- If you see permission errors, choose a writable `--vault` or `--out` path.
- If verification fails unexpectedly, ensure you are using the original
  `demo_out/export_bundle.json` and `demo_witness.db` from the same run.
- If `demo_out/export_bundle.json` is missing, rerun the demo to regenerate it.
- If you need deterministic artifacts for debugging, pass `--seed`. One
  directory holds one seed: a run under another `--seed` is refused and names
  the two files to remove (`demo_witness.db`, `demo_witness.ed25519.seed`).
- For real RTSP streams, ensure GStreamer dependencies are installed and use the
  `rtsp-gstreamer` feature (see README).
