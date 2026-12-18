import unittest

from bench_ab import COMMENT_MARKER, render_markdown, summarize_preset


def _sample(cpu: float, minflt: float, wire: int, ttfp: float, ttldp: float, drops: int = 0, fec_ok: bool = True):
    return {
        "packets_dropped": drops, "gso_fallbacks": 0, "fec_recovery_ok": fec_ok,
        "sender_cpu_us_per_frame": cpu, "minor_page_faults_per_frame": minflt, "wire_bytes_total": wire,
        "packetize": {"p50_us": cpu * 0.6}, "ttfp": {"p50_us": ttfp}, "ttldp": {"p50_us": ttldp, "p99_us": ttldp * 1.3},
    }


class BenchAbTests(unittest.TestCase):
    def test_summarize_and_render_markdown(self):
        base = [_sample(2000, 158, 69_000_000, 1100, 1700), _sample(2100, 158, 69_000_000, 1150, 1750)]
        head = [_sample(1500, 0.02, 69_000_000, 170, 950), _sample(1550, 0.02, 69_000_000, 175, 980)]
        summary = summarize_preset("4k60", base, head)
        md = render_markdown([summary], base_sha="11111111aaaa", head_sha="22222222bbbb")
        self.assertTrue(md.startswith(COMMENT_MARKER))
        self.assertIn("`11111111` (base) vs `22222222` (PR head)", md)
        self.assertIn("integrity: **PASS**", md)

    def test_flags_integrity_failure(self):
        summary = summarize_preset("1440p120", [_sample(2000, 10, 1000, 100, 200)], [_sample(1900, 10, 1000, 100, 200, drops=3, fec_ok=False)])
        md = render_markdown([summary])
        self.assertIn("integrity: **FAIL**", md)
        self.assertIn("PR `FAIL`", md)


if __name__ == "__main__":
    unittest.main()
