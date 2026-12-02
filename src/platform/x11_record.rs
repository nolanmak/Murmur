//! Observe X11 device key events via RECORD, without a passive or active grab.
use super::{Controls, Event, Shortcut};
use crate::space_hotkey::Command;
use std::ffi::{c_char, c_int, c_void};
use std::ptr::{self, NonNull};
use std::rc::Rc;
use std::time::{Duration, Instant};

const KEY_PRESS: u8 = 2;
const KEY_RELEASE: u8 = 3;
const BUTTON_PRESS: u8 = 4;
const CONTROL_L: u32 = 0xffe3;
const CONTROL_R: u32 = 0xffe4;
const ESCAPE: u32 = 0xff1b;
const REPLY_TIMEOUT: Duration = Duration::from_millis(250);
const REPEAT_GRACE: Duration = Duration::from_millis(12);
const UNAVAILABLE: &str = "X11 shortcut unavailable";

type Raw = *mut c_void;

unsafe extern "C" {
    fn dlopen(name: *const c_char, flags: c_int) -> Raw;
    fn dlsym(handle: Raw, name: *const c_char) -> Raw;
    fn dlclose(handle: Raw) -> c_int;
    fn free(pointer: Raw);
}

struct Library(NonNull<c_void>);

impl Drop for Library {
    fn drop(&mut self) {
        // SAFETY: this is the handle returned by dlopen and it is closed once.
        unsafe { dlclose(self.0.as_ptr()) };
    }
}

// The cookie structs in these XCB signatures each contain one unsigned int.
#[repr(C)]
struct Cookie(u32);

// Mirrors xcb_record_range_t, including the aligned extension minor ranges.
#[repr(C)]
struct RecordRange {
    requests_and_replies: [u16; 6],
    delivered_events: [u8; 2],
    device_events: [u8; 2],
    errors_and_clients: [u8; 4],
}

macro_rules! xcb_api {
    ($($name:ident($($arg:ty),*) -> $ret:ty;)*) => {
        struct Api {
            $($name: unsafe extern "C" fn($($arg),*) -> $ret,)*
            _library: Library,
        }

        impl Api {
            fn load() -> Result<Rc<Self>, &'static str> {
                // SAFETY: the name is NUL-terminated and 2 is Linux RTLD_NOW.
                let library = Library(NonNull::new(unsafe {
                    dlopen(c"libxcb-record.so.0".as_ptr(), 2)
                }).ok_or("X11 shortcut unavailable: libxcb-record.so.0 is missing")?);
                Ok(Rc::new(Self {
                    $($name: {
                        let name = concat!(stringify!($name), "\0");
                        // SAFETY: lookup uses the retained library handle. Each
                        // declaration below matches the named XCB C signature.
                        let symbol = unsafe {
                            dlsym(library.0.as_ptr(), name.as_ptr().cast())
                        };
                        if symbol.is_null() {
                            return Err("X11 shortcut unavailable: incompatible XCB library");
                        }
                        unsafe { std::mem::transmute::<Raw, unsafe extern "C" fn($($arg),*) -> $ret>(symbol) }
                    },)*
                    _library: library,
                }))
            }
        }
    };
}

xcb_api! {
    xcb_connect(*const c_char, *mut c_int) -> Raw;
    xcb_disconnect(Raw) -> ();
    xcb_connection_has_error(Raw) -> c_int;
    xcb_get_setup(Raw) -> *const u8;
    xcb_generate_id(Raw) -> u32;
    xcb_flush(Raw) -> c_int;
    xcb_request_check(Raw, Cookie) -> Raw;
    xcb_poll_for_reply(Raw, u32, *mut Raw, *mut Raw) -> c_int;
    xcb_poll_for_event(Raw) -> Raw;
    xcb_get_keyboard_mapping(Raw, u8, u8) -> Cookie;
    xcb_query_keymap(Raw) -> Cookie;
    xcb_get_input_focus(Raw) -> Cookie;
    xcb_record_create_context_checked(Raw, u32, u8, u32, u32, *const u32, *const RecordRange) -> Cookie;
    xcb_record_enable_context(Raw, u32) -> Cookie;
}

struct Reply(NonNull<c_void>);

impl Reply {
    fn bytes<const N: usize>(&self) -> &[u8; N] {
        // SAFETY: callers use the fixed size of the particular XCB reply or event.
        unsafe { self.0.cast::<[u8; N]>().as_ref() }
    }

    fn trailing<T>(&self, count: usize) -> &[T] {
        // SAFETY: variable-length replies have an aligned 32-byte header
        // followed by the number of elements specified by that header.
        unsafe { std::slice::from_raw_parts(self.0.as_ptr().cast::<u8>().add(32).cast(), count) }
    }
}

