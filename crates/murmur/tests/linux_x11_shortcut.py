"""Native XI2 smoke test. Run on Xorg with GTK 3, PyGObject and xdotool."""
from pathlib import Path
import runpy
import subprocess
import unittest

import gi

gi.require_version("Gtk", "3.0")
gi.require_version("GdkX11", "3.0")
from gi.repository import Gdk, GdkX11, Gtk

ROOT = Path(__file__).resolve().parents[1]
X11Shortcut = runpy.run_path(str(ROOT / "src/platform/linux/x11.py"))["X11Shortcut"]


class NativeShortcut(unittest.TestCase):
    def setUp(self):
        display = Gdk.Display.get_default()
        if not isinstance(display, GdkX11.X11Display):
            self.skipTest("Requires a native X11 desktop")
        self.windows = [Gtk.Window(), Gtk.Window()]
        self.keys = []
        for window in self.windows:
            self.addCleanup(window.destroy)
            window.connect("key-press-event", self.keypress)
            window.show_all()
        display.sync()
        # A window manager maps windows in its own time; focusing one before
        # then is an X error.
        for window in self.windows:
            self.xdotool("windowmap", "--sync", str(window.get_window().get_xid()))
        self.xdotool("windowfocus", "--sync", str(self.windows[0].get_window().get_xid()))
        self.shortcut = X11Shortcut(display.get_name())
        self.addCleanup(self.shortcut.close)
        self.addCleanup(self.xdotool, "keyup", "Control_L", "Control_R", "c", "Escape")
        self.assertEqual(self.poll(), ["x11 sample 0"])

    def keypress(self, _, event):
        self.keys.append((event.keyval, event.state))
        return False

    @staticmethod
    def xdotool(*args):
        subprocess.run(["xdotool", *args], check=True, timeout=5)

    def poll(self):
        lines = []
        self.shortcut.poll(lines.append)
        Gdk.Display.get_default().sync()
        while Gtk.events_pending():
            Gtk.main_iteration_do(False)
        return lines

    def test_passive_chord_overlap_and_escape(self):
        self.xdotool("keydown", "Control_L")
        self.assertEqual(self.poll(), ["x11 controls 1 0|sample 1"])
        self.xdotool("keydown", "Control_R")
        self.assertEqual(self.poll(), ["x11 controls 3 0|sample 3"])
        self.xdotool("keyup", "Control_L")
        self.assertEqual(self.poll(), ["x11 controls 2 0|sample 2"])
        self.xdotool("key", "c")
        self.assertEqual(self.poll(), ["x11 chord|sample 2"])
        self.assertTrue(any(key == Gdk.KEY_c and state & Gdk.ModifierType.CONTROL_MASK
                            for key, state in self.keys))
        self.xdotool("key", "Escape")
        self.assertEqual(self.poll(), ["x11 escape|sample 2"])
        self.xdotool("keyup", "Control_R")
        self.assertEqual(self.poll(), ["x11 controls 0 0|sample 0"])

    def test_focus_change_quarantines_held_control(self):
        self.xdotool("keydown", "Control_L")
        self.assertEqual(self.poll(), ["x11 controls 1 0|sample 1"])
        self.xdotool("windowfocus", str(self.windows[1].get_window().get_xid()))
        self.assertEqual(self.poll(), ["x11 reset 1"])
        self.xdotool("keyup", "Control_L")
        self.assertEqual(self.poll(), ["x11 controls 0 0|sample 0"])


if __name__ == "__main__":
    unittest.main()
