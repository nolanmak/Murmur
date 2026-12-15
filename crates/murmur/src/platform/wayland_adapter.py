"""Wayland portal and explicit review/copy adapter with a synthetic GTK entry point."""

from enum import Enum, auto
from uuid import uuid4

REVIEW_TEXT = "Synthetic Wayland clipboard fixture · café."


class Phase(Enum):
    IDLE = auto()
    MANUAL = auto()
    SHORTCUT = auto()


class ShortcutBinding:
    def __init__(self):
        self.shortcut_status = "Use manual Start/Stop or enable a desktop shortcut."
        self.binding = False
        self.armed = False
        self.last_signal = ""

    def begin_shortcut(self, version):
        if version is None or version < 1:
            self.unavailable("GlobalShortcuts portal unavailable or unsupported")
            return False
        self.binding = True
        self.shortcut_status = "Waiting for desktop shortcut approval…"
        return True

    def bound(self, result):
        if not self.binding:
            return
        self.binding = False
        if result != 0:
            reason = "Shortcut setup cancelled" if result == 1 else "Shortcut denied or unavailable"
            self.unavailable(reason)
            return
        self.armed = True
        self.shortcut_status = "Desktop shortcut ready. Press once to start and again to stop."

    def unavailable(self, reason):
        self.binding = self.armed = False
        self.last_signal = ""
        self.shortcut_status = f"{reason}. Use manual Start/Stop or retry Enable shortcut."

    def revoke(self):
        self.unavailable("Desktop shortcut session revoked")

    def signal(self, name):
        if not self.armed:
            return
        self.last_signal = f"Last shortcut signal: {name}"
        if name == "Activated":
            self.activate()


class LiveShortcut(ShortcutBinding):
    """Route an approved activation through the latest Rust controller view."""

    def __init__(self, send):
        super().__init__()
        self.send = send
        self.command = None

    def update(self, view):
        self.command = "start" if view["start"] else "stop" if view["stop"] else None

    def activate(self):
        if self.command is not None:
            command, self.command = self.command, None
            self.send(command)


class Adapter(ShortcutBinding):
    def __init__(self, start=lambda: None, finish=lambda: REVIEW_TEXT, cancel=lambda: None):
        super().__init__()
        self.start = start
        self.finish = finish
        self.cancel = cancel
        self.phase = Phase.IDLE
        self.review = None
        self.copy_status = ""

    def unavailable(self, reason):
        super().unavailable(reason)
        if self.phase is Phase.SHORTCUT:
            self.phase = Phase.IDLE
            self.cancel()

    def activate(self):
        self._toggle(Phase.SHORTCUT)

    def toggle_manual(self):
        self._toggle(Phase.MANUAL)

    def _toggle(self, source):
        if self.phase is Phase.IDLE:
            self.start()
            self.phase = source
        else:
            self.phase = Phase.IDLE
            self.review = self.finish()
            self.copy_status = ""

    def copy(self, write):
        if self.review is None:
            return
        if write(self.review):
            self.copy_status = "Clipboard selection set. Paste manually into your chosen field."
        else:
            self.copy_status = "Clipboard write failed. Retry Copy or select the review text."


PORTAL = "org.freedesktop.portal.Desktop"
DESKTOP = "/org/freedesktop/portal/desktop"
SHORTCUTS = "org.freedesktop.portal.GlobalShortcuts"
REQUEST = "org.freedesktop.portal.Request"
SESSION = "org.freedesktop.portal.Session"
PROPERTIES = "org.freedesktop.DBus.Properties"
SHORTCUT_ID = "dictation-toggle"
CALL_TIMEOUT = 5000
APPROVAL_TIMEOUT = 120


