#!/usr/bin/env python3
"""Interleaved A/B runner and Markdown PR comment formatter for moonshine-bench-transport."""

from __future__ import annotations

import argparse
import json
import math
import statistics
import subprocess
import sys
from pathlib import Path
from typing import Any

COMMENT_MARKER = "<!-- moonshine-transport-bench -->"


def _nested_get(report: dict[str, Any], path: str) -> float:
    cur: Any = report
    for part in path.split("."):
        cur = cur[part]
    return float(cur)


def _median(values: list[float]) -> float:
    return float(statistics.median(values))


def _iqr(values: list[float]) -> float:
    if len(values) < 2:
        return 0.0
    xs = sorted(values)
    mid = len(xs) // 2
    lower = xs[:mid]
    upper = xs[mid + (len(xs) % 2):]
    return float(statistics.median(upper) - statistics.median(lower))


def _pct_delta(base: float, head: float) -> float | None:
    if base == 0.0:
        return 0.0 if head == 0.0 else None
    return ((head - base) / base) * 100.0


def run_once(binary: str, preset: str, frames: int, warmup: int) -> dict[str, Any]:
    cmd = [
        binary,
        "--preset",
        preset,
        "--frames",
        str(frames),
        "--warmup",
        str(warmup),
        "--json",
    ]
    proc = subprocess.run(cmd, check=True, capture_output=True, text=True)
    return json.loads(proc.stdout)


def run_interleaved_pairs(
    base_bin: str,
    head_bin: str,
    preset: str,
    pairs: int,
    frames: int,
    warmup: int,
) -> tuple[list[dict[str, Any]], list[dict[str, Any]]]:
    """Alternate A/B and B/A across pairs to cancel linear runner drift."""
    base_runs: list[dict[str, Any]] = []
    head_runs: list[dict[str, Any]] = []
    for pair_idx in range(pairs):
        if pair_idx % 2 == 0:
            base_runs.append(run_once(base_bin, preset, frames, warmup))
            head_runs.append(run_once(head_bin, preset, frames, warmup))
        else:
            head_runs.append(run_once(head_bin, preset, frames, warmup))
            base_runs.append(run_once(base_bin, preset, frames, warmup))
    return base_runs, head_runs


METRICS: list[tuple[str, str, str, str]] = [
    ("sender_cpu_us_per_frame", "Sender CPU / frame", "us", "low-noise"),
    ("minor_page_faults_per_frame", "Minor page faults / frame", "", "deterministic"),
    ("wire_bytes_total", "Wire traffic", "B", "deterministic"),
    ("packetize.p50_us", "Packetize p50", "us", "wall"),
    ("ttfp.p50_us", "TTFP p50", "us", "wall"),
    ("ttldp.p50_us", "TTLDP p50", "us", "wall"),
    ("ttldp.p99_us", "TTLDP p99", "us", "wall"),
]


def summarize_preset(
    preset: str,
    base_runs: list[dict[str, Any]],
    head_runs: list[dict[str, Any]],
) -> dict[str, Any]:
    rows = []
    for key, label, unit, kind in METRICS:
        base_vals = [_nested_get(r, key) for r in base_runs]
        head_vals = [_nested_get(r, key) for r in head_runs]
        paired_diffs = [h - b for b, h in zip(base_vals, head_vals)]
        base_med = _median(base_vals)
        head_med = _median(head_vals)
        diff_med = _median(paired_diffs)
        pct = _pct_delta(base_med, head_med)
        rows.append(
            {
                "key": key,
                "label": label,
                "unit": unit,
                "kind": kind,
                "base_median": base_med,
                "head_median": head_med,
                "paired_diff_median": diff_med,
                "pct_delta": pct,
                "head_iqr": _iqr(head_vals),
            }
        )

    integrity = {
        "base_drops": sum(int(r["packets_dropped"]) for r in base_runs),
        "head_drops": sum(int(r["packets_dropped"]) for r in head_runs),
        "base_gso_fallbacks": sum(int(r["gso_fallbacks"]) for r in base_runs),
        "head_gso_fallbacks": sum(int(r["gso_fallbacks"]) for r in head_runs),
        "base_fec_ok": all(bool(r["fec_recovery_ok"]) for r in base_runs),
        "head_fec_ok": all(bool(r["fec_recovery_ok"]) for r in head_runs),
    }
    return {
        "preset": preset,
        "pairs": len(base_runs),
        "rows": rows,
        "integrity": integrity,
    }


def _fmt_val(val: float, unit: str) -> str:
    if unit == "B":
        return f"{int(round(val)):,} B"
    if unit == "":
        return f"{val:.2f}"
    return f"{val:.2f} {unit}"