impl Drop for Reply {
    fn drop(&mut self) {
        // SAFETY: XCB allocates replies, errors and events with malloc.
        unsafe { free(self.0.as_ptr()) };
    }
}

struct Connection {
    raw: Raw,
    api: Rc<Api>,
}

impl Connection {
    fn open(api: Rc<Api>) -> Result<Self, &'static str> {
        // SAFETY: NULL selects DISPLAY and skips the screen-number output.
        let raw = unsafe { (api.xcb_connect)(ptr::null(), ptr::null_mut()) };
        let connection = Self { raw, api };
        connection.check()?;
        Ok(connection)
    }

    fn check(&self) -> Result<(), &'static str> {
        // SAFETY: raw is the live XCB connection owned by self.
        if unsafe { (self.api.xcb_connection_has_error)(self.raw) } == 0 {
            Ok(())
        } else {
            Err("X11 shortcut unavailable: display connection lost")
        }
    }

    fn flush(&self) -> Result<(), &'static str> {
        // SAFETY: raw is the live XCB connection owned by self.
        unsafe { (self.api.xcb_flush)(self.raw) };
        self.check()
    }

    fn poll(&self, sequence: u32) -> Result<Option<Reply>, &'static str> {
        let mut reply = ptr::null_mut();
        let mut error = ptr::null_mut();
        // SAFETY: both output pointers are writable and sequence is from this connection.
        let ready =
            unsafe { (self.api.xcb_poll_for_reply)(self.raw, sequence, &mut reply, &mut error) };
        if let Some(error) = NonNull::new(error) {
            drop(Reply(error));
            return Err("X11 shortcut unavailable: X server rejected the request");
        }
        let reply = NonNull::new(reply).map(Reply);
        self.check()?;
        if ready == 0 {
            return Ok(None);
        }
        reply.map(Some).ok_or(UNAVAILABLE)
    }

    fn wait(&self, sequence: u32) -> Result<Reply, &'static str> {
        let deadline = Instant::now() + REPLY_TIMEOUT;
        loop {
            if let Some(reply) = self.poll(sequence)? {
                return Ok(reply);
            }
            if Instant::now() >= deadline {
                return Err("X11 shortcut unavailable: X server did not respond");
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        // SAFETY: exactly one disconnect for each xcb_connect, including failed connections.
        unsafe { (self.api.xcb_disconnect)(self.raw) };
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Key {
    Left,
    Right,
    Escape,
    Other,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Keys([u8; 32]);

impl Keys {
    fn change(&mut self, code: u8, down: bool) -> bool {
        let byte = &mut self.0[usize::from(code) / 8];
        let bit = 1 << (code % 8);
        let changed = (*byte & bit != 0) != down;
        *byte = (*byte & !bit) | if down { bit } else { 0 };
        changed
    }

    fn any(self, mapping: &[Key; 256], key: Key) -> bool {
        mapping
            .iter()
            .enumerate()
            .any(|(i, mapped)| *mapped == key && self.0[i / 8] & (1 << (i % 8)) != 0)
    }

    fn controls(self, mapping: &[Key; 256]) -> Controls {
        Controls(
            u8::from(self.any(mapping, Key::Left)) | (u8::from(self.any(mapping, Key::Right)) << 1),
        )
    }
}

struct Stroke {
    kind: u8,
    code: u8,
    time: [u8; 4],
}

struct PendingRelease {
    stroke: Stroke,
    seen: Instant,
}

/// The Linux desktop host drives this adapter on a worker, polling about every
/// 10 ms. Dispatch feeds the same controller as manual Start, Finish and Cancel.
/// If connection or polling fails, surface the error and keep manual controls
/// available. An adapter with a polling error must be dropped and reconnected.
pub struct Adapter<F: FnMut(Command)> {
    record: Connection,
    control: Connection,
    stream: u32,
    mapping: [Key; 256],
    keys: Keys,
    focus: u32,
    mismatch: bool,
    quarantine: bool,
    suspended: bool,
    release: Option<PendingRelease>,
    epoch: Instant,
    shortcut: Shortcut,
    dispatch: F,
    failure: Option<&'static str>,
}

impl<F: FnMut(Command)> Adapter<F> {
    pub fn connect(dispatch: F) -> Result<Self, &'static str> {
        if std::env::var("XDG_SESSION_TYPE").as_deref() == Ok("wayland") {
            return Err("X11 shortcut unavailable in a Wayland session");
        }
        let api = Api::load()?;
        let control = Connection::open(api.clone())?;
        let record = Connection::open(api.clone())?;
        let mapping = Self::mapping(&control)?;
        let range = RecordRange {
            requests_and_replies: [0; 6],
            delivered_events: [0; 2],
            device_events: [KEY_PRESS, BUTTON_PRESS],
            errors_and_clients: [0; 4],
        };
        // SAFETY: all requests use their owning connection. The single client
        // spec (AllClients) and range both live through the create call.
        let stream = unsafe {
            let context = (api.xcb_generate_id)(control.raw);
            let create =
                (api.xcb_record_create_context_checked)(control.raw, context, 0, 1, 1, &3, &range);
            if let Some(error) = NonNull::new((api.xcb_request_check)(control.raw, create)) {
                drop(Reply(error));
                return Err("X11 shortcut unavailable: cannot register X11 RECORD");
            }
            (api.xcb_record_enable_context)(record.raw, context).0
        };
        record.flush()?;
        if record.wait(stream)?.bytes::<32>()[1] != 4 {
            return Err("X11 shortcut unavailable: RECORD did not start");
        }
        let (keys, focus) = Self::snapshot(&control)?;
        let mut shortcut = Shortcut::default();
        shortcut.reset(keys.controls(&mapping));
        Ok(Self {
            record,
            control,
            stream,
            mapping,
            keys,
            focus,
            mismatch: false,
            quarantine: true,
            suspended: false,
            release: None,
            epoch: Instant::now(),
            shortcut,
            dispatch,
            failure: None,
        })
    }

    pub fn poll(&mut self, busy: bool) -> Result<(), &'static str> {
        if let Some(error) = self.failure {
            return Err(error);
        }
        if let Err(error) = self.poll_inner(busy) {
            self.invalidate();
            self.failure = Some(error);
            return Err(error);
        }
        Ok(())
    }

    /// The host calls this upon session lock, sleep or other discontinuity.
    /// Drop also cancels an outstanding shortcut hold.
    pub fn suspend(&mut self) {
        self.suspended = true;
        self.invalidate();
    }

    /// Resume observation after the host session is active again.
    pub fn resume(&mut self) {
        if self.suspended {
            self.suspended = false;
            self.invalidate();
        }
    }

    /// Clear ownership when the controller has already ended the shortcut's
    /// recording, for example when the user presses manual Stop.
    pub fn disarm(&mut self) {
        self.shortcut.disarm(self.keys.controls(&self.mapping));
        self.invalidate();
    }

    fn invalidate(&mut self) {
        self.reset(self.keys);
        self.quarantine = true;
    }

    fn reset(&mut self, keys: Keys) {
        self.release = None;
        self.mismatch = false;
        self.keys = keys;
        if let Some(command) = self.shortcut.reset(keys.controls(&self.mapping)) {
            (self.dispatch)(command);
        }
    }

    fn poll_inner(&mut self, busy: bool) -> Result<(), &'static str> {
        let (physical, focus) = Self::snapshot(&self.control)?;
        // MappingNotify on the control connection invalidates keycode translation.
        while let Some(event) =
            NonNull::new(unsafe { (self.control.api.xcb_poll_for_event)(self.control.raw) })
                .map(Reply)
        {
            if event.bytes::<32>()[0] == 34 {
                self.invalidate();
                self.mapping = Self::mapping(&self.control)?;
            }
        }
        if focus != self.focus {
            self.focus = focus;
            self.invalidate();
        }
        let now = Instant::now();
        let ms = now.duration_since(self.epoch).as_millis() as u64;
        let ignore = self.suspended || self.quarantine || focus == 0;
        for _ in 0..256 {
            let Some(reply) = self.record.poll(self.stream)? else {
                if ignore {
                    self.reset(physical);
                    self.quarantine = false;
                    return Ok(());
                }
                if self
                    .release
                    .as_ref()
                    .is_some_and(|up| now.duration_since(up.seen) >= REPEAT_GRACE)
                {
                    self.apply_release(ms, busy);
                }
                self.reconcile(physical, ms, busy);
                return Ok(());
            };
            let header = reply.bytes::<32>();
            if header[1] != 0 || header[9] != 0 {
                return Err("X11 shortcut unavailable: RECORD stream ended or changed format");
            }
            let words = u32::from_ne_bytes(header[4..8].try_into().unwrap()) as usize;
            if !words.is_multiple_of(8) || words > 8192 {
                return Err("X11 shortcut unavailable: invalid RECORD event batch");
            }
            if !ignore {
                for raw in reply.trailing::<[u8; 32]>(words / 8) {
                    let kind = raw[0];
                    if matches!(kind, KEY_PRESS | KEY_RELEASE) {
                        self.stroke(
                            Stroke {
                                kind,
                                code: raw[1],
                                time: raw[4..8].try_into().unwrap(),
                            },
                            now,
                            ms,
                            busy,
                        );
                    } else if kind == BUTTON_PRESS
                        && let Some(command) = self.shortcut.event(Event::Chord, ms, busy)
                    {
                        (self.dispatch)(command);
                    }
                }
            }
        }
        Err("X11 shortcut unavailable: RECORD event backlog")
    }

    fn reconcile(&mut self, physical: Keys, ms: u64, busy: bool) {
        // The snapshot and stream use different connections. Require two
        // disagreements before treating an edge as lost, and never arm on one.
        if physical != self.keys {
            if self.mismatch && self.release.is_none() {
                self.reset(physical);
            } else {
                self.mismatch = true;
            }
        } else {
            self.mismatch = false;
            if self.release.is_none()
                && let Some(command) = self.shortcut.tick(ms, busy)
            {
                (self.dispatch)(command);
            }
        }
    }

    fn stroke(&mut self, stroke: Stroke, now: Instant, ms: u64, busy: bool) {
        if let Some(up) = self.release.as_ref() {
            if stroke.kind == KEY_PRESS
                && stroke.code == up.stroke.code
                && stroke.time == up.stroke.time
            {
                // Core X11 autorepeat can appear as a release/press pair.
                self.release = None;
                return;
            }
            self.apply_release(ms, busy);
        }
        let control = matches!(
            self.mapping[usize::from(stroke.code)],
            Key::Left | Key::Right
        );
        if control && stroke.kind == KEY_RELEASE {
            self.release = Some(PendingRelease { stroke, seen: now });
        } else {
            self.apply(stroke, ms, busy);
        }
    }

    fn apply_release(&mut self, ms: u64, busy: bool) {
        if let Some(up) = self.release.take() {
            self.apply(up.stroke, ms, busy);
        }
    }

    fn apply(&mut self, stroke: Stroke, ms: u64, busy: bool) {
        let down = stroke.kind == KEY_PRESS;
        if !self.keys.change(stroke.code, down) {
            return;
        }
        let event = match self.mapping[usize::from(stroke.code)] {
            key @ (Key::Left | Key::Right) => {
                let side = if key == Key::Left {
                    Controls::LEFT
                } else {
                    Controls::RIGHT
                };
                if !down {
                    if self.keys.any(&self.mapping, key) {
                        return;
                    }
                    Event::Release(side)
                } else if self.keys.any(&self.mapping, Key::Other)
                    || self.keys.any(&self.mapping, Key::Escape)
                {
                    Event::ModifiedPress(side)
                } else {
                    Event::Press(side)
                }
            }
            Key::Escape if down => Event::Escape,
            Key::Other if down => Event::Chord,
            _ => return,
        };
        if let Some(command) = self.shortcut.event(event, ms, busy) {
            (self.dispatch)(command);
        }
    }

    fn snapshot(control: &Connection) -> Result<(Keys, u32), &'static str> {
        // SAFETY: both cookies belong to the live control connection.
        let (keys, focus) = unsafe {
            (
                (control.api.xcb_query_keymap)(control.raw),
                (control.api.xcb_get_input_focus)(control.raw),
            )
        };
        control.flush()?;
        let keys = control.wait(keys.0)?;
        let focus = control.wait(focus.0)?;
        Ok((
            Keys(keys.bytes::<40>()[8..40].try_into().unwrap()),
            u32::from_ne_bytes(focus.bytes::<32>()[8..12].try_into().unwrap()),
        ))
    }

    fn mapping(control: &Connection) -> Result<[Key; 256], &'static str> {
        // SAFETY: XCB owns a valid setup reply for the connected display. The
        // two keycode fields are at offsets 34 and 35 in xcb_setup_t.
        let (first, last) = unsafe {
            let setup = (control.api.xcb_get_setup)(control.raw);
            (*setup.add(34), *setup.add(35))
        };
        let count = last
            .checked_sub(first)
            .and_then(|n| n.checked_add(1))
            .ok_or(UNAVAILABLE)?;
        // SAFETY: the range comes from the server setup.
        let cookie = unsafe { (control.api.xcb_get_keyboard_mapping)(control.raw, first, count) };
        control.flush()?;
        let reply = control.wait(cookie.0)?;
        let header = reply.bytes::<32>();
        let stride = usize::from(header[1]);
        let words = u32::from_ne_bytes(header[4..8].try_into().unwrap()) as usize;
        if stride == 0 || words != stride * usize::from(count) {
            return Err(UNAVAILABLE);
        }
        let mut mapping = [Key::Other; 256];
        for (i, symbols) in reply
            .trailing::<u32>(words)
            .chunks_exact(stride)
            .enumerate()
        {
            mapping[usize::from(first) + i] = match symbols[0] {
                CONTROL_L => Key::Left,
                CONTROL_R => Key::Right,
                ESCAPE => Key::Escape,
                _ => Key::Other,
            };
        }
        if !mapping.contains(&Key::Left) && !mapping.contains(&Key::Right) {
            return Err("X11 shortcut unavailable: no Control key in X11 keymap");
        }
        Ok(mapping)
    }
}

impl<F: FnMut(Command)> Drop for Adapter<F> {
    fn drop(&mut self) {
        self.invalidate();
    }
}
