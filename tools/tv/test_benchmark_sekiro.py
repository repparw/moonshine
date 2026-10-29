import argparse
import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

import benchmark_sekiro as bench


class BenchmarkTests(unittest.TestCase):
    def test_menu_key_released_when_hold_is_interrupted(self):
        run = object.__new__(bench.Run)
        run.p = {"xdotool": "xdotool"}
        with patch.object(run, "owned"), patch.object(run, "game_env", return_value={}), \
             patch.object(run, "cmd") as cmd, patch.object(bench.time, "sleep", side_effect=KeyboardInterrupt):
            with self.assertRaises(KeyboardInterrupt):
                run.game_key("Return")
        self.assertEqual([call.args[0] for call in cmd.call_args_list],
                         [["xdotool", "keydown", "Return"], ["xdotool", "keyup", "Return"]])

    def test_only_sekiro_launch_option_changes_and_roundtrips(self):
        text = '"apps" { "814380" { "LaunchOptions" "old\\\" option" } "1" { "LaunchOptions" "other" } }'
        before = bench.steam_option(text)
        changed = bench.steam_option(text, 'env MANGOHUD_CONFIG="one two" %command%')
        self.assertEqual(bench.steam_option(changed), 'env MANGOHUD_CONFIG="one two" %command%')
        self.assertIn('"LaunchOptions" "other"', changed)
        self.assertEqual(bench.steam_option(changed, before), text)

    def test_ambiguous_config_refused(self):
        with self.assertRaises(RuntimeError):
            bench.steam_option('"814380" {"LaunchOptions" "a" "LaunchOptions" "b"}')

    def test_frame_summary_uses_work_over_time(self):
        with tempfile.TemporaryDirectory() as temp:
            p = Path(temp)/"sekiro.csv"
            p.write_text('system\nvalues\nfps,frametime,elapsed\n'+''.join(f'100,10,{i*10000000}\n' for i in range(100)))
            result = bench.frame_summary(p)
            self.assertEqual(result["frames"],100)
            self.assertEqual(result["mean_fps"],100)
            self.assertEqual(result["frametime_p99_ms"],10)
            self.assertAlmostEqual(result["elapsed_seconds"],.99)

    def test_nonmonotonic_timestamps_refused(self):
        with tempfile.TemporaryDirectory() as temp:
            p = Path(temp)/"sekiro.csv"
            p.write_text('fps,frametime,elapsed\n'+''.join('100,10,1\n' for _ in range(20)))
            with self.assertRaises(RuntimeError):
                bench.frame_summary(p)

    def test_nonfinite_elapsed_refused(self):
        with tempfile.TemporaryDirectory() as temp:
            p = Path(temp)/"sekiro.csv"
            for invalid in ("nan","inf"):
                p.write_text('fps,frametime,elapsed\n'+''.join(f'100,10,{invalid}\n' for _ in range(20)))
                with self.assertRaises(RuntimeError):
                    bench.frame_summary(p)

    def test_blank_startup_frames_cannot_establish_gameplay(self):
        run = object.__new__(bench.Run)
        with tempfile.TemporaryDirectory() as temp:
            run.out = Path(temp)
            run.game_image = lambda name: run.out/name
            run.ocr = lambda image: ""
            with patch.object(bench.time,"sleep"), patch.object(run,"game_key") as key:
                with self.assertRaisesRegex(RuntimeError,"could not establish"):
                    run.scene()
            key.assert_not_called()

    def test_each_post_stream_key_checks_foreground(self):
        run = object.__new__(bench.Run)
        run.p = {"app_id":"com.test.moonlight"}
        with patch.object(run,"luna",side_effect=[{"appId":"com.other.app"}]) as luna:
            with self.assertRaisesRegex(RuntimeError,"foreground changed"):
                run.app_key("ENTER")
        self.assertEqual(luna.call_count,1)

    def test_external_steam_edit_does_not_skip_other_restores(self):
        run = object.__new__(bench.Run)
        with tempfile.TemporaryDirectory() as temp:
            config = Path(temp)/"steam.vdf"
            config.write_text('"814380" {"LaunchOptions" "external edit"}')
            graphics = Path(temp)/"graphics.xml"
            graphics.write_bytes(b"test settings")
            save = Path(temp)/"save.sl2"
            save.write_bytes(b"test save")
            run.p = {"steam_localconfig":str(config), "graphics":str(graphics),
                     "save_file":str(save), "ssh_alias":"tv"}
            run.report = {}
            run.launch_attempted = False
            run.game = None
            run.original_option = "original"
            run.test_option = "test"
            run.original_graphics = b"original graphics"
            run.original_save = b"original save"
            run.original_tv = None
            run.tray_was_active = True
            with patch.object(run,"stop_steam"), patch.object(run,"cmd") as cmd, \
                 patch.object(bench.bounded_tv,"tv_status",return_value={}), \
                 patch.object(bench.bounded_tv,"require_idle_tv"):
                with self.assertRaisesRegex(RuntimeError,"changed externally"):
                    run.restore()
            self.assertEqual(graphics.read_bytes(),b"original graphics")
            self.assertEqual(save.read_bytes(),b"original save")
            self.assertEqual(bench.steam_option(config.read_text()),"external edit")
            self.assertTrue(cmd.called)

    def test_confirmation_precedes_device_access(self):
        with patch("subprocess.run") as run, self.assertRaises(SystemExit):
            bench.main(["--profile","missing.json"])
        run.assert_not_called()

    def test_changed_foreground_prevents_cleanup_input(self):
        run = object.__new__(bench.Run)
        run.launch_attempted = True
        run.mango_control = None
        run.p = {"device":"tv","app_id":"com.test.moonlight"}
        run.report = {}
        run.luna = lambda *a: {"appId":"com.other.app"}
        with patch.object(bench.verify_tv,"get_running") as get, \
             patch.object(bench.verify_tv,"running_apps",return_value=["com.test.moonlight"]):
            with self.assertRaisesRegex(RuntimeError,"foreground changed"):
                run.stop()


if __name__ == "__main__":
    unittest.main()