class ShortcutPortal:
    """Owns a single portal attempt on the GTK main loop."""

    def __init__(self, gio, glib, adapter, render):
        self.gio, self.glib = gio, glib
        self.adapter, self.render = adapter, render
        self.bus = None
        self.proxy = None
        self.handlers = []
        self.owner = None
        self.session = None
        self.request_path = None
        self.subscriptions = set()
        self.timer = None
        self.closed = False

    def open(self, trigger):
        self.gio.DBusProxy.new_for_bus(
            self.gio.BusType.SESSION, self.gio.DBusProxyFlags.NONE, None, PORTAL, DESKTOP,
            SHORTCUTS, None, self._proxy_ready, trigger,
        )

    def _proxy_ready(self, _source, result, trigger):
        if self.closed:
            return
        try:
            self.proxy = self.gio.DBusProxy.new_for_bus_finish(result)
        except self.glib.Error:
            self.fail("Cannot reach the desktop portal")
            return
        self.bus = self.proxy.get_connection()
        self.owner = self.proxy.get_name_owner()
        version = self.proxy.get_cached_property("version")
        if not self.adapter.begin_shortcut(version.unpack() if self.owner and version else None):
            self.close()
            self.render()
            return
        self.handlers = [
            self.proxy.connect("notify::g-name-owner", self._owner_changed),
            self.proxy.connect("g-signal", self._shortcut_signal),
        ]
        sender = self.bus.get_unique_name()[1:].replace(".", "_")
        token = self._token()
        self.session = f"{DESKTOP}/session/{sender}/{token}"
        self.subscribe(SESSION, "Closed", self.session, self._revoked)
        self.render()
        self.request(
            "CreateSession", "(a{sv})", (),
            {"session_handle_token": self.glib.Variant("s", token)},
            lambda code, data: self._created(trigger, code, data),
        )

    def _owner_changed(self, proxy, _):
        if proxy.get_name_owner() != self.owner:
            self._revoked()

    def _revoked(self, *_):
        if not self.closed:
            self.close()
            self.adapter.revoke()
            self.render()

    def _shortcut_signal(self, _proxy, sender, name, parameters):
        if self.closed or sender != self.owner or name not in ("Activated", "Deactivated"):
            return
        session, shortcut, *_ = parameters.unpack()
        if session == self.session and shortcut == SHORTCUT_ID:
            self.adapter.signal(name)
            self.render()

    def _created(self, trigger, code, data):
        if code != 0:
            self._bound(code, {})
        elif data.get("session_handle") != self.session:
            self.fail("Desktop portal returned an unexpected session")
        else:
            shortcut = {
                "description": self.glib.Variant("s", "Start or stop Murmur review fixture"),
                "preferred_trigger": self.glib.Variant("s", trigger),
            }
            # An empty parent is valid for this standalone harness.
            self.request(
                "BindShortcuts", "(oa(sa{sv})sa{sv})",
                (self.session, [(SHORTCUT_ID, shortcut)], ""), {}, self._bound,
            )

    def _bound(self, code, data):
        if code == 0 and not any(item[0] == SHORTCUT_ID for item in data.get("shortcuts", [])):
            self.fail("Desktop did not bind the requested shortcut")
            return
        self.adapter.bound(code)
        if code != 0:
            self.close()
        self.render()

    @staticmethod
    def _token():
        return "murmur_" + uuid4().hex

    def subscribe(self, interface, signal, path, callback):
        subscription = self.bus.signal_subscribe(
            self.owner, interface, signal, path, None, self.gio.DBusSignalFlags.NONE, callback,
        )
        self.subscriptions.add(subscription)
        return subscription

    def request(self, method, signature, args, options, complete):
        token = self._token()
        sender = self.bus.get_unique_name()[1:].replace(".", "_")
        path = f"{DESKTOP}/request/{sender}/{token}"
        self.request_path = path
        options["handle_token"] = self.glib.Variant("s", token)
        response = None
        acknowledged = False

        def advance():
            # Response can arrive before the method reply.
            if self.request_path == path and acknowledged and response is not None:
                self.glib.source_remove(self.timer)
                self.timer = self.request_path = None
                self.bus.signal_unsubscribe(subscription)
                self.subscriptions.remove(subscription)
                complete(*response)

        def received(*signal):
            nonlocal response
            if not self.closed and self.request_path == path:
                response = signal[5].unpack()
                advance()

        def replied(bus, result, _):
            nonlocal acknowledged
            if self.closed:
                return
            try:
                (handle,) = bus.call_finish(result).unpack()
            except self.glib.Error:
                self.fail("Desktop portal call failed. Check the desktop portal backend")
                return
            if handle != path:
                self._close_handle(handle, REQUEST)
                self.fail("Desktop portal returned an unexpected request")
                return
            acknowledged = True
            advance()

        def expired():
            self.timer = None
            self.fail("Desktop shortcut approval timed out")
            return False

        subscription = self.subscribe(REQUEST, "Response", path, received)
        self.timer = self.glib.timeout_add_seconds(APPROVAL_TIMEOUT, expired)
        self.bus.call(
            self.owner, DESKTOP, SHORTCUTS, method,
            self.glib.Variant(signature, (*args, options)), self.glib.VariantType.new("(o)"),
            self.gio.DBusCallFlags.NONE, CALL_TIMEOUT, None, replied, None,
        )

    def fail(self, reason):
        self.close()
        self.adapter.unavailable(reason)
        self.render()

    def _close_handle(self, path, interface):
        if not self.bus.is_closed():
            self.bus.call(
                self.owner, path, interface, "Close", None, None,
                self.gio.DBusCallFlags.NONE, CALL_TIMEOUT, None, None, None,
            )

    def close(self):
        if self.closed:
            return
        self.closed = True
        for handler in self.handlers:
            self.proxy.disconnect(handler)
        self.handlers.clear()
        if self.timer is not None:
            self.glib.source_remove(self.timer)
        for subscription in self.subscriptions:
            self.bus.signal_unsubscribe(subscription)
        self.subscriptions.clear()
        if self.request_path:
            self._close_handle(self.request_path, REQUEST)
        if self.session:
            self._close_handle(self.session, SESSION)


