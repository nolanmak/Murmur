"""Native GTK layout regression using synthetic text only.

Run from a Linux graphical session with PyGObject and GTK 3 installed.
Set MURMUR_SCREENSHOTS to an existing directory to save renderer previews.
"""
import os
from pathlib import Path
import runpy
import time
import unittest

ROOT = Path(__file__).resolve().parents[1]
UI = runpy.run_path(str(ROOT / "src/platform/linux/window.py"))
Gtk, Gdk = UI["Gtk"], UI["Gdk"]
WINDOW = UI["window"]
LONG_ERROR = ("Microphone unavailable. Allow microphone access in Sound Settings. "
              "Then reconnect the input device and retry. ") * 10 + "x" * 240
LONG_NAME = "Fixture Conference Speakerphone Pro (USB Audio) Mono Fallback"
SYNTHETIC = "Synthetic transcript for the Murmur desktop indicator."
STATES = (
    ("Idle", "Use Start to dictate.", "", True, False, False),
    ("Starting microphone…", "", "", False, False, True),
    ("Recording", "", "", False, True, True),
    ("Processing…", "", "", False, False, True),
    ("Cancelled", "No transcript was delivered.", "", True, False, False),
    ("Review transcript", "Select Copy transcript.", SYNTHETIC, True, False, False),
    ("Transcript copied", "Paste into your destination app.", SYNTHETIC, True, False, False),
    ("Inserting…", "", SYNTHETIC, False, False, False),
    ("Paste sent", "Check that the text arrived. If it did not, copy it from below. "
     "Restore clipboard puts back what you had copied before.", SYNTHETIC, True, False, False),
    ("Delivery not confirmed", "The text may already be in your document.", SYNTHETIC, True, False, False),
    ("No speech detected", "Check the input level.", "", True, False, False),
    ("Dictation unavailable", LONG_ERROR, "", True, False, False),
    ("Microphone needs attention", "Close and reopen Murmur.", "", False, False, False),
)


def settle():
    while Gtk.events_pending():
        Gtk.main_iteration_do(False)


class IndicatorLayout(unittest.TestCase):
    def test_states_fit_and_long_error_scrolls(self):
        # A button fades between enabled and disabled; picture the end of it.
        Gtk.Settings.get_default().set_property("gtk-enable-animations", False)
        WINDOW.set_default_size(280, 260)
        WINDOW.show_all()
        for status, detail, transcript, start, stop, cancel in STATES:
            with self.subTest(status=status):
                UI["render"](dict(status=status, detail=detail, transcript=transcript,
                                  start=start, stop=stop, cancel=cancel, copy=bool(transcript),
                                  restore=status == "Paste sent", choose=not cancel,
                                  inputs=[dict(name="fixture", label=LONG_NAME)], input="fixture"))
                # Allocate synchronously, including after a review pane is shown.
                WINDOW.check_resize()
                settle()
                pill = UI["status"]
                if scale := os.environ.get("GDK_SCALE"):
                    self.assertEqual(pill.get_scale_factor(), int(scale))
                self.assertEqual(pill.get_text(), status)
                width, height = pill.get_layout().get_pixel_size()
                self.assertLessEqual(width, pill.get_allocated_width())
                self.assertLessEqual(height, pill.get_allocated_height())
                if detail == LONG_ERROR:
                    buffer = UI["detail"]
                    self.assertEqual(buffer.get_text(*buffer.get_bounds(), True), LONG_ERROR)
                    scroll = UI["detail_box"]
                    self.assertFalse(scroll.get_hscrollbar().get_child_visible())
                    adjustment = scroll.get_vadjustment()
                    self.assertGreater(adjustment.get_upper(), adjustment.get_page_size())
                if directory := os.environ.get("MURMUR_SCREENSHOTS"):
                    surface = WINDOW.get_window()
                    painted = []
                    clock = surface.get_frame_clock()
                    handler = clock.connect("after-paint", lambda *_: painted.append(True))
                    WINDOW.queue_draw()
                    # Without this the picture is of the state before.
                    deadline = time.monotonic() + 5
                    while not painted and time.monotonic() < deadline:
                        settle()
                    clock.disconnect(handler)
                    self.assertTrue(painted, "the window was not drawn")
                    screenshot = Gdk.pixbuf_get_from_window(
                        surface, 0, 0, surface.get_width(), surface.get_height()
                    )
                    name = status.rstrip("…").lower().replace(" ", "-")
                    path = Path(directory) / f"{name}-{surface.get_scale_factor()}x.png"
                    screenshot.savev(str(path), "png", [], [])


if __name__ == "__main__":
    unittest.main()
