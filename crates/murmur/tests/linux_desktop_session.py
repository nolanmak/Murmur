"""The real `murmur run` window in a real X11 session, with everything outside
it synthetic: a generated tone for a microphone and a loopback server for the
transcription engine. No audio device, key or network is used.

Run inside a disposable X11 session with a window manager and a session bus
(CI does this under Xvfb). Needs GTK 3, PyGObject, the Atspi typelib and
xdotool. Set MURMUR_BIN to the built binary.
"""
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import signal
import subprocess
import tempfile
import threading
import time
import unittest

import gi

gi.require_version("Atspi", "2.0")
from gi.repository import Atspi

TEXT = "Fixture café 42."
SESSIONS = int(os.environ.get("MURMUR_SESSIONS", "10"))
PACTL = """#!/bin/sh
case "$1" in
  get-default-source) echo fixture_microphone ;;
  get-source-mute) echo "Mute: no" ;;
  *) exit 1 ;;
esac
"""
# A quiet square wave at the rate a device would deliver it, until killed or
# told that the device has gone.
PAREC = """#!/usr/bin/env python3
import os, sys, time
block = (b"\\x00\\x10" * 40 + b"\\x00\\xf0" * 40) * 4
while not os.path.exists(os.environ["FIXTURE_UNPLUGGED"]):
    sys.stdout.buffer.write(block)
    sys.stdout.flush()
    time.sleep(0.02)
"""


class Engine(BaseHTTPRequestHandler):
    def reply(self, value):
        body = json.dumps(value).encode()
        self.send_response(200)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        self.reply({"status": "ok"})

    def do_POST(self):
        self.rfile.read(int(self.headers["Content-Length"]))
        self.server.requests += 1
        self.server.release.wait(10)
        try:
            self.reply({"text": TEXT + "\n"})
        except BrokenPipeError:
            pass  # Cancelling closes the request.

    def log_message(self, *_):
        pass


def descendants(node):
    yield node
    for index in range(node.get_child_count()):
        child = node.get_child_at_index(index)
        if child is not None:
            yield from descendants(child)


