import unittest
from types import SimpleNamespace

from src.platform.wayland_adapter import Adapter, LiveShortcut, Phase, REVIEW_TEXT, ShortcutPortal


class FakePortal:
    def __init__(self, adapter, version):
        self.adapter = adapter
        self.version = version

    def start(self):
        return self.adapter.begin_shortcut(self.version)

    def bind(self, result):
        self.adapter.bound(result)

    def signal(self, name):
        self.adapter.signal(name)

    def revoke(self):
        self.adapter.revoke()


class AdapterTests(unittest.TestCase):
    def setUp(self):
        self.adapter = Adapter()

    def test_missing_and_unsupported_portals_leave_manual_recording_available(self):
        for version in (None, 0):
            with self.subTest(version=version):
                self.assertFalse(FakePortal(self.adapter, version).start())
                self.assertIn("manual", self.adapter.shortcut_status)
                self.adapter.toggle_manual()
                self.assertEqual(self.adapter.phase, Phase.MANUAL)
                self.adapter.toggle_manual()
                self.assertEqual(self.adapter.review, REVIEW_TEXT)

    def test_denied_binding_never_arms_shortcut(self):
        for response, reason in ((1, "cancelled"), (2, "denied")):
            with self.subTest(response=response):
                adapter = Adapter()
                portal = FakePortal(adapter, 1)
                self.assertTrue(portal.start())
                portal.bind(response)
                portal.signal("Activated")
                self.assertEqual(adapter.phase, Phase.IDLE)
                self.assertIn(reason, adapter.shortcut_status)
                adapter.toggle_manual()
                self.assertEqual(adapter.phase, Phase.MANUAL)

    def test_activation_waits_for_successful_binding_release_never_stops(self):
        portal = FakePortal(self.adapter, 2)
        self.assertTrue(portal.start())
        portal.signal("Activated")
        self.assertEqual(self.adapter.phase, Phase.IDLE)
        portal.bind(0)
        self.assertEqual(self.adapter.phase, Phase.IDLE)
        portal.signal("Activated")
        self.assertEqual(self.adapter.phase, Phase.SHORTCUT)
        portal.signal("Deactivated")
        self.assertEqual(self.adapter.phase, Phase.SHORTCUT)
        portal.signal("Activated")
        self.assertEqual(self.adapter.review, REVIEW_TEXT)

    def test_revocation_ignores_late_signals_and_responses(self):
        portal = FakePortal(self.adapter, 1)
        portal.start()
        portal.bind(0)
        portal.signal("Activated")
        portal.revoke()
        portal.bind(0)
        portal.signal("Activated")
        self.assertEqual(self.adapter.phase, Phase.IDLE)
        self.assertIsNone(self.adapter.review)
        self.assertIn("revoked", self.adapter.shortcut_status)
        self.adapter.toggle_manual()
        self.adapter.toggle_manual()
        self.assertEqual(self.adapter.review, REVIEW_TEXT)

    def test_clipboard_only_runs_on_copy_and_failure_keeps_review(self):
        calls = []

        def rejected(text):
            calls.append(text)
            return False

        self.adapter.copy(rejected)
        self.assertEqual(calls, [])
        self.adapter.toggle_manual()
        self.adapter.toggle_manual()
        self.assertEqual(calls, [])
        self.adapter.copy(rejected)
        self.assertEqual(calls, [REVIEW_TEXT])
        self.assertEqual(self.adapter.review, REVIEW_TEXT)
        self.assertIn("Clipboard write failed", self.adapter.copy_status)
        self.adapter.copy(lambda text: calls.append(text) or True)
        self.assertEqual(calls, [REVIEW_TEXT, REVIEW_TEXT])
        self.assertIn("Paste manually", self.adapter.copy_status)


class LiveShortcutTests(unittest.TestCase):
    def setUp(self):
        self.commands = []
        self.shortcut = LiveShortcut(self.commands.append)

    def test_portal_activation_obeys_live_controls_and_waits_for_next_view(self):
        self.assertTrue(self.shortcut.begin_shortcut(1))
        self.shortcut.update({"start": True, "stop": False})
        self.shortcut.signal("Activated")
        self.assertEqual(self.commands, [])

        self.shortcut.bound(0)
        self.shortcut.signal("Activated")
        self.shortcut.signal("Activated")
        self.assertEqual(self.commands, ["start"])

        self.shortcut.update({"start": False, "stop": True})
        self.shortcut.signal("Deactivated")
        self.assertEqual(self.commands, ["start"])
        self.shortcut.signal("Activated")
        self.assertEqual(self.commands, ["start", "stop"])

        self.shortcut.update({"start": False, "stop": False})
        self.shortcut.signal("Activated")
        self.assertEqual(self.commands, ["start", "stop"])

    def test_revocation_leaves_live_recording_to_manual_controls(self):
        self.shortcut.begin_shortcut(1)
        self.shortcut.bound(0)
        self.shortcut.update({"start": False, "stop": True})
        self.shortcut.revoke()
        self.shortcut.signal("Activated")
        self.assertEqual(self.commands, [])
        self.assertIn("manual", self.shortcut.shortcut_status)


class PortalRequestTests(unittest.TestCase):
    def test_response_before_method_reply_requires_matching_handle(self):
        for matches in (True, False):
            with self.subTest(matches=matches):
                adapter = Adapter()
                completed = []
                portal = ShortcutPortal(
                    SimpleNamespace(
                        DBusSignalFlags=SimpleNamespace(NONE=0),
                        DBusCallFlags=SimpleNamespace(NONE=0),
                    ),
                    SimpleNamespace(
                        Variant=lambda signature, value: value,
                        VariantType=SimpleNamespace(new=lambda signature: signature),
                        timeout_add_seconds=lambda seconds, callback: 42,
                        source_remove=lambda timer: None,
                    ),
                    adapter,
                    lambda: None,
                )
                calls = []
                subscriptions = {}

                def subscribe(sender, interface, signal, path, arg0, flags, callback):
                    subscriptions[path] = callback
                    return path

                portal.bus = SimpleNamespace(
                    get_unique_name=lambda: ":1.9",
                    signal_subscribe=subscribe,
                    signal_unsubscribe=lambda path: subscriptions.pop(path),
                    call=lambda *args: calls.append(args),
                    call_finish=lambda result: SimpleNamespace(unpack=lambda: (result,)),
                    is_closed=lambda: False,
                )
                portal.request("CreateSession", "(a{sv})", (), {}, lambda *r: completed.append(r))
                path, received = next(iter(subscriptions.items()))
                self.assertIn("/request/1_9/murmur_", path)
                response = SimpleNamespace(unpack=lambda: (0, {}))
                received(None, None, None, None, None, response)
                self.assertEqual(completed, [])
                reply = calls[0][-2]
                reply(portal.bus, path if matches else "/unexpected", None)
                self.assertEqual(completed, [(0, {})] if matches else [])
                self.assertEqual(subscriptions, {})
                self.assertEqual(portal.closed, not matches)


if __name__ == "__main__":
    unittest.main()
