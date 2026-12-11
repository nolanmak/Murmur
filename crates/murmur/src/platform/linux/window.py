"""GTK 3 frontend embedded in the Linux binary. The pipe is process-local."""
import json
import os
import sys
from threading import Timer

import gi

gi.require_version("Gtk", "3.0")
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


start = Gtk.Label(label="Hold Space to dictate")
controls.add(start)
stop = button("Stop", lambda *_: send("stop"))
cancel = button("Cancel", lambda *_: send("cancel"))


clipboard = Gtk.Clipboard.get(Gdk.SELECTION_CLIPBOARD)


def copy_transcript(*_):
    text = transcript.get_text(transcript.get_start_iter(), transcript.get_end_iter(), True)
    if text and clipboard is not None:
        clipboard.set_text(text, -1)
        clipboard.store()
        send("copied")


copy = button("Copy transcript", copy_transcript)


space_held = False
space_timer = 0
space_recording = False


def begin_space_recording():
    global space_timer, space_recording
    space_timer = 0
    space_recording = start.get_sensitive()
    if space_recording:
        send("start")
    return GLib.SOURCE_REMOVE


def end_space_recording(command):
    global space_timer, space_recording
    if space_timer:
        GLib.source_remove(space_timer)
        space_timer = 0
    if space_recording:
        space_recording = False
        send(command)


def key_pressed(_, event):
    global space_held, space_timer
    if event.keyval == Gdk.KEY_space:
        if space_held:
            return True
        modifiers = Gtk.accelerator_get_default_mod_mask()
        if event.state & modifiers or not start.get_sensitive():
            return False
        space_held = True
        space_timer = GLib.timeout_add(350, begin_space_recording)
        return True
    if event.keyval == Gdk.KEY_Escape and (space_held or cancel.get_sensitive()):
        if space_timer or space_recording:
            end_space_recording("cancel")
        else:
            send("cancel")
        return True
    return False


def key_released(_, event):
    global space_held
    if event.keyval == Gdk.KEY_space and space_held:
        space_held = False
        end_space_recording("stop")
        return True
    return False


def focus_lost(*_):
    global space_held
    space_held = False
    end_space_recording("cancel")
    return False


window.connect("key-press-event", key_pressed)
window.connect("key-release-event", key_released)
window.connect("focus-out-event", focus_lost)


def render(view):
    status.set_text(view["status"])
    detail.set_text(view["detail"])
    detail_box.set_visible(bool(view["detail"]))
    transcript.set_text(view["transcript"])
    review_box.set_visible(bool(view["transcript"]))
    for widget, field in ((start, "start"), (stop, "stop"), (cancel, "cancel"), (copy, "copy")):
        widget.set_sensitive(view[field])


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
            render(json.loads(pending[:end]))
            del pending[:end + 1]
        return GLib.SOURCE_CONTINUE

    window.show_all()
    detail_box.hide()
    review_box.hide()
    GLib.io_add_watch(fd, GLib.PRIORITY_DEFAULT, GLib.IO_IN | GLib.IO_HUP | GLib.IO_ERR, read_views)
    clipboard_ready = clipboard is not None and display.supports_selection_notification()
    send(f"ready {backend} {bus} {'ready' if clipboard_ready else 'failed'}")
    Gtk.main()


if __name__ == "__main__":
    run()
