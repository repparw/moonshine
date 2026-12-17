# Choose a host encode case

After a successful doctor check, run `python3 tools/verification/verify_video.py smoke` with the flags for one row. Keep the same shell and rendering workload. Use a separate output directory for each case.

| Claim | Smoke flags | Evidence and limit |
| --- | --- | --- |
| SDR H.264 | `--codec h264` | The compositor, capture and encoder complete frames. Local UDP sends do not establish client delivery. |
| HEVC or AV1 | `--codec hevc` or `--codec av1` | Each requested codec must initialize and complete frames. Record unsupported hardware separately from a reproduced regression. Never substitute another codec for a failed one. |
| HDR session mode | `--codec hevc --resolution 3840x2160 --fps 60 --bitrate 150000000 --hdr` | The host accepts HDR mode and encodes frames. The default `vkcube` workload is ordinarily SDR. This cannot establish PQ/BT.2020 pixels, metadata delivery or display behavior. |

For every row apply the [host verdict and evidence requirements](../SKILL.md#decide-what-passed). A synthetic host run leaves pairing, audio, input, client decoding, latency and display unverified.
