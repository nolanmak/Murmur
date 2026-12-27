"""Single-utterance X11 delivery. The protocol never logs transcript text."""
import json
import os
import select
import sys
import time
import unicodedata
from dataclasses import dataclass


@dataclass(frozen=True)
class Observation:
    identity: tuple | None
    kind: str


class Delivery:
    def __init__(self, backend, profile):
        self.backend = backend
        self.target = backend.begin() if profile == "gui" else Observation(None, "unknown")
        self.active = True
        self.lease = None
        self.review = None

    def finish(self, text):
        if not self.active:
            return "inactive"
        self.active = False
        self.review = text
        if (
            self.target.kind != "editable"
            or self.target.identity is None
            or not text.strip()
            or any(unicodedata.category(char) in ("Cc", "Cs", "Zl", "Zp") for char in text)
            or self.backend.observe() != self.target
        ):
            return "review"
        snapshot = self.backend.snapshot()
        if snapshot is None:
            return "review"
        expected, saved = snapshot
        if self.backend.observe() != self.target:
            return "review"
        owner = self.backend.claim(expected, text.encode())
        if owner is None:
            return "review"
        self.lease = (owner, saved)
        if not self.backend.dispatch(self.target, owner):
            return f"review-{self.restore()}"
        return "paste-attempted"

    def restore(self):
        if self.lease is None:
            return "no-restore-pending"
        owner, saved = self.lease
        self.lease = None
        return "restored" if self.backend.restore(owner, saved) else "clipboard-changed"

    def copy(self):
        if self.review is None:
            return "inactive"
        if self.lease is not None:
            return "restore-pending"
        if self.backend.claim(self.backend.owner(), self.review.encode()) is None:
            return "clipboard-changed"
        return "copied"

    def cancel(self):
        self.active = False
        self.review = None
        return self.restore() if self.lease is not None else "cancelled"


# Selection properties are kept in their original server type and width.
@dataclass(frozen=True)
class Property:
    kind: int
    width: int
    value: bytes | tuple


