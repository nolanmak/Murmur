"""GTK 3 frontend embedded in the Linux binary. The pipe is process-local."""
import json
import os
import sys
from threading import Timer

import gi

gi.require_version("Gtk", "3.0")
gi.require_version("Gdk", "3.0")
from gi.repository import Gdk, Gio, GLib, Gtk, Pango

if not Gtk.init_check()[0]:
    if __name__ == "__main__":
        hinted = any(os.environ.get(name) for name in ("DISPLAY", "WAYLAND_DISPLAY", "WAYLAND_SOCKET"))
        print("display-failed" if hinted else "display-missing", flush=True)
    sys.exit(1)

window = Gtk.Window(title="Murmur")
window.set_focus_on_map(False)
window.set_default_size(380, 300)
window.connect("destroy", Gtk.main_quit)

layout = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=10, margin=12)
window.add(layout)

status = Gtk.Label(label="Idle")
status.set_name("murmur-status")
status.set_line_wrap(True)
status.set_line_wrap_mode(Pango.WrapMode.WORD_CHAR)
status.set_max_width_chars(30)
status.set_halign(Gtk.Align.CENTER)
layout.pack_start(status, False, False, 0)

style = Gtk.CssProvider()
style.load_from_data(b"""
#murmur-status {
    border: 1px solid alpha(currentColor, 0.35);
    border-radius: 16px;
    padding: 5px 14px;
    font-weight: bold;
}
""")
status.get_style_context().add_provider(style, Gtk.STYLE_PROVIDER_PRIORITY_APPLICATION)


microphones = Gtk.ComboBoxText()
microphones.get_accessible().set_name("Microphone")
microphones.set_tooltip_text("Microphone")
# A device's own name can be long. The list shows it whole; the window does not grow.
for cell in microphones.get_cells():
    cell.set_property("ellipsize", Pango.EllipsizeMode.END)
layout.pack_start(microphones, False, False, 0)
offered = []


def text_area(label):
    text = Gtk.TextView(editable=False, cursor_visible=False)
    text.set_wrap_mode(Gtk.WrapMode.WORD_CHAR)
    text.set_left_margin(6)
    text.set_right_margin(6)
    text.get_accessible().set_name(label)
    scroll = Gtk.ScrolledWindow()
    scroll.set_policy(Gtk.PolicyType.NEVER, Gtk.PolicyType.AUTOMATIC)
    scroll.set_min_content_height(36)
    scroll.add(text)
    layout.pack_start(scroll, True, True, 0)
    return scroll, text.get_buffer()


detail_box, detail = text_area("Dictation status details")
review_box, transcript = text_area("Transcript review")

controls = Gtk.FlowBox(selection_mode=Gtk.SelectionMode.NONE)
controls.set_column_spacing(6)
controls.set_row_spacing(6)
controls.set_max_children_per_line(4)
layout.pack_end(controls, False, False, 0)


def send(command):
    print(command, flush=True)


def button(label, action):
    widget = Gtk.Button(label=label)
    widget.connect("clicked", action)
    widget.set_sensitive(False)
    controls.add(widget)
    return widget


start = button("Start", lambda *_: send("start"))
stop = button("Stop", lambda *_: send("stop"))
cancel = button("Cancel", lambda *_: send("cancel"))


def microphone_chosen(box):
    if (name := box.get_active_id()) is not None:
        send(f"input {name.removeprefix('=')}")


chosen_handler = microphones.connect("changed", microphone_chosen)
# The list opens at once with what was known, and is replaced if that changed.
microphones.connect("notify::popup-shown",
                    lambda box, _: box.get_property("popup-shown") and send("inputs"))


def render_microphones(inputs, chosen, sensitive):
    global offered
    choices = [("", "System default")] + [(item["name"], item["label"]) for item in inputs]
    if chosen and chosen not in dict(choices):
        choices.append((chosen, "Not connected"))
    with microphones.handler_block(chosen_handler):
        if choices != offered:
            offered = choices
            microphones.remove_all()
            for name, label in choices:
                # GTK reads an empty id as no id.
                microphones.append(f"={name}", label)
        microphones.set_active_id(f"={chosen}")
    microphones.set_sensitive(sensitive)


clipboard = Gtk.Clipboard.get(Gdk.SELECTION_CLIPBOARD)


def copy_transcript(*_):
    text = transcript.get_text(transcript.get_start_iter(), transcript.get_end_iter(), True)
    if text and clipboard is not None:
        clipboard.set_text(text, -1)
        clipboard.store()
        send("copied")


copy = button("Copy transcript", copy_transcript)
# On a row of its own, so the controls stay where they are when it appears.
restore = Gtk.Button(label="Restore clipboard")
restore.connect("clicked", lambda *_: send("restore"))
layout.pack_end(restore, False, False, 0)


def key_pressed(_, event):
    if event.keyval == Gdk.KEY_Escape and cancel.get_sensitive():
        send("cancel")
        return True
    return False


window.connect("key-press-event", key_pressed)


def render(view):
    status.set_text(view["status"])
    detail.set_text(view["detail"])
    detail_box.set_visible(bool(view["detail"]))
    render_microphones(view["inputs"], view["input"], view["choose"])
    transcript.set_text(view["transcript"])
    review_box.set_visible(bool(view["transcript"]))
    for widget, field in ((start, "start"), (stop, "stop"), (cancel, "cancel"), (copy, "copy")):
        widget.set_sensitive(view[field])
    # Offered only after a paste replaced what the user had copied.
    restore.set_visible(view["restore"])


