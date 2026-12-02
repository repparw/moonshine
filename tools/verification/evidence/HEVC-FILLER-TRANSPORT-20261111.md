Historical experiment report. Paths and source descriptions refer to the original experiment, not the current integration worktree. Raw artifacts: `/tmp/moonshine-filler-live`.

# Filler removal: a server-side transport optimization — 2026-11-11

**Result:** removing non-picture HEVC filler data improved frame delivery on constrained links without re-encoding. On the 20-Mbit test link, median received decode-unit rate rose from 44.86 to 60.14 per second, with median queue drops falling from 377 to zero. This does not solve the 4K120 encoder limit. It is a local experimental patch, not deployed or proposed as universally safe yet.

## Matched live-stream evidence

Five alternating pairs per link limit. Same executable, capture source, encoder CBR target, client, FEC/packetization configuration and timing; only the filler-filter environment flag differs. Workload: vkcube, 1920x1080 60 FPS HEVC, requested encoded bitrate 20 Mbps, 1024-byte requested packet size. Each native Moonlight client runs approximately 12 seconds. Rates count client-delivered compressed units in the preselected 4,000–11,000-ms interval; finite-window counting can report slightly above 60. These are not panel-presented or real-time software-decoded FPS.

| Private link cap | Baseline median units/s (range) | Filtered median units/s (range) | Baseline / filtered median qdisc drops |
|---|---:|---:|---:|
| 10 Mbit/s | 22.43 (22.29–22.43) | 38.71 (38.71–38.71) | 2,069 / 849 |
| 20 Mbit/s | 44.86 (41.57–44.86) | 60.14 (60.14–60.14) | 377 / 0 |

All 20 received streams were independently software-decoded with FFmpeg -xerror. All 8,540 received units produced matching decoded frame counts, without reported decoder errors. This checks the received prefix, not packets that were dropped or still queued when the session ended. Both streams overload the 10-Mbit link; that case remains unsuitable for playback. The 20-Mbit case fits useful video plus overhead after padding removal.

The link limiter is netem rate+1ms delay on loopback in a private network namespace. There is no configured random packet loss. Reported drops are queue overflow. The root qdisc affects all test traffic, including audio/control; packet counters and queued bytes are saved per run. Loopback segmentation/coalescing means qdisc packet counts are not an independent wire-packet loss measurement. Baseline requests 20 Mbps of encoded CBR payload *before* FEC/headers, deliberately exceeding a 20-Mbit total-link budget after overhead. The test demonstrates avoiding needless bandwidth demand; it does not compress meaningful picture data or make every oversubscribed workload fit.

Median client compressed-unit size on the moderate link was about 42,243 bytes baseline versus 24,195 filtered. Thus this moving-cube workload contains substantial filler too, not only the static encode probe. One captured host interval reported approximately 20 Mbps encoded output before filtering versus 11.4 Mbps after; neither number includes the complete on-wire overhead. Savings are content/encoder dependent and can disappear when meaningful video uses the entire target bitrate. On a sufficiently fast link no FPS gain is implied.

## Pixel-preservation proof and production applicability

The exact Rust filtering function was also applied to a recorded 720-frame CBR stream. Original and filtered versions decoded to identical per-frame pixel hashes. On a separate private control using the **released production executable** (/nix/store/0zqi13qddq2z7irqk8lf6bvxpbi9r6fc-moonshine-0.16.1/bin/moonshine), 70.32% of received bytes in that cube sample were filler. Removing filler from that recorded stream preserved decoded hashes for all 677 frames. This confirms the released binary emits the same avoidable data; it is not only a newer-library benchmark artifact. That percentage is not a claim about real games.

Production-control and static-probe trace headers show VPS/VUI timing-info flags unset. Filler removal should not be generalized blindly to streams with HRD/strict CBR timing contracts. AVC has synthetic module coverage only; live integration and pixel-hash checks here cover HEVC SDR. HDR/AV1/vendor-TV decoding and long-duration operation are not verified. AV1 is explicitly left unchanged. There was no loss of picture fidelity in the two bitstream-identity checks; live baseline/candidate source images were not frame-matched across separately rendered sessions.

## Patch and reproducibility

[experimental-filler.patch](/tmp/moonshine-filler-live/experimental-filler.patch) applies to /tmp/opencode/moonshine-perf commit e6dc0570f2eb5f4426f72bf9f8302813e010fcc2 (newer architecture, not the released production source). It removes only Annex-B AVC type 12 or HEVC type 38 before packetization, preserving all other units. Removal is in-place, without a new output allocation. MOONSHINE_EXPERIMENT_STRIP_FILLER presence enables it; default is unchanged. It remains a diagnostic flag, not a user-facing configuration design. Four native Rust tests cover mixed start codes, escaped payload, headers, short input and codec-specific type interpretation. Full isolated Release build and git apply --check passed.

Same measured binary SHA256 for both modes: 9e029be3a216834c7b577c895b9fe396c3e17e3c9a3593cb0847886436c1397e. Per-run host-witness.json records actual executable hash, process and cgroup. The opt-in filter is placed after the encode future resolves; it does not reduce VCN work. Its experimental placement precedes t_packet_ready, so host encode-wait telemetry includes filter CPU work and must not be interpreted as pure encode time. Before normal integration, cache the flag outside the frame loop and separate this CPU cost from encode-wait measurement.

Scripts reuse the existing private-manager host/client harness: compare.py (10-Mbit), compare-moderate.py (20-Mbit), run-headless.py, manager.py and workload.py. The receiver uses original upstream moonlight-common-c worker, not the rejected IDR limiter. Client data is collected through the full protocol/depacketizer path and decoded offline; no TV app or real-time display was used. Pairing is seeded in disposable state with an owned certificate, not tested through PIN UI. The inherited ADAPT=false input writes an unrecognized adapt_to_loss config field; this tested source has no such bitrate-adaptation implementation, so the field has no effect. Encoding target remains unchanged. Stopping the owned host with SIGINT may produce exit 1; successful delivery, clean decode, and matching configuration/queue evidence are required independently.

No production or primary-workspace tracked files were edited: source was exported into /tmp/moonshine-filler-host and built in /tmp/moonshine-filler-target. Both normal and experimental modes used that same binary. The production executable control also ran privately with its own state, ports and user manager. Production service, physical network shaping, Steam, game settings and TV were untouched. Production serverinfo remained FREE; final GPU power mode remained auto. No PR, merge or deployment was made.

Raw data: analysis.json, validated.json, summary.json, runs.json, moderate-runs.json; per-run client/host logs, received *.hevc, decode.log, qdisc counters and launch configuration. Existing source revision/dependency pins are in the exported Cargo.lock. The prototype needs an explicit HRD/codec contract and device coverage before default enablement; the measured transport result alone is not a release qualification.
