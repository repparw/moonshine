---
name: verify-moonshine-tv
description: "Run fork-local, opt-in real Moonlight/webOS TV integration checks for Moonshine, including guarded app launch, host/client evidence collection and cleanup. Use only for TV client and display validation."
---

# Verify Moonshine to a physical LG/webOS TV

Use only in the `repparw/moonshine` fork and only when the TV's operator has authorized control. This is deliberately separate from the upstream-portable `verify-moonshine` skill: a server-only `moonshine-bench` run cannot prove real-client decode, HDR output or display latency.

Read [the TV verification README](../../../tools/tv/README.md) and the source for the *installed* Moonlight/webOS version. Never assume its app ID or launch behavior from upstream's development head.

## Launch and doctor

From the repo root, run `python3 tools/tv/verify_tv.py plan` with the paired host UUID, installed Moonlight app ID, device alias and advertised host application ID. `plan` is offline and shows the command it would run.

Use `python3 tools/tv/verify_tv.py doctor --device <alias> --app-id <app-id>` to query running apps through `ares-launch`. If Moonlight is already running, do not interrupt it. If TV access is not authorized or any identifier is unknown, stop with a concrete blocker.

`start ... --confirm --out <empty-folder>`, `run ... --confirm`, and the authorized game benchmark can request a launch. They refuse to start a second Moonlight when the first is listed as running. The CLI response is not proof of a started video stream.

## Repeatable game measurements

For an already configured Sekiro profile, use `python3 tools/tv/benchmark_sekiro.py --profile <private-profile.json> --no-hdr --confirm`. Read the README's benchmark section for settings and evidence. This command handles direct Steam launch, checkpoint verification, camera motion, per-game frame logging, client statistics, normal UI stop, and restoration. Reuse the existing local profile and checkpoint rather than rediscovering device identifiers or rebuilding this workflow. Physical TV use still requires authorization.

The complete SDR workflow has passed repeated LG C3 runs, including automatic cleanup. An interrupted run also restored settings. PASS means the harness collected valid evidence and cleaned up; inspect actual game and received frame rates, source resolution and TV HDR state before making performance claims. Physical 120 Hz presentation remains unverified.

## Drive

Pair host and TV once through the supported Moonlight UI; do not programmatically alter credentials. Create a controlled, identifiable Moonshine streaming application if the intended test workload does not already exist.

For each test, name the host SHA, TV's Moonlight version, codec, bitrate, 4K/1440p mode, HDR/SDR state, and actual render source. Start the client with the guarded helper, then observe the actual video stream and run the test for the intended duration. Never infer decode/display success from an app-launch exit code or a server-side frame count.

When diagnosing the 4K60 HDR shortfall, collect Moonshine per-frame latency and the Moonlight on-screen statistics for matching intervals. Compare baseline and candidate with interleaved runs and equivalent workload/settings. Name the resource that limits FPS before claiming a speedup.

## Evidence

Save `tools/tv` helper's `report.json` and `ares-launch.log`; collect the running-app listing via `collect`. Independently capture client streaming statistics and host logs, with timestamps and source commit.

A live HDR pass requires observing actual HDR content and client/TV HDR operation, not merely setting `--hdr` on the host. A real stream must show video decoding and sustained frame delivery; launch success alone is classified **unverified**.

## Cleanup

Use the shared `tools/tv/tv_state.py` guard around authorized verification, not ad hoc mute commands. `run` and the game benchmark record the original power, mute, and volume before muting. They restore the original mute state without changing volume and leave an initially on TV on. An `ACTIVE` Home screensaver is an on-state, not standby. Sleeping, screen-off, or unknown power state is refused; no implicit wake or power-off is implemented. Never equate unreachable SSH with power-off.

If a previous run left a pending state journal, inspect ownership and use the `restore-state` command printed in its `next_action`. Do not start another run or delete the journal to bypass recovery. Hard process kills cannot execute cleanup; the journal must remain recoverable. Restoration is a separate cleanup action, so an unrelated settings or logging failure cannot skip it.

Stop the test from Moonlight's normal UI, only after confirming that the session still belongs to the test. Never use a broad `pkill`, close an unrelated TV app, modify persistent TV settings or power-cycle the TV as part of automated cleanup.

Keep the evidence under `target/tv-verification/` after the app stops. If the app remains in an unknown state, record this and ask for an operator to inspect it instead of forcing termination.

Every handoff report must state what the operator should do with it: finish a named recovery action, review evidence for a specific decision, or take no action. Collection alone never justifies merging a performance change.

## Helper tests and maintenance

```sh
python3 -m unittest discover -s tools/tv -p 'test_*.py'
```

These exercise command safety, host checks, settings editing, frame-log validation and refusal to control changed sessions. Installed-client parameterized launch and the SDR benchmark lifecycle have been tested on the LG C3. If the installed Moonlight client differs from the source or verified UI, update the helper only after checking the observed behavior.
