---
name: verify-moonshine-tv
description: "Plan or verify Moonlight playback on a physical webOS TV in the Moonshine fork. Require operator authorization before any device contact."
---

# Verify playback on webOS

For host-only work use [verify-moonshine](../verify-moonshine/SKILL.md). For a real client, read the [TV prerequisites and commands](../../../tools/tv/README.md). Work from the checkout root. Confirm the installed Moonlight version, device alias, app ID, paired host UUID and advertised host application ID. Keep pairing in the supported UI.

## Choose the operation

- **Offline.** Use `python3 tools/tv/verify_tv.py plan` with the documented identifiers to inspect the launch payload. Run `python3 -m unittest discover -s tools/tv -p 'test_*.py'` to exercise the guards without a TV.
- **Authorized inspection.** Use `doctor` for running apps or `collect` for a listing in the evidence directory. If Moonlight is active, leave it alone.
- **Authorized playback test.** Reserve the TV with the operator. Follow [the bounded run procedure](../../../tools/tv/README.md#run-a-bounded-observation) with a new, nonexistent output directory. Verify the actual client settings, host PID, journal unit and paired host identity before setting the confirmation flags. Prefer `run` for the state guard and timed samples. Bare `start` only requests a launch.

The guard requires an idle TV on Home and a free host. An active screensaver still counts as powered on. Respect refusals. Never infer power state from unreachable SSH, wake the TV, change persistent settings or bypass the guard. After a launch timeout check for an existing session before any retry.

## Inspect evidence and restore state

Exit zero from `run` establishes collection and audio restoration. To verify playback, match timestamped host logs to independent client evidence of sustained decoding and display. Record revision, workload, codec, bitrate, resolution, FPS and drops. For HDR, establish HDR source content and actual client and TV HDR operation. For a performance comparison, alternate matched runs over equivalent intervals. Label missing observations unverified.

Inspect `next_action` in `run-report.json` even on failure. A pending restore may require stopping the owned test first. Preserve the output and any pending state journal. Confirm ownership and use the prescribed `restore-state` command before another run. Never delete a journal to clear a block. The helper leaves the session running. End it through Moonlight's UI only after confirming it still belongs to the test. If ownership is uncertain, leave it untouched.

Hand back the evidence path, what it proves and any remaining cleanup or operator decision.
