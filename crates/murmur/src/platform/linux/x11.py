"""Listen to XI2 raw keyboard transitions without taking a keyboard grab."""
import ctypes as C
import time


class XIEventMask(C.Structure):
    _fields_ = [("deviceid", C.c_int), ("mask_len", C.c_int),
                ("mask", C.POINTER(C.c_ubyte))]


class XGenericEventCookie(C.Structure):
    _fields_ = [("type", C.c_int), ("serial", C.c_ulong), ("send_event", C.c_int),
                ("display", C.c_void_p), ("extension", C.c_int), ("evtype", C.c_int),
                ("cookie", C.c_uint), ("data", C.c_void_p)]


class XEvent(C.Union):
    _fields_ = [("cookie", XGenericEventCookie), ("padding", C.c_long * 24)]


class XIRawEvent(C.Structure):
    _fields_ = XGenericEventCookie._fields_[:6] + [
        ("time", C.c_ulong), ("deviceid", C.c_int), ("sourceid", C.c_int),
        ("detail", C.c_int), ("flags", C.c_int),
    ]


class X11Shortcut:
    GENERIC_EVENT = 35
    MAPPING_NOTIFY = 34
    RAW_KEY_PRESS = 13
    RAW_KEY_RELEASE = 14
    KEY_REPEAT = 1 << 16
    ALL_MASTER_DEVICES = 1
    CONTROL_LEFT = 0xffe3
    CONTROL_RIGHT = 0xffe4
    ESCAPE = 0xff1b

    def __init__(self, display_name):
        def bind(lib, name, result, *args):
            function = getattr(lib, name)
            function.restype = result
            function.argtypes = args
            return function

        xlib = C.CDLL("libX11.so.6")
        xi = C.CDLL("libXi.so.6")
        pointer, integer, window_id = C.c_void_p, C.c_int, C.c_ulong
        error_handler = C.CFUNCTYPE(integer, pointer, pointer)
        open_display = bind(xlib, "XOpenDisplay", pointer, C.c_char_p)
        self.close_display = bind(xlib, "XCloseDisplay", integer, pointer)
        query_extension = bind(xlib, "XQueryExtension", integer, pointer, C.c_char_p,
                               C.POINTER(integer), C.POINTER(integer), C.POINTER(integer))
        root_window = bind(xlib, "XDefaultRootWindow", window_id, pointer)
        sync = bind(xlib, "XSync", integer, pointer, integer)
        set_error_handler = bind(xlib, "XSetErrorHandler", pointer, pointer)
        version = bind(xi, "XIQueryVersion", integer, pointer, C.POINTER(integer),
                       C.POINTER(integer))
        select = bind(xi, "XISelectEvents", integer, pointer, window_id,
                      C.POINTER(XIEventMask), integer)
        self.query_keys = bind(xlib, "XQueryKeymap", integer, pointer, pointer)
        self.query_focus = bind(xlib, "XGetInputFocus", integer, pointer,
                                C.POINTER(window_id), C.POINTER(integer))
        self.keysym = bind(xlib, "XkbKeycodeToKeysym", C.c_ulong, pointer, C.c_ubyte,
                           integer, integer)
        self.queued = bind(xlib, "XEventsQueued", integer, pointer, integer)
        self.next_event = bind(xlib, "XNextEvent", integer, pointer, C.POINTER(XEvent))
        self.get_cookie = bind(xlib, "XGetEventData", integer, pointer,
                               C.POINTER(XGenericEventCookie))
        self.free_cookie = bind(xlib, "XFreeEventData", None, pointer,
                                C.POINTER(XGenericEventCookie))
        self.refresh_mapping = bind(xlib, "XRefreshKeyboardMapping", integer,
                                    C.POINTER(XEvent))

        self.display = open_display(display_name.encode())
        if not self.display:
            raise RuntimeError("X11 display unavailable")
        try:
            opcode, event_base, error_base = integer(), integer(), integer()
            if not query_extension(self.display, b"XInputExtension", C.byref(opcode),
                                   C.byref(event_base), C.byref(error_base)):
                raise RuntimeError("XInput extension unavailable")
            self.opcode = opcode.value
            major, minor = integer(2), integer(1)
            failed = False

            @error_handler
            def on_error(display, event):
                nonlocal failed
                if display == self.display:
                    failed = True
                    return 0
                return error_handler(previous)(display, event) if previous else 0

            # XISelectEvents can report a protocol error asynchronously.
            previous = set_error_handler(C.cast(on_error, pointer))
            try:
                if (version(self.display, C.byref(major), C.byref(minor))
                        or (major.value, minor.value) < (2, 1)):
                    raise RuntimeError("XInput 2.1 unavailable")
                bits = (C.c_ubyte * 2)(0, (1 << (self.RAW_KEY_PRESS - 8))
                                        | (1 << (self.RAW_KEY_RELEASE - 8)))
                mask = XIEventMask(self.ALL_MASTER_DEVICES, len(bits), bits)
                # XI2 delivers raw input to each root window. One subscription
                # avoids duplicate transitions on a multi-screen X server.
                if select(self.display, root_window(self.display), C.byref(mask), 1):
                    raise RuntimeError("Cannot select XInput events")
                sync(self.display, 0)
                if failed:
                    raise RuntimeError("Cannot subscribe to XInput events")
            finally:
                set_error_handler(previous)
            self.mapping()
            if not self.controls:
                raise RuntimeError("No X11 Control key")
            self.focus = self.focus_window()
            self.down = self.physical_keys()
            self.last_poll = time.clock_gettime(time.CLOCK_BOOTTIME)
        except Exception:
            self.close()
            raise

    def close(self):
        self.close_display(self.display)

    def mapping(self):
        symbols = {code: self.keysym(self.display, code, 0, 0) for code in range(8, 256)}
        self.controls = {code: 1 if symbol == self.CONTROL_LEFT else 2
                         for code, symbol in symbols.items()
                         if symbol in (self.CONTROL_LEFT, self.CONTROL_RIGHT)}
        self.escape = {code for code, symbol in symbols.items() if symbol == self.ESCAPE}

    def focus_window(self):
        focus, revert = C.c_ulong(), C.c_int()
        self.query_focus(self.display, C.byref(focus), C.byref(revert))
        return focus.value

    def physical_keys(self):
        bits = (C.c_ubyte * 32)()
        self.query_keys(self.display, bits)
        return {code for code in range(8, 256) if bits[code // 8] & (1 << (code % 8))}

    def control_mask(self, down):
        left = any(self.controls.get(code) == 1 for code in down)
        right = any(self.controls.get(code) == 2 for code in down)
        return int(left) | (int(right) << 1)

    def poll(self, send):
        now = time.clock_gettime(time.CLOCK_BOOTTIME)
        focus = self.focus_window()
        physical = self.physical_keys()
        reset = focus <= 1 or focus != self.focus or now - self.last_poll >= 0.5
        self.focus, self.last_poll = focus, now
        lines = []
        # The synchronous queries above have already queued preceding events.
        # Read that queue before comparing the two views of the keyboard.
        event = XEvent()
        while self.queued(self.display, 0):  # QueuedAlready
            self.next_event(self.display, C.byref(event))
            cookie = event.cookie
            if cookie.type == self.MAPPING_NOTIFY:
                # The server also sends this when typing moves to another
                # keyboard. Only a change to the keys read here matters.
                keys = self.controls, self.escape
                self.refresh_mapping(C.byref(event))
                self.mapping()
                if not self.controls:
                    raise RuntimeError("No X11 Control key")
                reset = reset or (self.controls, self.escape) != keys
                continue
            if (cookie.type != self.GENERIC_EVENT or cookie.extension != self.opcode
                    or cookie.evtype not in (self.RAW_KEY_PRESS, self.RAW_KEY_RELEASE)
                    or not self.get_cookie(self.display, C.byref(cookie))):
                continue
            try:
                raw = C.cast(cookie.data, C.POINTER(XIRawEvent)).contents
                code, repeat = raw.detail, raw.flags & self.KEY_REPEAT
            finally:
                self.free_cookie(self.display, C.byref(cookie))
            if repeat:
                continue
            if cookie.evtype == self.RAW_KEY_PRESS:
                if code in self.down:
                    reset = True
                    continue
                self.down.add(code)
                if code in self.escape:
                    lines.append("escape")
                elif code not in self.controls and self.control_mask(self.down):
                    lines.append("chord")
            else:
                if code not in self.down:
                    # A Control release can repeat. It changes nothing, and the
                    # keymap comparison below still catches a missed press.
                    reset = reset or code not in self.controls
                    continue
                self.down.discard(code)
            if code in self.controls:
                modified = any(key not in self.controls for key in self.down)
                lines.append(f"controls {self.control_mask(self.down)} {int(modified)}")

        mask = self.control_mask(physical)
        if reset or self.down != physical:
            self.down = physical
            send(f"x11 reset {mask}")
        else:
            lines.append(f"sample {mask}")
            send("x11 " + "|".join(lines))
