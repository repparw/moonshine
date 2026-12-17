---
name: verify-moonshine
description: "Verify Moonshine's Linux host capture, conversion, hardware encoding or HDR session mode with the local benchmark. Client playback needs separate evidence."
---

# Verify host video

Use the [harness prerequisites](../../../tools/verification/README.md) and select a case from the [feature map](features/README.md). Work from the checkout root. Get the operator's permission before using a GPU occupied by a game or stream.

## Run one case

On Nix, enter `nix develop` and keep the build, doctor and smoke run inside that shell for the runtime libraries and renderer. Elsewhere provide the documented Linux dependencies. Build with `cargo build --release -p moonshine-tools`. Before each smoke run, check readiness with the same application and executable paths as the run.

```sh
python3 tools/verification/verify_video.py doctor
```

Stop if the doctor fails. Resolve missing binaries, render-node access or a busy loopback port without elevating the benchmark or terminating another session. Only an actual encode establishes codec support.

Do not start a smoke run while a stream is using loopback UDP port 47998. Run the selected smoke case from the feature map. Use `--min-fps` only with a baseline for this workload and hardware.

## Decide what passed

Require exit zero, `verdict` equal to `PASS`, positive `results.frames` in `report.json`, and a matching completed session in `moonshine-bench.log`. Retain both files under the reported output path, including failed attempts. Record the revision, workload, codec, resolution, HDR setting, frame count, throughput and available timing samples. Missing samples or zero samples give no encode duration.

A smoke pass establishes host encoding. For a performance claim, compare matched, interleaved runs and identify the limiter. Use `benchmark-checklist` when available. An HDR session using an SDR source cannot establish actual HDR output. Leave network delivery, client decode and display unverified without separate client observations.

The harness owns its process group. After a timeout, inspect any remaining external processes by identity. Never kill by name. For harness changes, run `python3 -m unittest discover -s tools/verification -p 'test_*.py'`. These tests exercise the helper without a GPU.