def _fmt_delta(diff: float, pct: float | None, unit: str) -> str:
    sign = "+" if diff > 0 else ""
    if unit == "B":
        diff_str = f"{sign}{int(round(diff)):,} B"
    elif unit == "":
        diff_str = f"{sign}{diff:.2f}"
    else:
        diff_str = f"{sign}{diff:.2f} {unit}"
    if pct is None or math.isnan(pct):
        return diff_str
    pct_sign = "+" if pct > 0 else ""
    return f"{diff_str} ({pct_sign}{pct:.1f}%)"


def render_markdown(
    summaries: list[dict[str, Any]],
    base_sha: str | None = None,
    head_sha: str | None = None,
) -> str:
    lines = [
        COMMENT_MARKER,
        "### Video Transport Loopback Benchmark",
        "",
    ]
    if base_sha and head_sha:
        lines.append(f"Comparing `{base_sha[:8]}` (base) vs `{head_sha[:8]}` (PR head) on interleaved A/B loopback pairs.")
        lines.append("")

    for summary in summaries:
        preset = summary["preset"]
        pairs = summary["pairs"]
        integ = summary["integrity"]
        status = "PASS" if (integ["head_drops"] == 0 and integ["head_fec_ok"]) else "FAIL"
        lines.append(f"#### Preset `{preset}` ({pairs} interleaved pairs — integrity: **{status}**)")
        lines.append("")
        lines.append("| Metric | Base (median) | PR (median) | Paired delta | PR IQR |")
        lines.append("|---|---:|---:|---:|---:|")
        for row in summary["rows"]:
            unit = row["unit"]
            base_s = _fmt_val(row["base_median"], unit)
            head_s = _fmt_val(row["head_median"], unit)
            delta_s = _fmt_delta(row["paired_diff_median"], row["pct_delta"], unit)
            iqr_s = _fmt_val(row["head_iqr"], unit)
            lines.append(f"| {row['label']} | {base_s} | {head_s} | {delta_s} | {iqr_s} |")
        lines.append("")
        lines.append(
            f"- Packets dropped: base `{integ['base_drops']}`, PR `{integ['head_drops']}` · "
            f"GSO fallbacks: base `{integ['base_gso_fallbacks']}`, PR `{integ['head_gso_fallbacks']}` · "
            f"FEC 1-erasure recovery: base `{'PASS' if integ['base_fec_ok'] else 'FAIL'}`, "
            f"PR `{'PASS' if integ['head_fec_ok'] else 'FAIL'}`"
        )
        lines.append("")

    lines.append(
        "_Informational check on shared CI runner: prioritize `Sender CPU / frame`, `Minor page faults / frame`, "
        "`Wire traffic`, and FEC integrity; wall-clock `TTFP`/`TTLDP` are subject to host scheduling jitter._"
    )
    return "\n".join(lines) + "\n"


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Run interleaved A/B transport benchmarks.")
    parser.add_argument("--base-bin", required=True, help="Path to base moonshine-bench-transport binary.")
    parser.add_argument("--head-bin", required=True, help="Path to head moonshine-bench-transport binary.")
    parser.add_argument("--presets", default="4k60,1440p120", help="Comma-separated presets to run.")
    parser.add_argument("--pairs", type=int, default=5, help="Number of interleaved A/B pairs per preset.")
    parser.add_argument("--frames", type=int, default=300, help="Steady-state frames per run.")
    parser.add_argument("--warmup", type=int, default=30, help="Warmup frames per run.")
    parser.add_argument("--base-sha", default=None, help="Optional base commit SHA for the report header.")
    parser.add_argument("--head-sha", default=None, help="Optional head commit SHA for the report header.")
    parser.add_argument("--markdown-out", default=None, help="Optional path to write Markdown summary.")
    parser.add_argument("--json-out", default=None, help="Optional path to write JSON summary.")
    args = parser.parse_args(argv)

    presets = [p.strip() for p in args.presets.split(",") if p.strip()]
    summaries = []
    any_integrity_failure = False

    for preset in presets:
        base_runs, head_runs = run_interleaved_pairs(
            args.base_bin, args.head_bin, preset, args.pairs, args.frames, args.warmup
        )
        summary = summarize_preset(preset, base_runs, head_runs)
        summaries.append(summary)
        integ = summary["integrity"]
        if integ["head_drops"] > 0 or not integ["head_fec_ok"]:
            any_integrity_failure = True

    markdown = render_markdown(summaries, base_sha=args.base_sha, head_sha=args.head_sha)
    if args.markdown_out:
        Path(args.markdown_out).write_text(markdown, encoding="utf-8")
    else:
        sys.stdout.write(markdown)

    if args.json_out:
        Path(args.json_out).write_text(
            json.dumps({"base_sha": args.base_sha, "head_sha": args.head_sha, "presets": summaries}, indent=2) + "\n",
            encoding="utf-8",
        )

    return 2 if any_integrity_failure else 0


if __name__ == "__main__":
    raise SystemExit(main())
