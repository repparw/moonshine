#!/usr/bin/env python3
"""Interleaved A/B runner and Markdown PR comment formatter for moonshine-bench-transport."""

from __future__ import annotations

import argparse
import json
import statistics
import subprocess
import sys
from pathlib import Path
from typing import Any

COMMENT_MARKER = "<!-- moonshine-transport-bench -->"
METRICS = [
    ("sender_cpu_us_per_frame", "Sender CPU / frame", "us"),
    ("minor_page_faults_per_frame", "Minor page faults / frame", ""),
    ("wire_bytes_total", "Wire traffic", "B"),
    ("packetize.p50_us", "Packetize p50", "us"),
    ("ttfp.p50_us", "TTFP p50", "us"),
    ("ttldp.p50_us", "TTLDP p50", "us"),
    ("ttldp.p99_us", "TTLDP p99", "us"),
]


def _get(report: dict[str, Any], path: str) -> float:
    cur: Any = report
    for part in path.split("."):
        cur = cur[part]
    return float(cur)


def _iqr(values: list[float]) -> float:
    if len(values) < 2:
        return 0.0
    xs = sorted(values)
    mid = len(xs) // 2
    return float(statistics.median(xs[mid + (len(xs) % 2):]) - statistics.median(xs[:mid]))


def run_once(binary: str, preset: str, frames: int, warmup: int) -> dict[str, Any]:
    cmd = [binary, "--preset", preset, "--frames", str(frames), "--warmup", str(warmup)]
    return json.loads(subprocess.run(cmd, check=True, capture_output=True, text=True).stdout)


def run_interleaved_pairs(base_bin: str, head_bin: str, preset: str, pairs: int, frames: int, warmup: int):
    base_runs, head_runs = [], []
    for i in range(pairs):
        order = ((base_bin, base_runs), (head_bin, head_runs)) if i % 2 == 0 else ((head_bin, head_runs), (base_bin, base_runs))
        for binary, bucket in order:
            bucket.append(run_once(binary, preset, frames, warmup))
    return base_runs, head_runs


def summarize_preset(preset: str, base_runs: list[dict[str, Any]], head_runs: list[dict[str, Any]]) -> dict[str, Any]:
    rows = []
    for key, label, unit in METRICS:
        b_vals = [_get(r, key) for r in base_runs]
        h_vals = [_get(r, key) for r in head_runs]
        b_med, h_med = float(statistics.median(b_vals)), float(statistics.median(h_vals))
        pct = 0.0 if (b_med == 0.0 and h_med == 0.0) else (None if b_med == 0.0 else ((h_med - b_med) / b_med) * 100.0)
        rows.append({
            "key": key, "label": label, "unit": unit,
            "base_median": b_med, "head_median": h_med,
            "paired_diff_median": float(statistics.median(h - b for b, h in zip(b_vals, h_vals))),
            "pct_delta": pct, "head_iqr": _iqr(h_vals),
        })
    return {
        "preset": preset, "pairs": len(base_runs), "rows": rows,
        "integrity": {
            "base_drops": sum(int(r["packets_dropped"]) for r in base_runs),
            "head_drops": sum(int(r["packets_dropped"]) for r in head_runs),
            "base_gso_fallbacks": sum(int(r["gso_fallbacks"]) for r in base_runs),
            "head_gso_fallbacks": sum(int(r["gso_fallbacks"]) for r in head_runs),
            "base_fec_ok": all(bool(r["fec_recovery_ok"]) for r in base_runs),
            "head_fec_ok": all(bool(r["fec_recovery_ok"]) for r in head_runs),
        },
    }


def _fmt(val: float, unit: str, signed: bool = False) -> str:
    sign = "+" if signed and val > 0 else ""
    if unit == "B":
        return f"{sign}{int(round(val)):,} B"
    return f"{sign}{val:.2f}" + (f" {unit}" if unit else "")


def render_markdown(summaries: list[dict[str, Any]], base_sha: str | None = None, head_sha: str | None = None) -> str:
    lines = [COMMENT_MARKER, "### Video Transport Loopback Benchmark", ""]
    if base_sha and head_sha:
        lines += [f"Comparing `{base_sha[:8]}` (base) vs `{head_sha[:8]}` (PR head) on interleaved A/B loopback pairs.", ""]
    for s in summaries:
        integ = s["integrity"]
        status = "PASS" if (integ["head_drops"] == 0 and integ["head_fec_ok"]) else "FAIL"
        lines += [
            f"#### Preset `{s['preset']}` ({s['pairs']} interleaved pairs — integrity: **{status}**)",
            "", "| Metric | Base (median) | PR (median) | Paired delta | PR IQR |", "|---|---:|---:|---:|---:|",
        ]
        for r in s["rows"]:
            u = r["unit"]
            delta = _fmt(r["paired_diff_median"], u, signed=True)
            if r["pct_delta"] is not None:
                delta += f" ({'+' if r['pct_delta'] > 0 else ''}{r['pct_delta']:.1f}%)"
            lines.append(f"| {r['label']} | {_fmt(r['base_median'], u)} | {_fmt(r['head_median'], u)} | {delta} | {_fmt(r['head_iqr'], u)} |")
        lines += [
            "",
            f"- Packets dropped: base `{integ['base_drops']}`, PR `{integ['head_drops']}` · "
            f"GSO fallbacks: base `{integ['base_gso_fallbacks']}`, PR `{integ['head_gso_fallbacks']}` · "
            f"FEC 1-erasure recovery: base `{'PASS' if integ['base_fec_ok'] else 'FAIL'}`, PR `{'PASS' if integ['head_fec_ok'] else 'FAIL'}`",
            "",
        ]
    lines.append("_Informational check on shared CI runner: prioritize `Sender CPU / frame`, `Minor page faults / frame`, `Wire traffic`, and FEC integrity._")
    return "\n".join(lines) + "\n"


def main(argv: list[str] | None = None) -> int:
    p = argparse.ArgumentParser(description="Run interleaved A/B transport benchmarks.")
    p.add_argument("--base-bin", required=True)
    p.add_argument("--head-bin", required=True)
    p.add_argument("--presets", default="4k60,1440p120")
    p.add_argument("--pairs", type=int, default=5)
    p.add_argument("--frames", type=int, default=300)
    p.add_argument("--warmup", type=int, default=30)
    p.add_argument("--base-sha")
    p.add_argument("--head-sha")
    p.add_argument("--markdown-out")
    p.add_argument("--json-out")
    args = p.parse_args(argv)

    summaries = [
        summarize_preset(preset, *run_interleaved_pairs(args.base_bin, args.head_bin, preset, args.pairs, args.frames, args.warmup))
        for preset in (x.strip() for x in args.presets.split(",") if x.strip())
    ]
    md = render_markdown(summaries, base_sha=args.base_sha, head_sha=args.head_sha)
    if args.markdown_out:
        Path(args.markdown_out).write_text(md, encoding="utf-8")
    else:
        sys.stdout.write(md)
    if args.json_out:
        Path(args.json_out).write_text(json.dumps({"base_sha": args.base_sha, "head_sha": args.head_sha, "presets": summaries}, indent=2) + "\n", encoding="utf-8")
    failed = any(s["integrity"]["head_drops"] > 0 or not s["integrity"]["head_fec_ok"] for s in summaries)
    return 2 if failed else 0


if __name__ == "__main__":
    raise SystemExit(main())
