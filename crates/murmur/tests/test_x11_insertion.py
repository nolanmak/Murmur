import unittest
import sys
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import Mock, call

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "src" / "platform"))

from x11_insertion import Delivery, Observation, X11


class Backend:
    def __init__(self):
        self.focus = Observation((1, 2, "app", "/field"), "editable")
        self.revision = 1
        self.pastes = []
        self.restores = []
        self.on_claim = lambda: None

    def observe(self):
        return self.focus

    begin = observe

    def owner(self):
        return self.revision

    def snapshot(self):
        return (self.revision, {"image/png": b"fixture", "UTF8_STRING": b"old"})

    def claim(self, expected, data):
        if self.revision != expected:
            return None
        self.revision += 1
        self.data = data
        claimed = self.revision
        self.on_claim()
        return claimed

    def dispatch(self, target, owner):
        if self.revision != owner or self.observe() != target:
            return False
        self.pastes.append(self.data)
        return True

    def restore(self, expected, saved):
        if self.revision != expected:
            return False
        self.restores.append(saved)
        return True


class InsertionTests(unittest.TestCase):
    def test_unicode_one_dispatch_and_restore_all_formats(self):
        backend = Backend()
        delivery = Delivery(backend, "gui")
        fixture = "Café — 東京! '$(example)'"
        self.assertEqual(delivery.finish(fixture), "paste-attempted")
        self.assertEqual(delivery.finish(fixture), "inactive")
        self.assertEqual(backend.pastes, [fixture.encode()])
        self.assertEqual(delivery.restore(), "restored")
        self.assertEqual(backend.restores, [backend.snapshot()[1]])

    def test_original_field_must_still_be_safe(self):
        for observation in (
            Observation((1, 2, "app", "/other"), "editable"),
            Observation((1, 2, "app", "/field"), "password"),
            Observation(None, "unknown"),
        ):
            with self.subTest(observation=observation):
                backend = Backend()
                delivery = Delivery(backend, "gui")
                backend.focus = observation
                self.assertEqual(delivery.finish("fixture"), "review")
                self.assertEqual(backend.revision, 1)
                self.assertFalse(backend.pastes)

    def test_focus_change_during_clipboard_claim_restores(self):
        backend = Backend()
        delivery = Delivery(backend, "gui")
        backend.on_claim = lambda: setattr(backend, "focus", Observation(None, "unknown"))
        self.assertEqual(delivery.finish("fixture"), "review-restored")
        self.assertFalse(backend.pastes)
        self.assertEqual(backend.restores, [backend.snapshot()[1]])

    def test_new_clipboard_owner_wins(self):
        backend = Backend()
        delivery = Delivery(backend, "gui")
        self.assertEqual(delivery.finish("fixture"), "paste-attempted")
        backend.revision += 1
        self.assertEqual(delivery.restore(), "clipboard-changed")
        self.assertFalse(backend.restores)

    def test_cancellation_and_multiline_never_claim(self):
        backend = Backend()
        delivery = Delivery(backend, "gui")
        delivery.cancel()
        self.assertEqual(delivery.finish("fixture"), "inactive")
        self.assertEqual(Delivery(backend, "gui").finish("a\nb"), "review")
        self.assertEqual(backend.revision, 1)

    def test_unicode_line_and_paragraph_separators_require_review(self):
        for separator in ("\u2028", "\u2029"):
            with self.subTest(separator=repr(separator)):
                backend = Backend()
                delivery = Delivery(backend, "gui")
                self.assertEqual(delivery.finish(f"first{separator}second"), "review")
                self.assertFalse(backend.pastes)
                self.assertEqual(backend.revision, 1)

    def test_clipboard_change_before_dispatch_preserves_new_owner(self):
        backend = Backend()
        delivery = Delivery(backend, "gui")
        backend.on_claim = lambda: setattr(backend, "revision", 3)
        self.assertEqual(delivery.finish("fixture"), "review-clipboard-changed")
        self.assertFalse(backend.pastes)
        self.assertFalse(backend.restores)

    def test_review_copy_is_explicit_and_never_dispatches(self):
        backend = Backend()
        delivery = Delivery(backend, "terminal")
        self.assertEqual(delivery.finish("Café — 東京"), "review")
        self.assertEqual(backend.revision, 1)
        self.assertEqual(delivery.copy(), "copied")
        self.assertEqual(backend.data, "Café — 東京".encode())
        self.assertFalse(backend.pastes)

    def test_unknown_or_password_original_remains_review_only(self):
        for kind in ("unknown", "password"):
            with self.subTest(kind=kind):
                backend = Backend()
                focus = backend.focus
                backend.focus = Observation(None, kind)
                delivery = Delivery(backend, "gui")
                backend.focus = focus
                self.assertEqual(delivery.finish("fixture"), "review")
                self.assertFalse(backend.pastes)


class X11DispatchTests(unittest.TestCase):
    def setUp(self):
        self.backend = X11.__new__(X11)
        self.target = Observation((2, 3, "field"), "editable")
        self.backend.x = SimpleNamespace(
            KeyPress=2, KeyRelease=3, FocusOut=10, DestroyNotify=17, PropertyNotify=28
        )
        self.backend.xk = SimpleNamespace(string_to_keysym=lambda key: key)
        self.backend.display = Mock()
        self.backend.display.keysym_to_keycode.side_effect = {"Control_L": 37, "v": 55}.__getitem__
        self.backend.display.query_keymap.return_value = bytes(32)
        self.backend.xtest = Mock()
        self.backend.observe = lambda: self.target
        self.backend.owner = lambda: (10, 1)
        self.backend.lost_focus = False
        self.backend.focus_window = lambda: (2, 3)
        self.backend.root = SimpleNamespace(id=1)
        self.backend.watched_focus = 2
        self.backend.active_window = 99
        self.backend.selection_notify = 100
        self.backend.x.SelectionClear = 29
        self.backend.x.SelectionRequest = 30

    def test_dispatch_only_sends_gui_paste_press_and_release(self):
        backend = self.backend
        self.assertTrue(backend.dispatch(self.target, (10, 1)))
        self.assertEqual(backend.xtest.fake_input.call_args_list, [
            call(backend.display, 2, 37),
            call(backend.display, 2, 55),
            call(backend.display, 3, 55),
            call(backend.display, 3, 37),
        ])
        backend.display.ungrab_server.assert_called_once()

    def test_last_x_window_check_blocks_dispatch(self):
        backend = self.backend
        backend.focus_window = lambda: (4, 5)
        self.assertFalse(backend.dispatch(self.target, (10, 1)))
        backend.xtest.fake_input.assert_not_called()
        backend.display.ungrab_server.assert_called_once()

    def test_active_window_change_invalidates_target_even_if_focus_returns(self):
        backend = self.backend
        backend.handle(SimpleNamespace(
            type=backend.x.PropertyNotify, window=backend.root, atom=backend.active_window,
        ))
        self.assertFalse(backend.dispatch(self.target, (10, 1)))
        backend.xtest.fake_input.assert_not_called()

    def test_unrelated_root_property_does_not_invalidate_target(self):
        backend = self.backend
        backend.handle(SimpleNamespace(
            type=backend.x.PropertyNotify, window=backend.root, atom=98,
        ))
        self.assertTrue(backend.dispatch(self.target, (10, 1)))


if __name__ == "__main__":
    unittest.main()