def session_bus():
    address = os.environ.get("DBUS_SESSION_BUS_ADDRESS")
    if not address:
        return "missing"
    # Use the existing local desktop bus. Avoid D-Bus autolaunch or remote transports.
    if not all(entry.startswith("unix:") for entry in address.split(";")):
        return "failed"
    cancellable = Gio.Cancellable()
    deadline = Timer(1.0, cancellable.cancel)
    deadline.daemon = True
    deadline.start()
    try:
        bus = Gio.DBusConnection.new_for_address_sync(
            address,
            Gio.DBusConnectionFlags.AUTHENTICATION_CLIENT
            | Gio.DBusConnectionFlags.MESSAGE_BUS_CONNECTION,
            None,
            cancellable,
        )
        bus.call_sync("org.freedesktop.DBus", "/org/freedesktop/DBus",
                      "org.freedesktop.DBus", "GetId", None, None,
                      Gio.DBusCallFlags.NONE, 1000, cancellable)
        return "ready" if not bus.is_closed() else "failed"
    except GLib.Error:
        return "failed"
    finally:
        deadline.cancel()


def wayland_shortcut(bus):
    # The packaged binary supplies the embedded adapter beside this script.
    from types import ModuleType

    module = ModuleType("murmur_wayland")
    exec(compile(sys.argv[1], "wayland_adapter.py", "exec"), module.__dict__)
    shortcut = module.LiveShortcut(send)
    box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=6)
    layout.pack_start(box, False, False, 0)
    enable = Gtk.Button(label="Enable desktop shortcut")
    message = Gtk.Label(xalign=0, wrap=True)
    message.set_max_width_chars(36)
    box.add(enable)
    box.add(message)
    portal = None

    def refresh():
        enable.set_sensitive(bus == "ready" and (portal is None or portal.closed))
        message.set_text(shortcut.shortcut_status)

    def connect(_):
        nonlocal portal
        trigger = os.environ.get("MURMUR_WAYLAND_SHORTCUT", "CTRL+ALT+d").strip()
        if not module.valid_trigger(trigger):
            shortcut.unavailable("Set MURMUR_WAYLAND_SHORTCUT to a chord such as CTRL+ALT+d and reopen Murmur")
            refresh()
            return
        portal = module.ShortcutPortal(Gio, GLib, shortcut, refresh)
        shortcut.shortcut_status = "Checking desktop shortcut portal…"
        refresh()
        portal.open(trigger)

    def close():
        if portal is not None:
            portal.close()

    if bus != "ready":
        shortcut.unavailable("Local desktop session bus unavailable. Reopen Murmur in your desktop session")
    enable.connect("clicked", connect)
    refresh()
    return shortcut, close


def probe_status(ready):
    return "ready" if ready else "failed"


def run():
    display = Gdk.Display.get_default()
    backend = {
        "GdkX11Display": "x11",
        "GdkWaylandDisplay": "wayland",
    }.get(display.__gtype__.name if display else None)
    if backend is None:
        send("display-failed")
        sys.exit(1)

    bus = session_bus()
    shortcut, close_shortcut = (
        wayland_shortcut(bus) if backend == "wayland" else (None, None)
    )

    fd = sys.stdin.fileno()
    os.set_blocking(fd, False)
    pending = bytearray()

    def read_views(fd, _):
        try:
            chunk = os.read(fd, 8192)
        except BlockingIOError:
            return GLib.SOURCE_CONTINUE
        if not chunk:
            Gtk.main_quit()
            return GLib.SOURCE_REMOVE
        pending.extend(chunk)
        while (end := pending.find(b"\n")) >= 0:
            view = json.loads(pending[:end])
            render(view)
            if shortcut is not None:
                shortcut.update(view)
            del pending[:end + 1]
        return GLib.SOURCE_CONTINUE

    window.show_all()
    detail_box.hide()
    review_box.hide()
    restore.hide()
    GLib.io_add_watch(fd, GLib.PRIORITY_DEFAULT, GLib.IO_IN | GLib.IO_HUP | GLib.IO_ERR, read_views)
    clipboard_ready = clipboard is not None and display.supports_selection_notification()
    indicator_ready = status.get_mapped() and status.get_window() is not None
    x11_shortcut = None
    if backend == "x11":
        try:
            x11_shortcut = X11Shortcut(display.get_name())
        except (AttributeError, OSError, RuntimeError):
            pass
    capability = "ready" if x11_shortcut else "failed" if backend == "x11" else "unsupported"
    send(
        f"ready {backend} {bus} {probe_status(clipboard_ready)} "
        f"{probe_status(indicator_ready)} {capability}"
    )
    if x11_shortcut is not None:
        send(f"x11 reset {x11_shortcut.control_mask(x11_shortcut.down)}")

        def poll_shortcut():
            try:
                x11_shortcut.poll(send)
            except (OSError, RuntimeError):
                send("x11 failed")
                return GLib.SOURCE_REMOVE
            return GLib.SOURCE_CONTINUE

        GLib.timeout_add(20, poll_shortcut)
    try:
        Gtk.main()
    finally:
        if x11_shortcut is not None:
            x11_shortcut.close()
        if close_shortcut is not None:
            close_shortcut()


if __name__ == "__main__":
    run()