def probe(gio, glib):
    """Report advertised capabilities without requesting a grant."""
    try:
        bus = gio.bus_get_sync(gio.BusType.SESSION, None)
    except glib.Error:
        print("Session bus unavailable. Open the fixture for manual Start/Stop.")
        return 1

    def property_value(interface, name):
        try:
            result = bus.call_sync(
                PORTAL, DESKTOP, PROPERTIES, "Get", glib.Variant("(ss)", (interface, name)),
                glib.VariantType.new("(v)"), gio.DBusCallFlags.NONE, CALL_TIMEOUT, None,
            )
        except glib.Error:
            return None
        (value,) = result.unpack()
        return value if isinstance(value, int) else None

    remote = "org.freedesktop.portal.RemoteDesktop"
    for interface in (SHORTCUTS, remote, "org.freedesktop.portal.Clipboard"):
        version = property_value(interface, "version")
        advertised = f"v{version}" if version else "unavailable or unsupported"
        print(f"{interface}: {advertised}")
        if interface == remote and version:
            devices = property_value(remote, "AvailableDeviceTypes")
            keyboard = "unknown" if devices is None else ("yes" if devices & 1 else "no")
            print(f"RemoteDesktop keyboard advertised: {keyboard}")
    print("Advertisement only. No authorization or text delivery verified.")
    return 0


def valid_trigger(trigger):
    key = trigger.rsplit("+", 1)[-1].strip().upper()
    return key not in {
        "", "CTRL", "CONTROL", "ALT", "SHIFT", "LOGO", "SUPER", "META", "NUM",
        "CONTROL_L", "CONTROL_R", "SHIFT_L", "SHIFT_R", "ALT_L", "ALT_R",
        "SUPER_L", "SUPER_R", "META_L", "META_R", "HYPER_L", "HYPER_R",
    }


