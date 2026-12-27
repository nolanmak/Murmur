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
# The audio server: its sources, its default, and a feed of change events, each
# a file the test can edit.
PACTL = """#!/bin/sh
cd "$FIXTURE_AUDIO" || exit 1
case "$*" in
  get-default-source) cat default ;;
  "get-source-mute "*) grep -q "\\"$2\\"" sources && echo "Mute: no" ;;
  "--format=json list sources") cat sources ;;
  subscribe) exec tail -n 0 -f events ;;
  *) exit 1 ;;
esac
"""
# A quiet square wave at the rate a device would deliver it, until killed or
# until its device has gone.
PAREC = """#!/usr/bin/env python3
import os, sys, time
os.chdir(os.environ["FIXTURE_AUDIO"])
device = sys.argv[sys.argv.index("--device") + 1]
with open("recorded", "a") as log:
    log.write(device + "\\n")
block = (b"\\x00\\x10" * 40 + b"\\x00\\xf0" * 40) * 4
while f'"{device}"' in open("sources").read():
    sys.stdout.buffer.write(block)
    sys.stdout.flush()
    time.sleep(0.02)
"""
DESK, HEADSET = "alsa_input.usb-desk", "bluez_input.headset"

# Another application, with the kinds of field a dictation can land in. Its
# clipboard starts with something of the user's.
TARGET = """
import gi
gi.require_version("Gtk", "3.0")
gi.require_version("Gdk", "3.0")
from gi.repository import Gdk, Gtk
window = Gtk.Window(title="Fixture target")
box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL)
window.add(box)
for name in ("plain", "other", "password"):
    entry = Gtk.Entry(visibility=name != "password")
    if name == "password":
        entry.set_input_purpose(Gtk.InputPurpose.PASSWORD)
    entry.get_accessible().set_name(name)
    box.add(entry)
area = Gtk.TextView()
area.get_accessible().set_name("editor")
box.add(area)
window.show_all()
Gtk.Clipboard.get(Gdk.SELECTION_CLIPBOARD).set_text("copied before", -1)
Gtk.main()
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
        self.audio = root / "audio"
        self.audio.mkdir()
        self.connect(DESK, HEADSET)
        (self.audio / "default").write_text(DESK)
        (self.audio / "events").touch()
        (self.audio / "recorded").touch()
        self.root = root
        self.launch()

    def launch(self):
        root = self.root
        env = {k: v for k, v in os.environ.items()
               if k in ("DISPLAY", "XAUTHORITY", "DBUS_SESSION_BUS_ADDRESS",
                        "XDG_SESSION_TYPE", "AT_SPI_BUS_ADDRESS", "LANG")}
        self.murmur = subprocess.Popen(
            [os.environ["MURMUR_BIN"], "run"], cwd=root,
            env={**env, "HOME": str(root), "PATH": f"{root}/bin:/usr/bin:/bin",
                 "GTK_MODULES": "", "NO_AT_BRIDGE": "0",
                 "FIXTURE_AUDIO": str(self.audio)})
        self.addCleanup(self.end)
        self.window = self.until(self.find_window, "the Murmur window")
        self.status("Idle")

    def end(self):
        subprocess.run(["xdotool", "keyup", "Control_L"], check=False)
        if self.murmur.poll() is None:
            self.murmur.send_signal(signal.SIGTERM)
            self.murmur.wait(10)

    def connect(self, *names):
        """Make these the microphones, beside the speakers' monitor."""
        sources = [{"name": name, "description": f"Fixture {name.split('.')[-1]}",
                    "monitor_source": "", "properties": {"device.class": "sound"}}
                   for name in names]
        sources.append({"name": "speakers.monitor", "description": "Monitor of Speakers",
                        "monitor_source": "speakers", "properties": {"device.class": "monitor"}})
        (self.audio / "sources").write_text(json.dumps(sources))

    def event(self, line):
        with open(self.audio / "events", "a") as events:
            events.write(line + "\n")

    def recorded(self):
        return (self.audio / "recorded").read_text().split()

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
    def find_window(title="Murmur"):
        desktop = Atspi.get_desktop(0)
        for index in range(desktop.get_child_count()):
            app = desktop.get_child_at_index(index)
            for child in range(app.get_child_count() if app else 0):
                window = app.get_child_at_index(child)
                if window is not None and window.get_name() == title:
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
        self.connect(HEADSET)
        self.status("Dictation unavailable")
        self.assertEqual(self.transcript(), "")
        self.assertEqual(self.engine.requests, 0)
        self.connect(DESK, HEADSET)
        self.button("Start")
        self.status("Recording")
        time.sleep(0.2)
        self.button("Stop")
        self.reviewed()

    def dictate(self):
        self.button("Start")
        self.status("Recording")
        time.sleep(0.2)
        self.button("Stop")
        self.reviewed()

    def microphones(self):
        """The choices in the microphone list, by label."""
        def find():
            for node in descendants(self.window):
                if node.get_name() == "Microphone":
                    return node
            return None
        box = self.until(find, "the microphone list")
        self.assertTrue(box.do_action(0))  # Opens the list, which refreshes it.
        return {node.get_name(): node for node in descendants(box)
                if node.get_role() == Atspi.Role.MENU_ITEM}

    def choose(self, label):
        item = self.until(lambda: self.microphones().get(label), f"microphone {label!r}")
        self.assertTrue(item.do_action(0))

    def test_a_chosen_microphone_is_used_and_remembered(self):
        self.dictate()
        self.assertEqual(self.recorded(), [DESK], "the system default")
        self.assertEqual(sorted(self.microphones()),
                         ["Fixture headset", "Fixture usb-desk", "System default"],
                         "never what the speakers are playing")
        self.choose("Fixture headset")
        self.dictate()
        self.end()
        self.launch()
        self.dictate()
        self.assertEqual(self.recorded(), [DESK, HEADSET, HEADSET])
        self.choose("System default")
        self.dictate()
        self.assertEqual(self.recorded()[-1], DESK)

    def test_a_missing_choice_is_an_error_and_not_another_microphone(self):
        self.choose("Fixture headset")
        self.dictate()
        self.connect(DESK)
        self.button("Start")
        self.status("Dictation unavailable")
        self.assertEqual(self.recorded(), [HEADSET])
        self.choose("Fixture usb-desk")
        self.dictate()
        self.assertEqual(self.recorded(), [HEADSET, DESK])

    def test_changing_the_default_microphone_ends_a_dictation_that_follows_it(self):
        self.button("Start")
        self.status("Recording")
        # Other events are not a reason to stop.
        self.event("Event 'change' on sink-input #7")
        self.event("Event 'change' on source #1")
        time.sleep(0.5)
        self.assertIn("Recording", self.texts())
        (self.audio / "default").write_text(HEADSET)
        self.event("Event 'change' on server #-1")
        self.status("Dictation unavailable")
        self.assertEqual(self.engine.requests, 0)
        self.dictate()
        self.assertEqual(self.recorded(), [DESK, HEADSET])

    def test_a_chosen_microphone_ignores_the_default_changing(self):
        self.choose("Fixture headset")
        self.button("Start")
        self.status("Recording")
        (self.audio / "default").write_text("alsa_input.other")
        self.event("Event 'change' on server #-1")
        time.sleep(0.5)
        self.button("Stop")
        self.reviewed()

    def target(self):
        """Open the other application and return its accessible fields."""
        process = subprocess.Popen(["/usr/bin/python3", "-c", TARGET])
        self.addCleanup(process.wait, 10)
        self.addCleanup(process.terminate)
        window = self.until(lambda: self.find_window("Fixture target"), "the target")
        return {node.get_name(): node for node in descendants(window)
                if node.get_role() in (Atspi.Role.TEXT, Atspi.Role.PASSWORD_TEXT)}

    def focus(self, field):
        subprocess.run(["xdotool", "search", "--name", "^Fixture target$",
                        "windowactivate", "--sync"], check=True, timeout=10)
        self.assertTrue(field.grab_focus())

        def focused():
            field.clear_cache()
            return field.get_state_set().contains(Atspi.StateType.FOCUSED) or None
        self.until(focused, "focus in the target")
        time.sleep(0.2)  # Past the poll that quarantines a focus change.

    @staticmethod
    def content(field):
        return Atspi.Text.get_text(field, 0, -1)

    @staticmethod
    def clipboard():
        """The clipboard as an unrelated application reads it."""
        return subprocess.run(
            ["/usr/bin/python3", "-c", """
import gi
gi.require_version("Gtk", "3.0")
gi.require_version("Gdk", "3.0")
from gi.repository import Gdk, Gtk
print(Gtk.Clipboard.get(Gdk.SELECTION_CLIPBOARD).wait_for_text())
"""], check=True, timeout=10, capture_output=True, text=True).stdout.strip()

    def hold(self, while_held=lambda: None):
        subprocess.run(["xdotool", "keydown", "Control_L"], check=True)
        self.status("Recording")
        while_held()
        subprocess.run(["xdotool", "keyup", "Control_L"], check=True)

    def test_a_held_dictation_lands_once_in_the_field_it_started_in(self):
        fields = self.target()
        for name in ("plain", "editor"):
            with self.subTest(field=name):
                self.focus(fields[name])
                self.hold()
                self.status("Paste sent")
                self.until(lambda: self.content(fields[name]) == TEXT or None, "the text")
                time.sleep(0.3)
                self.assertEqual(self.content(fields[name]), TEXT, "once, and no Return")
                self.assertEqual(self.clipboard(), TEXT)
                self.button("Restore clipboard")
                self.status("Clipboard restored")
                self.assertEqual(self.clipboard(), "copied before")
        self.assertEqual(self.content(fields["other"]), "")
        self.assertEqual(self.content(fields["password"]), "")

    def test_the_next_dictation_gives_the_clipboard_back_by_itself(self):
        fields = self.target()
        self.focus(fields["plain"])
        for count in (1, 2):
            self.hold()
            self.status("Paste sent")
            self.until(lambda: self.content(fields["plain"]) == TEXT * count or None, "the text")
        self.button("Restore clipboard")
        self.status("Clipboard restored")
        self.assertEqual(self.clipboard(), "copied before")

    def test_a_password_field_gets_nothing(self):
        fields = self.target()
        self.focus(fields["password"])
        self.hold()
        self.reviewed()
        self.assertEqual(self.content(fields["password"]), "")
        self.assertEqual(self.clipboard(), "copied before")

    def test_moving_to_another_field_before_the_result_gets_nothing(self):
        fields = self.target()
        self.engine.release.clear()
        self.focus(fields["plain"])
        self.hold()
        self.until(lambda: self.engine.requests or None, "the engine request")
        self.focus(fields["other"])
        self.engine.release.set()
        self.reviewed()
        for field in fields.values():
            self.assertEqual(self.content(field), "")
        self.assertEqual(self.clipboard(), "copied before")

    def test_leaving_the_window_before_the_result_cancels(self):
        fields = self.target()
        self.engine.release.clear()
        self.focus(fields["plain"])
        self.hold()
        self.until(lambda: self.engine.requests or None, "the engine request")
        subprocess.run(["xdotool", "search", "--name", "^Fixture target$", "windowclose"],
                       check=True)
        self.status("Cancelled")
        self.engine.release.set()
        time.sleep(0.5)
        self.assertIn("Cancelled", self.texts())
        self.assertEqual(self.transcript(), "")


if __name__ == "__main__":
    unittest.main()
