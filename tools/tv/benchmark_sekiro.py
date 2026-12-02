#!/usr/bin/env python3
"""Run a local, explicitly authorized Sekiro/Moonlight benchmark profile."""

import argparse
import csv
from datetime import datetime, timezone
import fcntl
import hashlib
import json
import math
import os
from pathlib import Path
import re
import shlex
import shutil
import signal
import subprocess
import sys
import time
import urllib.request
import xml.etree.ElementTree as ET

import bounded_tv
import verify_tv


def steam_option(text, replacement=None):
    tokens = list(re.finditer(r'"(?:\\.|[^"\\])*"|[{}]', text))
    stack, key = [], None
    found = []
    for token in tokens:
        raw = token.group()
        if raw == "{":
            stack.append(key)
            key = None
        elif raw == "}":
            stack.pop()
            key = None
        elif key is None:
            key = json.loads(raw)
        else:
            if stack[-1:] == ["814380"] and key == "LaunchOptions":
                found.append(token)
            key = None
    if len(found) != 1:
        raise RuntimeError("Sekiro LaunchOptions must occur exactly once")
    token = found[0]
    if replacement is None:
        return json.loads(token.group())
    return text[:token.start()] + json.dumps(replacement) + text[token.end():]


def frame_summary(path):
    lines = path.read_text().splitlines()
    start = next(i for i, line in enumerate(lines) if line.startswith("fps,frametime,"))
    rows = list(csv.DictReader(lines[start:]))
    times = [float(row["frametime"]) for row in rows]
    elapsed = [float(row["elapsed"]) for row in rows]
    if len(times) < 10 or any(not math.isfinite(x) or x <= 0 for x in times):
        raise RuntimeError("invalid or insufficient game frametimes")
    if any(not math.isfinite(x) or x < 0 for x in elapsed) or any(b <= a for a, b in zip(elapsed, elapsed[1:])):
        raise RuntimeError("game frame timestamps do not increase")
    ordered = sorted(times)
    return {"frames": len(times), "elapsed_seconds": (elapsed[-1] - elapsed[0]) / 1e9,
            "mean_fps": 1000 * len(times) / sum(times),
            **{f"frametime_p{p}_ms": ordered[min(len(times)-1, math.ceil(len(times)*p/100)-1)] for p in (50, 95, 99)}}