def main():
    import argparse
    import os
    import sys

    parser = argparse.ArgumentParser(description="Murmur Wayland shortcut and clipboard fixture")
    parser.add_argument("--probe", action="store_true", help="report advertised portal versions")
    parser.add_argument(
        "--shortcut", default="CTRL+ALT+d",
        help="preferred XDG shortcut chord. The desktop can override it.",
    )
    args = parser.parse_args()
    wayland = os.environ.get("WAYLAND_DISPLAY") or os.environ.get("WAYLAND_SOCKET")
    if not sys.platform.startswith("linux") or not wayland:
        parser.exit(1, "Open the fixture in a native Linux Wayland session.\n")
    if not valid_trigger(args.shortcut):
        parser.error("Choose a shortcut with a non-modifier key, such as CTRL+ALT+d.")

    os.environ["GDK_BACKEND"] = "wayland"
    if args.probe:
        try:
            from gi.repository import Gio, GLib
        except ImportError:
            parser.exit(1, "Install the system Python GObject bindings.\n")
        return probe(Gio, GLib)

    try:
        import gi

        gi.require_version("Gtk", "4.0")
        gi.require_version("Gdk", "4.0")
        from gi.repository import Gdk, Gio, GLib, GObject, Gtk
    except (ImportError, ValueError):
        parser.exit(1, "Install GTK 4 and its system Python GObject bindings.\n")

    app = Gtk.Application(application_id="io.github.nolanmak.Murmur.WaylandFixture")

    def activate(app):
        if (window := app.get_active_window()) is not None:
            window.present()
            return
        adapter = Adapter()
        portal = None
        window = Gtk.ApplicationWindow(application=app, title="Murmur Wayland fixture")
        window.set_default_size(520, 320)
        layout = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=12)
        for side in ("top", "bottom", "start", "end"):
            getattr(layout, f"set_margin_{side}")(16)
        window.set_child(layout)

        def add_label(text=""):
            label = Gtk.Label(label=text, xalign=0, wrap=True)
            layout.append(label)
            return label

        add_label("Use Start and Stop to produce a synthetic review sample.")
        toggle = Gtk.Button(label="Start")
        enable = Gtk.Button(label="Enable shortcut")
        copy = Gtk.Button(label="Copy")
        for button in (toggle, enable):
            layout.append(button)
        shortcut_status = add_label()
        signal_status = add_label()
        review = add_label()
        review.set_selectable(True)
        layout.append(copy)
        copy_status = add_label()

        def render():
            toggle.set_label("Start" if adapter.phase is Phase.IDLE else "Stop")
            enable.set_sensitive(portal is None or portal.closed)
            copy.set_sensitive(adapter.review is not None)
            if review.get_text() != (adapter.review or ""):
                review.set_text(adapter.review or "")
            shortcut_status.set_text(adapter.shortcut_status)
            signal_status.set_text(adapter.last_signal)
            copy_status.set_text(adapter.copy_status)

        def enable_shortcut(_):
            nonlocal portal
            portal = ShortcutPortal(Gio, GLib, adapter, render)
            adapter.shortcut_status = "Checking desktop shortcut portal…"
            render()
            portal.open(args.shortcut)

        def write(text):
            display = window.get_display()
            if display.is_closed():
                return False
            value = GObject.Value(GObject.TYPE_STRING, text)
            return display.get_clipboard().set_content(Gdk.ContentProvider.new_for_value(value))

        def close(_):
            if portal is not None:
                portal.close()
            return False

        def manual(_):
            adapter.toggle_manual()
            render()

        def copy_clicked(_):
            adapter.copy(write)
            render()

        toggle.connect("clicked", manual)
        enable.connect("clicked", enable_shortcut)
        copy.connect("clicked", copy_clicked)
        window.connect("close-request", close)
        render()
        window.present()

    app.connect("activate", activate)
    return app.run([sys.argv[0]])


if __name__ == "__main__":
    raise SystemExit(main())