class X11:
    MAX_BYTES = 1024 * 1024
    MAX_TARGETS = 32
    TIMEOUT = 1.0

    def __init__(self):
        from Xlib import X, XK, display, error
        from Xlib.ext import xtest
        self.x, self.xk, self.error = X, XK, error
        self.xtest = xtest
        self.display = display.Display()
        self.can_dispatch = self.display.has_extension("XTEST")
        if not self.display.has_extension("XFIXES"):
            raise RuntimeError("XFIXES unavailable")
        self.display.xfixes_query_version()
        self.selection_notify = self.display.query_extension("XFIXES").first_event
        self.selection_revision = 0
        self.root = self.display.screen().root
        self.active_window = self.atom("_NET_ACTIVE_WINDOW")
        self.window = self.root.create_window(
            0, 0, 1, 1, 0, X.CopyFromParent, X.InputOnly
        )
        self.clipboard = self.atom("CLIPBOARD")
        self.targets = self.atom("TARGETS")
        self.property = self.atom("_MURMUR_SELECTION")
        self.atom_type = self.atom("ATOM")
        self.utf8 = self.atom("UTF8_STRING")
        self.plain = self.atom("text/plain;charset=utf-8")
        self.incr = self.atom("INCR")
        self.protocol_targets = {
            self.atom(name)
            for name in (
                "TARGETS", "TIMESTAMP", "MULTIPLE", "SAVE_TARGETS",
                "DELETE", "INSERT_PROPERTY", "INSERT_SELECTION", "MOVE",
            )
        }
        self.offers = {}
        self.transfer_pending = False
        self.watched_focus = None
        self.lost_focus = False
        self.display.xfixes_select_selection_input(
            self.window,
            self.clipboard,
            0b111,  # XFixes owner set, owner window destroyed, owner client closed
        )
        self.display.sync()

    def atom(self, name):
        return self.display.intern_atom(name)

    @staticmethod
    def xid(window):
        return getattr(window, "id", window)

    def owner(self):
        owner = self.xid(self.display.get_selection_owner(self.clipboard)) or self.x.NONE
        while self.display.pending_events():
            self.handle(self.display.next_event())
        return owner, self.selection_revision

    def focus_window(self):
        focus = self.display.get_input_focus().focus
        active = self.root.get_full_property(self.active_window, self.atom("WINDOW"))
        if not hasattr(focus, "query_tree") or active is None or len(active.value) != 1:
            return None
        active_id = int(active.value[0])
        ancestor = focus
        while self.xid(ancestor) not in (0, self.root.id):
            if ancestor.id == active_id:
                return focus.id, active_id
            ancestor = ancestor.query_tree().parent
        return None

    def begin(self):
        self.root.change_attributes(event_mask=self.x.PropertyChangeMask)
        target = self.observe()
        if target.kind != "editable":
            return target
        self.watched_focus = target.identity[0]
        window = self.display.create_resource_object("window", self.watched_focus)
        window.change_attributes(event_mask=self.x.FocusChangeMask | self.x.StructureNotifyMask)
        self.display.sync()
        return target if self.observe() == target else Observation(None, "unknown")

    @staticmethod
    def children(node):
        return (node.get_child_at_index(index) for index in range(node.get_child_count()))

    @staticmethod
    def states(node):
        # This process does not run a GLib main loop. Read current state
        # instead of trusting cached state from an earlier observation.
        node.clear_cache()
        return node.get_state_set()

    def observe(self):
        if not self.can_dispatch:
            return Observation(None, "unknown")
        try:
            import gi

            gi.require_version("Atspi", "2.0")
            from gi.repository import Atspi as at

            self.owner()  # Process queued focus and ownership notifications.
            if self.lost_focus:
                return Observation(None, "unknown")
            windows = self.focus_window()
            if windows is None:
                return Observation(None, "unknown")
            window = self.display.create_resource_object("window", windows[1])
            pid = window.get_full_property(self.atom("_NET_WM_PID"), self.atom("CARDINAL"))
            if pid is None or len(pid.value) != 1:
                return Observation(None, "unknown")
            desktop = at.get_desktop(0)
            apps = [
                app for app in self.children(desktop)
                if app.get_process_id() == pid.value[0]
            ]
            if len(apps) != 1:
                return Observation(None, "unknown")
            active = [
                child for child in self.children(apps[0])
                if self.states(child).contains(at.StateType.ACTIVE)
            ]
            if len(active) != 1:
                return Observation(None, "unknown")
            # Bound work for large browser documents. An incomplete traversal
            # cannot establish that the focused accessible is unique.
            queue = [active[0]]
            focused = []
            deadline = time.monotonic() + self.TIMEOUT
            for node in queue:
                if len(queue) > 2048 or time.monotonic() > deadline:
                    return Observation(None, "unknown")
                state = self.states(node)
                if state.contains(at.StateType.DEFUNCT):
                    return Observation(None, "unknown")
                if state.contains(at.StateType.FOCUSED):
                    if node.get_role() == at.Role.PASSWORD_TEXT:
                        return Observation(None, "password")
                    focused.append(node)
                if node.get_child_count() > 2048 - len(queue):
                    return Observation(None, "unknown")
                queue.extend(self.children(node))
            if len(focused) != 1 or self.focus_window() != windows:
                return Observation(None, "unknown")
            node = focused[0]
            state = self.states(node)
            role = node.get_role()
            if (
                role not in (at.Role.ENTRY, at.Role.TEXT)
                or not state.contains(at.StateType.EDITABLE)
                or not state.contains(at.StateType.FOCUSED)
                or state.contains(at.StateType.DEFUNCT)
            ):
                return Observation(None, "unknown")
            # A terminal accessible cannot establish the foreground program's
            # echo or password-entry state. Its explicit profile stays manual.
            parent = node
            seen = set()
            while parent != active[0]:
                if parent is None or parent in seen or time.monotonic() > deadline:
                    return Observation(None, "unknown")
                seen.add(parent)
                parent_role = parent.get_role()
                if parent_role == at.Role.PASSWORD_TEXT:
                    return Observation(None, "password")
                if parent_role == at.Role.TERMINAL:
                    return Observation(None, "unknown")
                parent = parent.get_parent()
            # Keep the actual AT-SPI proxy alive for identity comparison.
            return Observation((*windows, node), "editable")
        except Exception:
            # Accessibility providers and windows can disappear between reads.
            return Observation(None, "unknown")

    def handle(self, event):
        if event.type == self.x.PropertyNotify:
            if (
                self.watched_focus is not None
                and self.xid(event.window) == self.root.id
                and event.atom == self.active_window
            ):
                self.lost_focus = True
            return
        if event.type in (self.x.FocusOut, self.x.DestroyNotify):
            if self.xid(event.window) == self.watched_focus:
                self.lost_focus = True
            return
        if event.type == self.selection_notify:
            if event.selection == self.clipboard:
                self.selection_revision += 1
            return
        if event.type == self.x.SelectionClear:
            owner = self.xid(event.window)
            if self.offers.pop(owner, None) is not None:
                event.window.destroy()
            return
        if event.type != self.x.SelectionRequest:
            return
        from Xlib.protocol import event as events

        requestor = event.requestor
        prop = event.property or event.target
        offered = self.offers.get(self.xid(event.owner), {})
        if event.target == self.targets and offered:
            value = Property(self.atom_type, 32, (self.targets, *offered))
        else:
            value = offered.get(event.target)
        if value is not None:
            requestor.change_property(prop, value.kind, value.width, value.value)
        requestor.send_event(events.SelectionNotify(
            time=event.time, requestor=requestor, selection=event.selection,
            target=event.target, property=prop if value is not None else self.x.NONE,
        ))
        self.display.flush()

    def request(self, target, deadline):
        self.window.convert_selection(self.clipboard, target, self.property, self.x.CurrentTime)
        self.display.flush()
        while time.monotonic() < deadline:
            if not self.display.pending_events():
                select.select([self.display.fileno()], [], [], max(0, deadline - time.monotonic()))
                continue
            event = self.display.next_event()
            if event.type != self.x.SelectionNotify:
                self.handle(event)
                continue
            if (
                self.xid(event.requestor) != self.window.id or event.selection != self.clipboard
                or event.target != target or event.property != self.property
            ):
                return None
            value = self.window.get_property(
                self.property, self.x.AnyPropertyType, 0, self.MAX_BYTES // 4, delete=True
            )
            self.window.delete_property(self.property)
            if value is None or value.bytes_after or value.property_type == self.incr:
                return None
            return Property(
                value.property_type, value.format,
                bytes(value.value) if value.format == 8 else tuple(value.value),
            )
        # A late reply can no longer be correlated with another request.
        self.transfer_pending = True
        return None

    def snapshot(self):
        owner = self.owner()
        if not owner[0]:
            return (owner, {})
        if self.transfer_pending:
            return None
        deadline = time.monotonic() + self.TIMEOUT
        targets = self.request(self.targets, deadline)
        if (
            targets is None or targets.kind != self.atom_type or targets.width != 32
            or len(targets.value) > self.MAX_TARGETS
        ):
            return None
        saved = {}
        total = 0
        for target in dict.fromkeys(targets.value):
            if target in self.protocol_targets:
                continue
            value = self.request(target, deadline)
            if value is None:
                return None
            total += len(value.value) * (value.width // 8)
            if total > self.MAX_BYTES or not self.fits_request(value) or self.owner() != owner:
                return None
            saved[target] = value
        return (owner, saved) if saved and self.owner() == owner else None

    def fits_request(self, value):
        limit = (self.display.display.info.max_request_length - 32) * 4
        return len(value.value) * (value.width // 8) <= limit

    def replace(self, expected, offered):
        if not all(map(self.fits_request, offered.values())):
            return None
        self.display.grab_server()
        try:
            if self.owner() != expected:
                return None
            if offered:
                # A fresh XID makes previous operation tokens unusable.
                owner = self.root.create_window(
                    0, 0, 1, 1, 0, self.x.CopyFromParent, self.x.InputOnly
                )
            else:
                owner = self.display.create_resource_object("window", self.x.NONE)
            owner.set_selection_owner(self.clipboard, self.x.CurrentTime)
            revision = self.owner()
            if revision[0] != owner.id:
                if offered:
                    owner.destroy()
                return None
            if self.offers.pop(expected[0], None) is not None:
                self.display.create_resource_object("window", expected[0]).destroy()
            if offered:
                self.offers[owner.id] = offered
            return revision
        finally:
            self.display.ungrab_server()
            self.display.flush()

    def claim(self, expected, text):
        return self.replace(expected, {
            self.utf8: Property(self.utf8, 8, text),
            self.plain: Property(self.plain, 8, text),
        })

    def restore(self, expected, saved):
        return self.replace(expected, saved) is not None

    def dispatch(self, target, owner):
        names = ("Control_L", "v")
        keys = [self.display.keysym_to_keycode(self.xk.string_to_keysym(name)) for name in names]
        if not all(keys) or self.observe() != target:
            return False
        self.display.grab_server()
        try:
            if (
                self.focus_window() != target.identity[:2]
                or self.owner() != owner
                or self.lost_focus
            ):
                return False
            if any(self.display.query_keymap()):
                return False
            for key in keys:
                self.xtest.fake_input(self.display, self.x.KeyPress, key)
            for key in reversed(keys):
                self.xtest.fake_input(self.display, self.x.KeyRelease, key)
            self.display.sync()
            return True
        except self.error.XError:
            return False
        finally:
            self.display.ungrab_server()
            self.display.flush()


def run(profile):
    if profile not in ("gui", "terminal") or os.getenv("XDG_SESSION_TYPE") != "x11":
        print('{"status":"unsupported-session-or-profile"}', flush=True)
        return 1
    try:
        backend = X11()
    except Exception:
        print('{"status":"x11-unavailable"}', flush=True)
        return 1
    delivery = None
    pending = b""
    fd = backend.display.fileno()
    try:
        while True:
            while backend.display.pending_events():
                backend.handle(backend.display.next_event())
            ready, _, _ = select.select([0, fd], [], [])
            if 0 not in ready:
                continue
            chunk = os.read(0, 65536)
            if not chunk:
                return 0
            pending += chunk
            if len(pending) > 2 * backend.MAX_BYTES:
                return 1
            while b"\n" in pending:
                line, pending = pending.split(b"\n", 1)
                try:
                    request = json.loads(line)
                    command = request.get("command") if isinstance(request, dict) else None
                except (ValueError, RecursionError):
                    command = None
                status = "invalid-command"
                if command == "probe" and delivery is None:
                    # Lets a caller start this process ahead of the dictation
                    # it will serve, and learn whether it can paste at all.
                    status = "available" if backend.can_dispatch else "review-only"
                elif command == "start" and delivery is None:
                    delivery = Delivery(backend, profile)
                    status = (
                        "ready" if delivery.target.kind == "editable"
                        else "review-only"
                    )
                elif delivery is not None:
                    if command == "finish" and isinstance(request.get("text"), str) and not any(
                        unicodedata.category(char) == "Cs" for char in request["text"]
                    ):
                        status = delivery.finish(request["text"])
                    elif command == "restore":
                        status = delivery.restore()
                    elif command == "copy":
                        status = delivery.copy()
                    elif command == "cancel":
                        status = delivery.cancel()
                print(json.dumps({"status": status}), flush=True)
    finally:
        if delivery is not None and delivery.lease is not None:
            delivery.restore()
        backend.display.close()


if __name__ == "__main__":
    try:
        sys.exit(run(sys.argv[1] if len(sys.argv) == 2 else None))
    except Exception:
        print('{"status":"x11-delivery-unavailable"}', flush=True)
        sys.exit(1)