class Run:
    def __init__(self, profile, args):
        self.p, self.args, self.out = profile, args, args.out
        self.started = datetime.now(timezone.utc).isoformat()
        self.pid = int(self.cmd(["systemctl", "show", "moonshine.service", "-p", "MainPID", "--value"]).strip())
        self.host_start = Path(f"/proc/{self.pid}/stat").read_text().split()[21]
        self.scope = None
        self.game = None
        self.game_start = None
        self.launch_attempted = False
        self.original_option = None
        self.test_option = None
        self.original_graphics = None
        self.original_save = None
        self.original_tv = None
        self.tv_state = None
        self.tray_was_active = False
        self.report = {"status": "RUNNING", "started_utc": self.started,
                       "physical_presentation_verified": False, "cleanup_complete": False}

    def cmd(self, command, timeout=30, binary=False, env=None):
        r = subprocess.run(command, capture_output=True, text=not binary, timeout=timeout, env=env)
        if r.returncode:
            raise RuntimeError(f"{command[0]} failed: {r.stderr!r}")
        return r.stdout

    def luna(self, method, data):
        command = "luna-send -n 1 -w 3000 " + shlex.quote("luna://"+method) + " " + shlex.quote(json.dumps(data))
        raw = self.cmd(["ssh", "-tt", "-o", "BatchMode=yes", "-o", "ConnectTimeout=5", self.p["ssh_alias"], command])
        result = json.loads(raw)
        if result.get("returnValue") is not True:
            raise RuntimeError(f"TV service failed: {method}: {result}")
        return result

    def remote_file(self, path, data=None):
        command = ("cat " if data is None else "cat > ") + shlex.quote(str(path))
        r = subprocess.run(["ssh", "-T", "-o", "BatchMode=yes", "-o", "ConnectTimeout=5",
                            self.p["ssh_alias"], command], input=data, capture_output=True, timeout=20)
        if r.returncode:
            raise RuntimeError("TV file transfer failed")
        return r.stdout

    def save(self, name, data):
        (self.out/name).write_text(json.dumps(data, indent=2)+"\n")

    def server(self):
        if Path(f"/proc/{self.pid}/stat").read_text().split()[21] != self.host_start:
            raise RuntimeError("Moonshine server changed during run")
        with urllib.request.urlopen(f"http://127.0.0.1:{self.p.get('host_port',47989)}/serverinfo", timeout=5) as r:
            root = ET.fromstring(r.read(1048576))
        if root.findtext("uniqueid") != self.p["host_uuid"]:
            raise RuntimeError("Moonshine identity changed")
        return root.findtext("state"), root.findtext("currentgame")

    def owned(self):
        if self.server() != ("MOONSHINE_SERVER_BUSY", str(self.p["host_app_id"])):
            raise RuntimeError("test stream no longer active or session changed")
        if self.scope is not None and not Path(f"/proc/{self.scope}").exists():
            raise RuntimeError("owned Gamescope process ended")
        if self.luna("com.webos.applicationManager/getForegroundAppInfo", {})["appId"] != self.p["app_id"]:
            raise RuntimeError("TV foreground changed")

    def key(self, key):
        self.owned()
        self.luna("com.webos.service.networkinput/sendSpecialKey", {"key": key})

    def capture_ui(self, name):
        remote = f"/tmp/moonshine-benchmark-{self.out.name}.png"
        self.luna("com.webos.service.capture/executeOneShot", {
            "path": remote, "method": "DISPLAY", "format": "PNG", "width": 1920, "height": 1080})
        path = self.out/name
        path.write_bytes(self.remote_file(remote))
        return path

    def ocr(self, path):
        normalized = path.with_suffix(".ocr.png")
        self.cmd([self.p["magick"], str(path), "-alpha", "off", "-resize", "1920x1080", str(normalized)])
        text = self.cmd([self.p["tesseract"], str(normalized), "stdout", "--psm", "11"]).strip()
        threshold = path.with_suffix(".text.png")
        self.cmd([self.p["magick"], str(normalized), "-colorspace", "Gray", "-threshold", "70%", "-negate", str(threshold)])
        return text+"\n"+self.cmd([self.p["tesseract"], str(threshold), "stdout", "--psm", "11"])

    def app_key(self, key):
        if self.luna("com.webos.applicationManager/getForegroundAppInfo", {}).get("appId") != self.p["app_id"]:
            raise RuntimeError("TV foreground changed; leaving it alone")
        self.luna("com.webos.service.networkinput/sendSpecialKey", {"key":key})

    def ui_text(self, path):
        crop = path.with_suffix(".buttons.png")
        self.cmd([self.p["magick"], str(path), "-crop", "1920x200+0+880", "-colorspace", "Gray",
                  "-threshold", "88%", "-negate", "-resize", "200%", str(crop)])
        return self.ocr(path)+"\n"+self.cmd([self.p["tesseract"], str(crop), "stdout", "--psm", "6"])

    def wait(self, predicate, seconds, message):
        end = time.monotonic()+seconds
        while time.monotonic() < end:
            result = predicate()
            if result:
                return result
            time.sleep(1)
        raise RuntimeError(message)

    def processes(self, name):
        result = []
        for proc in Path("/proc").iterdir():
            if not proc.name.isdigit():
                continue
            try:
                comm = proc.joinpath("comm").read_text().strip()
                if proc.stat().st_uid == os.getuid() and (comm == name or name == "gamescope" and comm == "gamescope-wl"):
                    result.append(int(proc.name))
            except (OSError, ProcessLookupError):
                pass
        return result

    def stop_steam(self):
        self.cmd(["systemctl", "--user", "stop", "steam-tray.service"])
        if self.processes("steam"):
            self.cmd([self.p["steam"], "-shutdown"])
            self.wait(lambda: not self.processes("steam"), 45, "Steam did not stop")

    def prepare(self):
        self.save("plan.json", {"host_app_id": self.p["host_app_id"], "game": 814380,
                               "width": self.args.width, "height": self.args.height, "fps": self.args.fps,
                               "bitrate_kbps": self.args.bitrate, "hdr": self.args.hdr})
        bounded_tv.host_status(self.pid, self.p.get("host_port",47989), self.p["host_uuid"])
        if self.processes("gamescope") or self.processes("sekiro.exe"):
            raise RuntimeError("existing game or Gamescope workload")
        if self.p["app_id"] in verify_tv.running_apps(verify_tv.get_running(self.p["device"])):
            raise RuntimeError("Moonlight is already running")
        tv = bounded_tv.tv_status(self.p["ssh_alias"])
        self.tv_state = bounded_tv.state_guard(self.out, self.p["ssh_alias"], self.p["device"], self.p["app_id"],
                                               lambda device: verify_tv.running_apps(verify_tv.get_running(device)))
        self.tv_state.begin()
        tv = bounded_tv.tv_status(self.p["ssh_alias"])
        bounded_tv.require_idle_tv(tv)
        self.save("tv-before.json", tv)
        self.tray_was_active = subprocess.run(["systemctl", "--user", "is-active", "--quiet", "steam-tray.service"]).returncode == 0
        self.stop_steam()
        if self.p.get("checkpoint"):
            save = Path(self.p["save_file"])
            self.original_save = save.read_bytes()
            (self.out/"save.before.sl2").write_bytes(self.original_save)
            checkpoint = Path(self.p["checkpoint"]).read_bytes()
            save.write_bytes(checkpoint)
            self.report["checkpoint_sha256"] = hashlib.sha256(checkpoint).hexdigest()
        config = Path(self.p["steam_localconfig"])
        text = config.read_text()
        self.original_option = steam_option(text)
        (self.out/"steam-localconfig.before").write_text(text)
        mangoconf = self.out/"MangoHud.conf"
        mangoconf.write_text(f"no_display=1\nlog_interval=0\noutput_folder={self.out}\npermit_upload=0\n")
        self.test_option = "env MANGOHUD_CONFIGFILE=" + shlex.quote(str(mangoconf)) + " " + shlex.quote(self.p["mangohud"]) + " %command%"
        config.write_text(steam_option(text, self.test_option))
        graphics = Path(self.p["graphics"])
        self.original_graphics = graphics.read_bytes()
        (self.out/"GraphicsConfig.before.xml").write_bytes(self.original_graphics)
        text = self.original_graphics.decode("utf-16")
        for key, value in {"Resolution-FullScreenWidth": str(self.args.width),
                           "Resolution-FullScreenHeight": str(self.args.height),
                           "Auto-detectBestRenderingSettings": "OFF"}.items():
            text, n = re.subn(f"<{key}>.*?</{key}>", f"<{key}>{value}</{key}>", text)
            if n != 1:
                raise RuntimeError(f"missing game setting {key}")
        graphics.write_bytes(text.encode("utf-16"))
        tvpath = self.p["tv_config"]
        self.original_tv = self.remote_file(tvpath)
        (self.out/"moonlight.before.ini").write_bytes(self.original_tv)
        text = self.original_tv.decode()
        for key, value in {"width": self.args.width, "height": self.args.height,
                           "net_fps": self.args.fps, "bitrate": self.args.bitrate,
                           "hdr": str(self.args.hdr).lower()}.items():
            text, n = re.subn(rf"(?m)^{key}\s*=.*$", f"{key} = {value}", text)
            if n != 1:
                raise RuntimeError(f"missing client setting {key}")
        self.remote_file(tvpath, text.encode())

    def launch(self):
        bounded_tv.host_status(self.pid, self.p.get("host_port",47989), self.p["host_uuid"])
        bounded_tv.require_idle_tv(bounded_tv.tv_status(self.p["ssh_alias"]))
        self.launch_attempted = True
        rc = verify_tv.main(["start", "--device", self.p["device"], "--app-id", self.p["app_id"],
                             "--host-uuid", self.p["host_uuid"], "--host-app-id", str(self.p["host_app_id"]),
                             "--confirm", "--out", str(self.out/"launch")])
        if rc:
            raise RuntimeError("Moonlight launch request failed")
        self.wait(lambda: self.server() == ("MOONSHINE_SERVER_BUSY", str(self.p["host_app_id"])), 45, "stream did not start")
        self.scope = self.wait(lambda: next(iter(self.processes("gamescope")), None), 45, "Gamescope missing")
        self.owned()
        self.cmd([self.p["steam"], "-applaunch", "814380"])
        self.game = self.wait(lambda: next(iter(self.processes("sekiro.exe")), None), 90, "Sekiro did not start")
        self.game_start = Path(f"/proc/{self.game}/stat").read_text().split()[21]
        self.wait(lambda: "SekiroFix.asi" in Path(f"/proc/{self.game}/maps").read_text(), 30, "SekiroFix did not load")
        self.wait(lambda: "libMangoHud" in Path(f"/proc/{self.game}/maps").read_text(), 30, "MangoHud did not load into game")
        self.report["game_pid"] = self.game
        self.report["game_exe_sha256"] = hashlib.sha256(Path(self.p["game_dir"], "sekiro.exe").read_bytes()).hexdigest()

    def game_env(self):
        env = os.environ.copy()
        values = dict(x.split("=",1) for x in Path(f"/proc/{self.game}/environ").read_bytes().decode().split("\0") if "=" in x)
        env["DISPLAY"] = values["DISPLAY"]
        if values.get("XAUTHORITY"):
            env["XAUTHORITY"] = f"/proc/{self.game}/root"+values["XAUTHORITY"]
        return env

    def game_key(self, key):
        self.owned()
        env = self.game_env()
        self.cmd([self.p["xdotool"], "keydown", key], env=env)
        try:
            time.sleep(.15)
        finally:
            self.cmd([self.p["xdotool"], "keyup", key], env=env)

    def toggle_logging(self):
        self.owned()
        env = self.game_env()
        self.cmd([self.p["xdotool"], "keydown", "Shift_L", "keydown", "F2"], env=env)
        try:
            time.sleep(.15)
        finally:
            self.cmd([self.p["xdotool"], "keyup", "F2", "keyup", "Shift_L"], env=env)

    def game_image(self, name):
        self.owned()
        path = Path(f"/proc/{self.scope}/root/tmp/gamescope.png")
        old = path.stat().st_mtime_ns if path.exists() else 0
        self.cmd([self.p["xprop"], "-root", "-f", "GAMESCOPECTRL_REQUEST_SCREENSHOT", "32c",
                  "-set", "GAMESCOPECTRL_REQUEST_SCREENSHOT", "1"], env=self.game_env())
        self.wait(lambda: path.exists() and path.stat().st_mtime_ns != old, 10, "Gamescope screenshot missing")
        dest = self.out/name
        shutil.copyfile(path, dest)
        return dest

    def scene(self):
        entered = False
        for index in range(45):
            time.sleep(2)
            image = self.game_image(f"scene-{index:02d}.png")
            text = self.ocr(image)
            (self.out/f"scene-{index:02d}.txt").write_text(text)
            print("scene:", text[:180], flush=True)
            if re.search(r"Continue|Continuar", text, re.I):
                entered = True
                self.game_key("Return")
                time.sleep(15)
                continue
            if not entered and re.search(r"PRESS ANY|ONLINE|Log In|\bOK\b|Accept", text, re.I):
                self.game_key("Return")
                continue
            if entered and not re.search(r"SEKIRO|New Game|Loading|Cargando|Nueva partida", text, re.I):
                reference = self.p.get("scene_reference")
                if not reference:
                    raise RuntimeError("gameplay candidate captured; scene reference needs initial calibration")
                metric = subprocess.run([self.p["magick"], "compare", "-metric", "RMSE", reference,
                                         str(image), "null:"], capture_output=True, text=True)
                match = re.search(r"\(([0-9.eE+-]+)\)", metric.stderr)
                if not match or float(match.group(1)) > .12:
                    raise RuntimeError("loaded scene does not match calibrated checkpoint")
                self.report["scene_ready"] = True
                return
        raise RuntimeError("could not establish gameplay scene")

    def collect(self):
        time.sleep(self.args.warmup)
        self.owned()
        properties = self.cmd([self.p["xprop"], "-root", "GAMESCOPE_FPS_LIMIT", "GAMESCOPE_FPS_LIMITER_MODE",
                               "GAMESCOPE_FOCUSED_APP", "GAMESCOPE_FOCUSED_APP_GFX", "GAMESCOPE_DISPLAY_REFRESH_RATE"],
                              env=self.game_env())
        (self.out/"gamescope-properties.txt").write_text(properties)
        self.toggle_logging()
        def game_logs():
            return [p for p in self.out.glob("*.csv") if "sekiro" in p.name.lower() and "summary" not in p.name.lower()]
        self.wait(lambda: any(len(p.read_text().splitlines()) > 5 for p in game_logs()), 15, "game logger did not start")
        start = time.monotonic()
        for index in range(math.ceil(self.args.duration/5)):
            self.owned()
            self.save(f"tv-{index:03d}.json", bounded_tv.tv_status(self.p["ssh_alias"]))
            self.save(f"host-{index:03d}.json", {"utc": datetime.now(timezone.utc).isoformat(),
                      "gpu_busy_percent": Path(self.p["gpu_busy"]).read_text().strip()})
            remaining = self.args.duration-(time.monotonic()-start)
            if remaining <= 0:
                break
            interval_end = time.monotonic()+min(5,remaining)
            while time.monotonic() < interval_end:
                self.cmd([self.p["xdotool"], "mousemove_relative", "--", "5", "0"], env=self.game_env())
                time.sleep(.1)
        self.toggle_logging()
        time.sleep(2)
        logs = game_logs()
        summaries = {str(path.name): frame_summary(path) for path in logs if "summary" not in path.name}
        self.report["game_measurements"] = summaries
        if not summaries or max(x["elapsed_seconds"] for x in summaries.values()) < self.args.duration*.9:
            raise RuntimeError("game frametime log does not cover measurement interval")
        self.game_image("game-final.png")
        self.key("RED")
        image = self.capture_ui("moonlight-stats.png")
        text = self.ocr(image)
        (self.out/"moonlight-stats.txt").write_text(text)
        if "Network framerate" not in text:
            raise RuntimeError("Moonlight statistics unavailable")
        received = re.search(r"Network framerate\s+([0-9.]+)\s+FPS", text)
        if not received or float(received.group(1)) <= 0:
            raise RuntimeError("Moonlight reports no received video frames")
        video = bounded_tv.tv_status(self.p["ssh_alias"])["video"]["video"]
        active = [v for v in video if v.get("connected") and v.get("appId") == self.p["app_id"]]
        if len(active) != 1 or (active[0].get("width"),active[0].get("height")) != (self.args.width,self.args.height):
            raise RuntimeError("TV video resolution does not match requested stream")
        self.report["received_fps_snapshot"] = float(received.group(1))
        self.report["tv_video"] = active[0]
        if not re.search(r"H\.?265", text, re.I):
            raise RuntimeError("expected HEVC client statistics")
        self.report["codec"] = "hevc"
        self.report["moonlight_statistics_captured"] = True
        shutil.copyfile(Path(self.p["game_dir"])/"SekiroFix.log", self.out/"SekiroFix.log")
        fixlog = (self.out/"SekiroFix.log").read_text()
        resolutions = re.findall(r"Current Resolution: Resolution: (\d+)x(\d+)", fixlog)
        if not resolutions or tuple(map(int,resolutions[-1])) != (self.args.width,self.args.height):
            raise RuntimeError("game render resolution does not match requested workload")
        if "bUnlockFPS: true" not in fixlog:
            raise RuntimeError("Sekiro framerate unlock is not enabled")
        self.report["game_resolution"] = list(map(int,resolutions[-1]))

    def stop(self):
        if not self.launch_attempted:
            return
        if self.p["app_id"] not in verify_tv.running_apps(verify_tv.get_running(self.p["device"])):
            if self.server() != ("MOONSHINE_SERVER_FREE", "0"):
                raise RuntimeError("Moonlight ended but host still busy")
            self.report["stream_already_stopped"] = True
            return
        if self.luna("com.webos.applicationManager/getForegroundAppInfo", {}).get("appId") != self.p["app_id"]:
            raise RuntimeError("TV foreground changed; leaving it alone")
        if self.server() == ("MOONSHINE_SERVER_FREE", "0"):
            self.report["stream_already_stopped"] = True
        else:
            self.owned()
            image = self.capture_ui("stop-before.png")
            if "Quit game" not in self.ui_text(image):
                self.key("RED")
            for _ in range(3):
                self.key("RIGHT")
            image = self.capture_ui("stop-focused.png")
            if "Quit game" not in self.ui_text(image):
                raise RuntimeError("normal Quit game UI not recognized")
            reference = self.p["quit_focus_reference"]
            crop = "250x120+1640+940"
            metric = subprocess.run([self.p["magick"], "compare", "-metric", "MAE",
                                     "-extract", crop, reference, str(image), "null:"], capture_output=True, text=True)
            match = re.search(r"\(([0-9.eE+-]+)\)", metric.stderr)
            if not match or float(match.group(1)) > .03:
                raise RuntimeError("Quit game focus does not match verified UI")
            self.key("ENTER")
            self.wait(lambda: self.server() == ("MOONSHINE_SERVER_FREE", "0"), 30, "host did not become free")
        self.scope = None
        self.app_key("BACK")
        for _ in range(4):
            self.app_key("DOWN")
        self.app_key("ENTER")
        image = self.capture_ui("quit-confirm.png")
        if "Quit Moonlight?" not in self.ocr(image):
            raise RuntimeError("Moonlight quit confirmation not recognized")
        for key in ("RIGHT", "ENTER"):
            self.app_key(key)
        self.wait(lambda: self.p["app_id"] not in verify_tv.running_apps(verify_tv.get_running(self.p["device"])), 15, "Moonlight did not close")
        self.report["normal_ui_stop_verified"] = True

    def restore(self):
        if self.launch_attempted and self.server() != ("MOONSHINE_SERVER_FREE", "0"):
            raise RuntimeError("session still active; configuration restoration deferred")
        if self.game is not None:
            def game_ended():
                try:
                    return Path(f"/proc/{self.game}/stat").read_text().split()[21] != self.game_start
                except FileNotFoundError:
                    return True
            self.wait(game_ended, 30, "test game still running; restoration deferred")
        errors = []
        if self.original_option is not None:
            try:
                self.stop_steam()
                config = Path(self.p["steam_localconfig"])
                text = config.read_text()
                if steam_option(text) != self.test_option:
                    raise RuntimeError("Steam launch options changed externally; refusing overwrite")
                config.write_text(steam_option(text, self.original_option))
            except Exception as exc:
                errors.append(str(exc))
        if self.original_graphics is not None:
            try:
                Path(self.p["graphics"]).write_bytes(self.original_graphics)
            except Exception as exc:
                errors.append(str(exc))
        if self.original_save is not None:
            try:
                Path(self.p["save_file"]).write_bytes(self.original_save)
            except Exception as exc:
                errors.append(str(exc))
        if self.original_tv is not None:
            try:
                if self.p["app_id"] in verify_tv.running_apps(verify_tv.get_running(self.p["device"])):
                    raise RuntimeError("Moonlight still running; client restoration deferred")
                self.remote_file(self.p["tv_config"], self.original_tv)
                if self.remote_file(self.p["tv_config"]) != self.original_tv:
                    raise RuntimeError("client settings restoration mismatch")
            except Exception as exc:
                errors.append(str(exc))
        if self.tray_was_active:
            self.cmd(["systemctl", "--user", "start", "--no-block", "steam-tray.service"])
        bounded_tv.require_idle_tv(bounded_tv.tv_status(self.p["ssh_alias"]))
        if errors:
            raise RuntimeError("; ".join(errors))
        self.report["cleanup_complete"] = True

    def restore_tv_state(self):
        if self.tv_state is not None and self.tv_state.state is not None:
            self.tv_state.restore()
            self.report["tv_state_restored"] = True


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--profile", type=Path, required=True)
    parser.add_argument("--out", type=Path)
    parser.add_argument("--duration", type=int, default=30)
    parser.add_argument("--warmup", type=int, default=10)
    parser.add_argument("--width", type=int, default=3840)
    parser.add_argument("--height", type=int, default=2160)
    parser.add_argument("--fps", type=int, choices=(60,120), default=120)
    parser.add_argument("--bitrate", type=int, default=150000, help="client bitrate in kbps")
    parser.add_argument("--hdr", action=argparse.BooleanOptionalAction, default=True)
    parser.add_argument("--confirm", action="store_true")
    args = parser.parse_args(argv)
    if not args.confirm:
        parser.error("--confirm is required for TV and game control")
    if not 5 <= args.duration <= 600 or not 0 <= args.warmup <= 120:
        parser.error("invalid duration or warmup")
    profile = json.loads(args.profile.read_text())
    os.environ["PATH"] = profile["webos_bin"]+":"+os.environ["PATH"]
    os.environ["MOONSHINE_TV_CONFIG"] = profile["webos_config"]
    if args.out is None:
        args.out = Path(profile["evidence_root"])/datetime.now(timezone.utc).strftime("sekiro-%Y%m%dT%H%M%SZ")
    args.out = args.out.resolve()
    with open(bounded_tv.LOCK_PATH, "a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        args.out.mkdir(parents=True, exist_ok=False, mode=0o700)
        run = Run(profile,args)
        def interrupt(signum, frame):
            raise KeyboardInterrupt
        old = {s:signal.signal(s,interrupt) for s in (signal.SIGINT,signal.SIGTERM)}
        try:
            run.prepare()
            run.launch()
            run.scene()
            run.collect()
            run.report["status"] = "PASS"
        except (Exception, KeyboardInterrupt) as exc:
            run.report.update(status="FAIL", error=str(exc) or "interrupted")
            print("run failed:", repr(exc), file=sys.stderr, flush=True)
        finally:
            for s in old:
                signal.signal(s, signal.SIG_IGN)
            for action in (run.stop, run.restore, run.restore_tv_state):
                try:
                    action()
                except Exception as exc:
                    run.report.setdefault("cleanup_errors",[]).append(str(exc))
                    run.report["status"] = "FAIL"
            try:
                (run.out/"host.log").write_text(run.cmd(["journalctl","-u",profile["journal_unit"],"--since",run.started,"--no-pager","-o","short-iso-precise"]))
            except Exception as exc:
                run.report["journal_error"] = str(exc)
                run.report["status"] = "FAIL"
            if run.report.get("cleanup_errors"):
                run.report["cleanup_complete"] = False
            if run.tv_state is None or run.tv_state.state is None:
                run.report["next_action"] = "No TV state was changed by the state guard. Resolve the reported error before retrying; do not use a failed run as performance evidence."
            elif run.tv_state.registry.exists():
                run.report["next_action"] = "Stop only the owned test through its normal UI, then run: " + run.tv_state.next_action(profile["device"])
            elif run.report.get("cleanup_errors"):
                run.report["next_action"] = "TV audio is restored, but review cleanup_errors and finish the listed restoration before another run."
            else:
                run.report["next_action"] = "TV state is restored. Inspect matched client/game evidence before drawing performance conclusions; no action is required on the TV."
            run.save("report.json",run.report)
            for s, handler in old.items():
                signal.signal(s,handler)
        print(json.dumps({"status":run.report["status"],"report":str(run.out/"report.json"),"next_action":run.report["next_action"]}))
        return 0 if run.report["status"] == "PASS" else 1


if __name__ == "__main__":
    raise SystemExit(main())
