import unittest

from bench_ab import COMMENT_MARKER, render_markdown, summarize_preset


def _sample_report(cpu: float, minflt: float, wire: int, ttfp: float, ttldp: float, drops: int = 0, fec_ok: bool = True):
    return {
        "packets_dropped": drops,
        "gso_fallbacks": 0,
        "fec_recovery_ok": fec_ok,
        "sender_cpu_us_per_frame": cpu,
        "minor_page_faults_per_frame": minflt,
        "wire_bytes_total": wire,
        "packetize": {"p50_us": cpu * 0.6, "p95_us": cpu * 0.8, "p99_us": cpu * 0.9, "mean_us": cpu * 0.65},
        "send": {"p50_us": 50.0, "p95_us": 70.0, "p99_us": 90.0, "mean_us": 55.0},
        "ttfp": {"p50_us": ttfp, "p95_us": ttfp * 1.2, "p99_us": ttfp * 1.4, "mean_us": ttfp * 1.05},
        "ttldp": {"p50_us": ttldp, "p95_us": ttldp * 1.15, "p99_us": ttldp * 1.3, "mean_us": ttldp * 1.05},
    }


class BenchAbTests(unittest.TestCase):
    def test_summarize_and_render_markdown(self):
        base_runs = [
            _sample_report(2000.0, 158.0, 69_000_000, 1100.0, 1700.0),
            _sample_report(2100.0, 158.0, 69_000_000, 1150.0, 1750.0),
            _sample_report(2050.0, 158.0, 69_000_000, 1120.0, 1720.0),
        ]
        head_runs = [
            _sample_report(1500.0, 0.02, 69_000_000, 170.0, 950.0),
            _sample_report(1550.0, 0.02, 69_000_000, 175.0, 980.0),
            _sample_report(1520.0, 0.02, 69_000_000, 172.0, 960.0),
        ]

        summary = summarize_preset("4k60", base_runs, head_runs)
        self.assertEqual(summary["integrity"]["head_drops"], 0)
        self.assertTrue(summary["integrity"]["head_fec_ok"])

        md = render_markdown([summary], base_sha="11111111aaaa", head_sha="22222222bbbb")
        self.assertTrue(md.startswith(COMMENT_MARKER))
        self.assertIn("`11111111` (base) vs `22222222` (PR head)", md)
        self.assertIn("Sender CPU / frame", md)
        self.assertIn("Minor page faults / frame", md)
        self.assertIn("integrity: **PASS**", md)

    def test_flags_integrity_failure(self):
        base_runs = [_sample_report(2000.0, 10.0, 1000, 100.0, 200.0)]
        head_runs = [_sample_report(1900.0, 10.0, 1000, 100.0, 200.0, drops=3, fec_ok=False)]
        summary = summarize_preset("1440p120", base_runs, head_runs)
        md = render_markdown([summary])
        self.assertIn("integrity: **FAIL**", md)
        self.assertIn("PR `FAIL`", md)


if __name__ == "__main__":
    unittest.main()
