Historical experiment report; closed for this objective on 2026-11-13. Raw artifacts: `/tmp/moonshine-radv-no-filler`.

# RADV filler experiment — 2026-11-11

Verdict: disabling firmware filler is not equivalent to stripping filler after encoding. It eliminates filler NALs but changes encoded pictures and decoded pixels. On the moving synthetic input, total output remains near the CBR target; post-encode stripping saves substantially more bytes while preserving the stock decoded picture.

## Matched build

Installed-at-start Mesa derivation: `/nix/store/902xzvz0ibwa0dcxz51c0qgpbnjz3m4m-mesa-26.2.6.drv`. Exact source: `/nix/store/d2rgqwzd20s2xl78c9fymhdgpnx3xjhp-source`. Build uses that derivation's dependency environment and Meson flags, GCC 16.2.0, LLVM 21.1.8, plain build type with wrapper-provided -O2 and hardening. Only RADV's library target was compiled. The packaged OpenCL patch was applied. Configure prefix is local and no install/fixup phase was run. Both custom variants use the same build directory/configuration; the candidate rebuild changes only `enabled_filler_data = 1` to `0`. HRD enforcement remains 1 and frame skipping remains 0. See disable-filler.patch, installed-attrs.json, flags.sh, build.sh, configure.log, build-*.log and driver-sha256.txt.

Subprocess-only VK_DRIVER_FILES selects absolute ICD manifests. Stock/no-filler libraries were independently witnessed in process maps. No global driver deployment, TV control, production service mutation or PR was performed. The installed-driver control produces byte-identical output to the custom stock driver on the fixed source.

## Fixed-source screen and repeated timing

HEVC 3840x2160, configured 120 FPS, 20 Mbps CBR, low latency, infinite GOP, 8 ms virtual buffer, depth 2. Preloaded static I420 source; 720 encoded frames, first 120 excluded from timing. Five alternating stock/candidate runs; existing rc_probe reused unchanged. Each variant's output repeats byte-for-byte across its five runs.

| Case | Whole stream bytes / 720 frames | Frames with different decoded pixels vs stock |
|---|---:|---:|
| Stock | 14,980,022 | 0 |
| Stock + existing Rust filter | 174,250 | 0 |
| Driver filler disabled | 165,540 | 718 |

All files decode without FFmpeg -xerror failures. See validation.json, nal-results.json and pixel-comparison.json. Independent source PSNR: stock 48.101250 dB; driver-disabled 48.097336 dB. This tiny static-pattern difference is not a perceptual quality conclusion.

Stock median throughput 100.621 FPS (100.407–100.801); disabled 101.050 FPS (100.931–101.367). GPU encode p50 medians 8.749 and 8.731 ms. Background browser video decoding was active in every run, recorded in probe-results.json. These are configuration-dependent observations, not equal-picture speedups or idle-GPU ceilings. Host pipeline waits include background contention. Kernel journal captured after these probes reports no relevant VCN faults, resets or timeouts; probe logs show no warnings/errors. No validation-layer coverage is claimed.

## Moving-source functional checks

Deterministic 12-phase preloaded pattern, 1920x1080 at configured 60 FPS, 20 Mbps CBR, GOP 60, 240 frames per stream. One functional run per bit depth and driver, plus filtering the same stock bitstream. This is synthetic moving texture, not a game benchmark. Fresh encoder processes exercise creation and periodic IDRs; not a real-client reconnect test.

| Input | Stock bytes | Post-filter bytes | Driver-disabled bytes | Changed decoded frames: filter / driver |
|---|---:|---:|---:|---:|
| 8-bit SDR | 9,980,311 | 4,861,365 | 9,860,314 | 0 / 239 of 240 |
| 10-bit PQ/BT.2020 | 9,980,315 | 4,811,113 | 9,902,351 | 0 / 239 of 240 |

All six streams independently software-decode to 240 frames without errors. Main10 profile, 10-bit pixel format, limited range, PQ transfer and BT.2020 metadata are retained in both approaches. The probe does not inject HDR mastering/content-light SEI and does not establish HDR display correctness. See functional-validation.json and functional/* logs, framemd5 and captured bitstreams. radv_filler_probe.rs and run-functional.py reproduce the source and configuration.

Interpretation: the firmware setting affects picture generation/rate control. In these moving tests it replaces most padding with picture bytes, leaving total output close to the requested bitrate. Exact internal firmware accounting is not established. This may change quality; neither a general improvement nor regression is proven. It does not reproduce post-filter bandwidth savings at unchanged pixels.

## Network attempt and environment change

The existing isolated namespace/private-manager harness was reused under live/. One stock session completed; the next readiness check failed because production stopped answering. The sweep stopped immediately. Production subsequently returned with a different Moonshine store path (`kmrg1i9...`) and Mesa store path (`4viqn5...`). These changes were external to this experiment. No restart or corrective production action was taken. This is an incomplete three-way network comparison; no network performance conclusion is drawn from it. Existing five-pair filter evidence remains separately preserved at /tmp/moonshine-filler-live/RESULTS.md.

## Decision

Preserve both prototypes; do not deploy or open a production PR. The one-line RADV change is not a drop-in, picture-preserving replacement for the Moonshine filter. Continue compatibility work on post-encode stripping if bandwidth reduction at fixed picture data is the objective. A driver option may still be useful, but needs a separate rate-control/quality contract. LG C3 sustained SDR/HDR playback, realistic games, HDR SEI handling, reconnects and general HRD compatibility remain unverified. Physical-TV testing needs a current authorized window.

AMD documents filler enable and HRD enforcement separately: https://github.com/GPUOpen-LibrariesAndSDKs/AMF/blob/master/amf/doc/AMF_Video_Encode_HEVC_API.md . This supports the experimental distinction, not proof that all RADV/decoder timing combinations are safe.
