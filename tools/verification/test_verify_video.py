"""Hardware-independent regression checks for the Moonshine smoke-test runner."""

import importlib.util
import json
import socket
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

MODULE = Path(__file__).with_name("verify_video.py")
spec = importlib.util.spec_from_file_location("verify_video", MODULE)
verify_video = importlib.util.module_from_spec(spec)
spec.loader.exec_module(verify_video)


class VerifyVideoTests(unittest.TestCase):
    def test_completed_session_not_intervals(self):
        log = "Interval [3 frames, 40.0 fps, 3.0 Mbps]\nSession [12 frames, 58.0 fps, 10.0 Mbps]"
        self.assertEqual(verify_video.summarize(log)["frames"], 12)
        self.assertEqual(verify_video.summarize(log)["fps"], 58.0)

    def test_no_session_is_not_success(self):
        log = "No frames were encoded during the session.\nDone."
        self.assertEqual(verify_video.summarize(log)["frames"], 0)
        self.assertIsNone(verify_video.summarize(log)["fps"])

    def test_timing_optional(self):
        no_gpu = "Session [5 frames, 60.0 fps, 30.0 Mbps]"
        self.assertIsNone(verify_video.summarize(no_gpu)["gpu_timing_samples"])
        gpu = no_gpu + "\ngpu_encode: samples=5 avg=100us p50=100us p95=101us; bitstream_ready: avg=200us"
        self.assertEqual(verify_video.summarize(gpu)["gpu_timing_samples"], 5)

    def test_session_latency_percentiles_are_recorded(self):
        log = "\n".join([
            "Interval [3 frames, 40.0 fps, 3.0 Mbps]",
            "  fence_wait: avg=999us  min=999us  max=999us",
            "            p50=999us  p95=999us  p99=999us",
            "Session [120 frames, 60.0 fps, 80.00 Mbps]",
            "  total:    avg=2100us  min=1500us  max=4000us",
            "            p50=2000us  p95=3100us  p99=3600us",
            "  fence_wait: avg=0us  min=0us  max=2us",
            "            p50=0us  p95=1us  p99=2us",
            "  dmabuf_import: avg=12us  min=5us  max=80us",
            "            p50=10us  p95=30us  p99=65us",
            "  submit:   avg=400us  min=250us  max=900us",
            "            p50=380us  p95=620us  p99=810us",
            "  enc_wait: avg=1600us  min=1100us  max=3000us",
            "            p50=1550us  p95=2400us  p99=2850us",
            "  gpu_encode: samples=120 avg=1200us p50=1180us p95=1500us p99=1750us; bitstream_ready: avg=1700us p50=1650us p95=2450us p99=2900us",
        ])
        summary = verify_video.summarize(log)
        self.assertEqual(summary["frames"], 120)
        self.assertEqual(summary["gpu_timing_samples"], 120)
        self.assertEqual(summary["latency_us"]["fence_wait"], {"p50": 0, "p95": 1, "p99": 2})
        self.assertEqual(summary["latency_us"]["dmabuf_import"], {"p50": 10, "p95": 30, "p99": 65})
        self.assertEqual(summary["latency_us"]["encode_wait"], {"p50": 1550, "p95": 2400, "p99": 2850})
        self.assertEqual(summary["latency_us"]["gpu_encode"], {"p50": 1180, "p95": 1500, "p99": 1750})
        self.assertEqual(summary["latency_us"]["bitstream_ready"], {"p50": 1650, "p95": 2450, "p99": 2900})

    def test_zero_frames_fails_smoke_even_on_success_exit(self):
        with tempfile.TemporaryDirectory() as folder:
            checks = {"app": "/bin/true", "bench": "/bin/true", "render_nodes": ["/dev/dri/renderD128"], "problems": []}
            with patch.object(verify_video, "preflight", return_value=checks), patch.object(
                verify_video, "run_benchmark", return_value=(0, False, "No frames were encoded during the session.")
            ):
                result = verify_video.main(["smoke", "--output", folder])
            self.assertEqual(result, 1)
            report = json.loads((Path(folder) / "report.json").read_text())
            self.assertEqual(report["verdict"], "FAIL")
            self.assertEqual(report["results"]["frames"], 0)

    def test_positive_frames_pass_smoke(self):
        with tempfile.TemporaryDirectory() as folder:
            checks = {"app": "/bin/true", "bench": "/bin/true", "render_nodes": ["/dev/dri/renderD128"], "problems": []}
            with patch.object(verify_video, "preflight", return_value=checks), patch.object(
                verify_video, "run_benchmark", return_value=(0, False, "Session [60 frames, 59.8 fps, 10.0 Mbps]")
            ):
                result = verify_video.main(["smoke", "--output", folder, "--min-fps", "50"])
            self.assertEqual(result, 0)
            report = json.loads((Path(folder) / "report.json").read_text())
            self.assertEqual(report["verdict"], "PASS")
            self.assertEqual(report["results"]["frames"], 60)


    def test_existing_evidence_is_not_overwritten(self):
        with tempfile.TemporaryDirectory() as folder:
            report_path = Path(folder) / "report.json"
            report_path.write_text("original proof")
            checks = {"app": "/bin/true", "bench": "/bin/true", "render_nodes": ["/dev/dri/renderD128"], "problems": []}
            with patch.object(verify_video, "preflight", return_value=checks), patch.object(
                verify_video, "run_benchmark"
            ) as run:
                result = verify_video.main(["smoke", "--output", folder])
            self.assertEqual(result, 2)
            self.assertEqual(report_path.read_text(), "original proof")
            run.assert_not_called()

    def test_preflight_failure_does_not_start_process(self):
        with tempfile.TemporaryDirectory() as folder:
            checks = {"app": None, "bench": "/bin/true", "render_nodes": [], "problems": ["no renderer"]}
            with patch.object(verify_video, "preflight", return_value=checks), patch.object(
                verify_video, "run_benchmark"
            ) as run:
                result = verify_video.main(["smoke", "--output", folder])
            self.assertEqual(result, 2)
            self.assertFalse((Path(folder) / "report.json").exists())
            run.assert_not_called()


    def test_occupied_udp_port_is_rejected(self):
        with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as held:
            held.bind(("127.0.0.1", 0))
            with patch.object(verify_video, "VIDEO_PORT", held.getsockname()[1]):
                with self.assertRaises(OSError):
                    verify_video.check_port_free()


if __name__ == "__main__":
    unittest.main()