class DesktopSession(unittest.TestCase):
    def setUp(self):
        self.engine = ThreadingHTTPServer(("127.0.0.1", 0), Engine)
        self.engine.requests = 0
        self.engine.release = threading.Event()
        self.engine.release.set()
        threading.Thread(target=self.engine.serve_forever, daemon=True).start()
        self.addCleanup(self.engine.server_close)
        self.addCleanup(self.engine.shutdown)

        home = tempfile.TemporaryDirectory()
        self.addCleanup(home.cleanup)
        root = Path(home.name)
        for name, script in (("pactl", PACTL), ("parec", PAREC)):
            path = root / "bin" / name
            path.parent.mkdir(exist_ok=True)
            path.write_text(script)
            path.chmod(0o755)
        settings = root / "Library/Application Support/Murmur/speech.json"
        settings.parent.mkdir(parents=True)
        settings.write_text(json.dumps({
            "provider": "local-whisper",
            "local_endpoint": f"http://127.0.0.1:{self.engine.server_port}",
        }))
        self.unplugged = root / "unplugged"
        env = {k: v for k, v in os.environ.items()
               if k in ("DISPLAY", "XAUTHORITY", "DBUS_SESSION_BUS_ADDRESS",
                        "XDG_SESSION_TYPE", "AT_SPI_BUS_ADDRESS", "LANG")}
        self.murmur = subprocess.Popen(
            [os.environ["MURMUR_BIN"], "run"], cwd=root,
            env={**env, "HOME": str(root), "PATH": f"{root}/bin:/usr/bin:/bin",
                 "GTK_MODULES": "", "NO_AT_BRIDGE": "0",
                 "FIXTURE_UNPLUGGED": str(self.unplugged)})
        self.addCleanup(self.end)
        self.window = self.until(self.find_window, "the Murmur window")
        self.status("Idle")

    def end(self):
        subprocess.run(["xdotool", "keyup", "Control_L"], check=False)
        if self.murmur.poll() is None:
            self.murmur.send_signal(signal.SIGTERM)
            self.murmur.wait(10)

    def until(self, check, what, timeout=15):
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            self.assertIsNone(self.murmur.poll(), "murmur exited")
            try:
                if (value := check()) is not None:
                    return value
            except gi.repository.GLib.Error:
                pass  # The accessible tree changes while it is read.
            time.sleep(0.02)
        self.fail(f"timed out waiting for {what}; window: {self.texts()}")

    @staticmethod
    def find_window():
        desktop = Atspi.get_desktop(0)
        for index in range(desktop.get_child_count()):
            app = desktop.get_child_at_index(index)
            for child in range(app.get_child_count() if app else 0):
                window = app.get_child_at_index(child)
                if window is not None and window.get_name() == "Murmur":
                    return window
        return None

    def texts(self):
        return [node.get_name() for node in descendants(self.window)
                if node.get_role() == Atspi.Role.LABEL]

    def status(self, text, timeout=15):
        self.until(lambda: True if text in self.texts() else None, f"status {text!r}", timeout)

    def button(self, name):
        def ready():
            for node in descendants(self.window):
                node.clear_cache()
                if (node.get_role() == Atspi.Role.PUSH_BUTTON and node.get_name() == name
                        and node.get_state_set().contains(Atspi.StateType.SENSITIVE)):
                    return node
            return None
        self.assertTrue(self.until(ready, f"button {name!r}").do_action(0))

    def transcript(self):
        for node in descendants(self.window):
            if node.get_name() == "Transcript review":
                return Atspi.Text.get_text(node, 0, -1)
        return ""

    def reviewed(self):
        self.status("Review transcript")
        self.assertEqual(self.transcript(), TEXT)

    def test_repeated_manual_sessions_then_a_clean_exit(self):
        for session in range(SESSIONS):
            with self.subTest(session=session):
                self.button("Start")
                self.status("Recording")
                time.sleep(0.2)
                self.button("Stop")
                self.reviewed()
        self.assertEqual(self.engine.requests, SESSIONS)
        # Ask the window manager to close it, as a user would. xdotool's
        # windowclose destroys the window under the application instead.
        subprocess.run(["xdotool", "search", "--name", "^Murmur$",
                        "windowactivate", "--sync"], check=True, timeout=10)
        subprocess.run(["xdotool", "key", "alt+F4"], check=True)
        self.assertEqual(self.murmur.wait(10), 0)

    def test_held_control_records_and_release_finishes_once(self):
        subprocess.run(["xdotool", "keydown", "Control_L"], check=True)
        self.status("Recording")
        subprocess.run(["xdotool", "keyup", "Control_L"], check=True)
        self.reviewed()
        self.assertEqual(self.engine.requests, 1)

    def test_a_quick_control_tap_records_nothing(self):
        subprocess.run(["xdotool", "key", "Control_L"], check=True)
        time.sleep(0.8)
        self.assertIn("Idle", self.texts())
        self.assertEqual(self.engine.requests, 0)

    def test_a_cancelled_result_never_appears_and_the_next_one_works(self):
        self.engine.release.clear()
        self.button("Start")
        self.status("Recording")
        time.sleep(0.2)
        self.button("Stop")
        self.status("Processing…")
        self.until(lambda: self.engine.requests or None, "the engine request")
        self.button("Cancel")
        self.status("Cancelled")
        self.engine.release.set()
        time.sleep(0.5)
        self.assertIn("Cancelled", self.texts())
        self.assertEqual(self.transcript(), "")
        self.button("Start")
        self.status("Recording")
        time.sleep(0.2)
        self.button("Stop")
        self.reviewed()

    def test_losing_the_microphone_ends_with_an_error_and_recovers(self):
        self.button("Start")
        self.status("Recording")
        self.unplugged.touch()
        self.status("Dictation unavailable")
        self.assertEqual(self.transcript(), "")
        self.assertEqual(self.engine.requests, 0)
        self.unplugged.unlink()
        self.button("Start")
        self.status("Recording")
        time.sleep(0.2)
        self.button("Stop")
        self.reviewed()


if __name__ == "__main__":
    unittest.main()
