//! macOS-only boundary: AppKit shell, Control event tap and accessibility insertion.
//! All retained CF/AX objects stay on the main thread. Workers receive no UI pointers.
use super::macos_embed::{self as embed, Clicks};
use super::macos_history::{self as history, Action as HistoryAction, Reply as HistoryReply};
use crate::vocabulary::ProfileFile as _;
use crate::{
    core::{CompletionEffect, Dictation, Phase},
    indicator::{self, Indicator, Look},
    insertion::{
        Preflight, Probe, Target, allowed, initialize_accessibility, initialized_focus, preflight,
        same_window, settle_focus,
    },
    local_clipboard::Lease as LocalLease,
    local_delivery::{Failure as DeliveryFailure, Outcome as DeliveryOutcome},
    permissions::{self, Access, Grant, Onboarding, Request, Route, Snapshot},
    platform::macos_local_clipboard::MacLocalBoard,
};
use block2::RcBlock;
use fotw_audio::{AudioPlatform, DeviceId, FormatRequest, Permission, PermissionState};
use muda::{Menu, MenuItem};
use objc2::{MainThreadMarker, MainThreadOnly, rc::Retained};
use objc2_app_kit::{
    NSAlert, NSApplication, NSApplicationActivationPolicy, NSBackingStoreType, NSBox, NSBoxType,
    NSButton, NSColor, NSEvent, NSEventMask, NSFont, NSFontWeightMedium, NSLineBreakMode, NSPanel,
    NSPasteboard, NSRunningApplication, NSScreen, NSScrollView, NSTextField, NSTextView,
    NSTitlePosition, NSView, NSWindowCollectionBehavior, NSWindowStyleMask,
};
use objc2_foundation::{NSPoint, NSRect, NSSize, NSString, NSTimer};
use std::{
    cell::{Cell, RefCell},
    ffi::{CString, c_char, c_void},
    ptr::{self, NonNull},
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU8, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};
use tray_icon::{TrayIcon, TrayIconBuilder};
type CF = *const c_void;
const LOCAL_FIXTURE_TEXT: &str = "Murmur fixture Café 👋";
#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn AXIsProcessTrusted() -> bool;
    fn AXUIElementCreateSystemWide() -> CF;
    fn AXUIElementCreateApplication(pid: i32) -> CF;
    fn AXUIElementCopyAttributeValue(element: CF, attribute: CF, value: *mut CF) -> i32;
    fn AXUIElementSetAttributeValue(element: CF, attribute: CF, value: CF) -> i32;
    fn AXUIElementGetPid(element: CF, pid: *mut i32) -> i32;
    fn CGEventTapCreate(
        tap: u32,
        place: u32,
        options: u32,
        events: u64,
        callback: unsafe extern "C" fn(CF, u32, CF, *mut c_void) -> CF,
        info: *mut c_void,
    ) -> CF;
    fn CGEventGetFlags(event: CF) -> u64;
    fn CGEventGetIntegerValueField(event: CF, field: u32) -> i64;
    fn CGEventTapEnable(tap: CF, enable: bool);
    fn CGPreflightListenEventAccess() -> bool;
    fn CGRequestListenEventAccess() -> bool;
    fn AXIsProcessTrustedWithOptions(options: CF) -> bool;
    static kAXTrustedCheckOptionPrompt: CF;
    fn CGEventCreateKeyboardEvent(source: CF, key: u16, down: bool) -> CF;
    fn CGEventSetFlags(event: CF, flags: u64);
    fn CGEventPost(tap: u32, event: CF);
}
#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFRelease(value: CF);
    static kCFBooleanTrue: CF;
    fn CFEqual(a: CF, b: CF) -> bool;
    fn CFHash(value: CF) -> usize;
    fn CFStringCreateWithCString(allocator: CF, text: *const c_char, encoding: u32) -> CF;
    fn CFStringGetCString(value: CF, buffer: *mut c_char, size: isize, encoding: u32) -> bool;
    fn CFMachPortCreateRunLoopSource(allocator: CF, port: CF, order: isize) -> CF;
    fn CFRunLoopGetMain() -> CF;
    fn CFRunLoopAddSource(runloop: CF, source: CF, mode: CF);
    fn CFRunLoopRemoveSource(runloop: CF, source: CF, mode: CF);
    static kCFRunLoopCommonModes: CF;
    fn CFDictionaryCreate(
        allocator: CF,
        keys: *const CF,
        values: *const CF,
        count: isize,
        key_callbacks: *const c_void,
        value_callbacks: *const c_void,
    ) -> CF;
    fn CFDictionaryGetValue(dictionary: CF, key: CF) -> CF;
    fn CFNumberGetValue(number: CF, kind: isize, value: *mut c_void) -> bool;
    static kCFTypeDictionaryKeyCallBacks: u8;
    static kCFTypeDictionaryValueCallBacks: u8;
}
#[link(name = "Security", kind = "framework")]
unsafe extern "C" {
    fn SecCodeCopySelf(flags: u32, code: *mut CF) -> i32;
    fn SecCodeCopySigningInformation(code: CF, flags: u32, information: *mut CF) -> i32;
    static kSecCodeInfoFlags: CF;
}
#[link(name = "AVFoundation", kind = "framework")]
unsafe extern "C" {}
struct Owned(CF);
impl Drop for Owned {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CFRelease(self.0) }
        }
    }
}
fn cfstr(s: &str) -> Owned {
    let s = CString::new(s).expect("static AX name or validated text");
    Owned(unsafe { CFStringCreateWithCString(ptr::null(), s.as_ptr(), 0x08000100) })
}
fn request_accessibility(app: &Owned, name: &str) {
    let key = cfstr(name);
    unsafe { AXUIElementSetAttributeValue(app.0, key.0, kCFBooleanTrue) };
}
fn attribute(element: CF, name: &str) -> Option<Owned> {
    let mut out = ptr::null();
    let key = cfstr(name);
    let code = unsafe { AXUIElementCopyAttributeValue(element, key.0, &mut out) };
    (code == 0 && !out.is_null()).then(|| Owned(out))
}
fn string(value: CF) -> String {
    let mut bytes = [0u8; 256];
    if unsafe {
        CFStringGetCString(
            value,
            bytes.as_mut_ptr().cast(),
            bytes.len() as isize,
            0x08000100,
        )
    } {
        String::from_utf8_lossy(&bytes[..bytes.iter().position(|b| *b == 0).unwrap_or(bytes.len())])
            .into()
    } else {
        String::new()
    }
}
struct Focus {
    element: Owned,
    window: Option<Owned>,
    target: Target,
}
impl Focus {
    fn current() -> Result<Self, String> {
        if !unsafe { AXIsProcessTrusted() } {
            return Err("Enable Accessibility in System Settings, then relaunch".into());
        }
        let system = Owned(unsafe { AXUIElementCreateSystemWide() });
        let focused_app = attribute(system.0, "AXFocusedApplication");
        let element = initialized_focus(
            focused_app.as_ref(),
            request_accessibility,
            || attribute(system.0, "AXFocusedUIElement"),
            |app| attribute(app.0, "AXFocusedUIElement"),
        )
        .ok_or("Click an editable text field first")?;
        let mut pid = 0;
        unsafe { AXUIElementGetPid(element.0, &mut pid) };
        let role = attribute(element.0, "AXRole")
            .map(|s| string(s.0))
            .unwrap_or_default();
        let subrole = attribute(element.0, "AXSubrole")
            .map(|s| string(s.0))
            .unwrap_or_default();
        let secure = role.contains("Secure")
            || subrole.contains("Secure")
            || role.contains("Password")
            || subrole.contains("Password");
        let bundle = NSRunningApplication::runningApplicationWithProcessIdentifier(pid)
            .and_then(|app| app.bundleIdentifier())
            .map(|id| id.to_string())
            .unwrap_or_default();
        let editable = !crate::remote_review::rustdesk_bundle(&bundle)
            && crate::insertion::native_paste_surface(&bundle, &role, &subrole);
        eprintln!("focus role={role} editable={editable} secure={secure} paste={editable}");
        let window = attribute(element.0, "AXWindow");
        let target = Target {
            pid,
            element: unsafe { CFHash(element.0) } as u64,
            secure,
            editable,
        };
        Ok(Self {
            element,
            window,
            target,
        })
    }
    fn insert(
        &self,
        text: &str,
        lease: &mut LocalLease,
    ) -> Result<DeliveryOutcome, DeliveryFailure> {
        let now = Self::current().map_err(|_| DeliveryFailure::TargetChanged)?;
        if !allowed(&self.target, &now.target, text)
            || !unsafe { CFEqual(self.element.0, now.element.0) }
            || !same_window(
                self.window.as_ref(),
                now.window.as_ref(),
                |before, after| unsafe { CFEqual(before.0, after.0) },
            )
        {
            return Err(if now.target.secure {
                DeliveryFailure::SecureTarget
            } else if !now.target.editable {
                DeliveryFailure::UnsupportedTarget
            } else {
                DeliveryFailure::TargetChanged
            });
        }
        paste_text(text, lease, self)
    }
}
fn probe(focus: &Focus) -> Probe {
    match (focus.target.secure, focus.target.editable) {
        (true, _) => Probe::Secure,
        (_, true) => Probe::Editable,
        _ => Probe::NotEditable,
    }
}
fn focused_app_pid() -> i32 {
    let system = Owned(unsafe { AXUIElementCreateSystemWide() });
    let mut pid = 0;
    if let Some(app) = attribute(system.0, "AXFocusedApplication") {
        unsafe { AXUIElementGetPid(app.0, &mut pid) };
    }
    pid
}
fn is_rustdesk_app(pid: i32) -> bool {
    NSRunningApplication::runningApplicationWithProcessIdentifier(pid)
        .and_then(|app| app.bundleIdentifier())
        .is_some_and(|id| crate::remote_review::rustdesk_bundle(&id.to_string()))
}
fn paste_text(
    text: &str,
    lease: &mut LocalLease,
    focus: &Focus,
) -> Result<DeliveryOutcome, DeliveryFailure> {
    let main = MainThreadMarker::new().ok_or(DeliveryFailure::PasteDispatchFailed)?;
    // Creating events before changing the board prevents a missing shortcut from
    // leaving a new clipboard owner behind.
    let down = Owned(unsafe { CGEventCreateKeyboardEvent(ptr::null(), 9, true) });
    let up = Owned(unsafe { CGEventCreateKeyboardEvent(ptr::null(), 9, false) });
    if down.0.is_null() || up.0.is_null() {
        return Err(DeliveryFailure::PasteDispatchFailed);
    }
    let mut board = MacLocalBoard::new(NSPasteboard::generalPasteboard(), main, move || {
        let Ok(now) = Focus::current() else {
            return false;
        };
        if !allowed(&focus.target, &now.target, text)
            || !unsafe { CFEqual(focus.element.0, now.element.0) }
            || !same_window(
                focus.window.as_ref(),
                now.window.as_ref(),
                |before, after| unsafe { CFEqual(before.0, after.0) },
            )
        {
            return false;
        }
        unsafe {
            CGEventSetFlags(down.0, 1 << 20);
            CGEventSetFlags(up.0, 1 << 20);
            CGEventPost(1, down.0);
            CGEventPost(1, up.0);
        }
        true // Event dispatch is not confirmation that the target consumed text.
    });
    lease
        .send(&mut board, text)
        .map_err(|reason| match reason {
            crate::local_clipboard::Failure::PendingRestore => DeliveryFailure::PendingRestore,
            crate::local_clipboard::Failure::UnsupportedClipboard => {
                DeliveryFailure::UnsupportedClipboard
            }
            crate::local_clipboard::Failure::Changed => DeliveryFailure::ClipboardChanged,
            crate::local_clipboard::Failure::WriteFailed => DeliveryFailure::ClipboardWriteFailed,
            crate::local_clipboard::Failure::DispatchFailed => DeliveryFailure::PasteDispatchFailed,
        })?;
    Ok(DeliveryOutcome::PasteSent)
}

#[derive(Clone, Copy)]
enum Input {
    Flags(bool, bool),
    HotkeyDown,
    HotkeyAbort,
    Cancel,
    TapDisabled,
}
struct TapContext {
    sender: mpsc::SyncSender<Input>,
    dropped: AtomicBool,
    space: RefCell<crate::space_hotkey::HoldSpace>,
    origin: Instant,
    busy: std::cell::Cell<bool>,
    control: RefCell<crate::control_key::ControlKey>,
}
struct EventTap {
    port: Owned,
    source: Owned,
    _context: Box<TapContext>,
}
fn send_command(context: &TapContext, command: crate::space_hotkey::Command) {
    use crate::space_hotkey::Command;
    let input = match command {
        Command::Start => Input::Flags(true, false),
        Command::Finish => Input::Flags(false, false),
        Command::Cancel => Input::Cancel,
    };
    if context.sender.try_send(input).is_err() {
        context.dropped.store(true, Ordering::Release);
    }
}
unsafe extern "C" fn callback(_proxy: CF, kind: u32, event: CF, info: *mut c_void) -> CF {
    // A listen-only tap returns the event it was given whatever happens.
    embed::contain(|| unsafe { tap_event(kind, event, info) });
    event
}
/// # Safety
///
/// `info` is the `TapContext` the tap was created with and `event` the
/// event the tap delivered.
unsafe fn tap_event(kind: u32, event: CF, info: *mut c_void) {
    use crate::space_hotkey::Key;
    let context = unsafe { &*(info as *const TapContext) };
    if matches!(kind, 0xffff_fffe | 0xffff_ffff) {
        let _ = context.sender.try_send(Input::TapDisabled);
        return;
    }
    let flags = unsafe { CGEventGetFlags(event) };
    let code = unsafe { CGEventGetIntegerValueField(event, 9) };
    // Control is dictation; Control+Option marks it "answer aloud".
    let Ok(mut control) = context.control.try_borrow_mut() else {
        return;
    };
    let Some(key) = control.event(kind, code, flags, context.busy.get()) else {
        return;
    };
    drop(control);
    let Ok(mut space) = context.space.try_borrow_mut() else {
        return;
    };
    let action = space.key(key, context.origin.elapsed().as_millis() as u64);
    drop(space);
    if let Some(command) = action.command {
        send_command(context, command);
    }
    if matches!(key, Key::Down) {
        let _ = context.sender.try_send(Input::HotkeyDown);
    }
    if action.replay {
        let _ = context.sender.try_send(Input::HotkeyAbort);
    }
}
impl EventTap {
    fn new(sender: mpsc::SyncSender<Input>) -> Option<Self> {
        let mut context = Box::new(TapContext {
            sender,
            dropped: AtomicBool::new(false),
            space: RefCell::new(Default::default()),
            origin: Instant::now(),
            busy: std::cell::Cell::new(false),
            control: RefCell::new(Default::default()),
        });
        let port = unsafe {
            CGEventTapCreate(
                1,
                0,
                1, // Listen only: Control does not need to suppress or replay typing.
                (1 << 12) | (1 << 10),
                callback,
                (&mut *context as *mut TapContext).cast(),
            )
        };
        if port.is_null() {
            return None;
        }
        let port = Owned(port);
        let source = unsafe { CFMachPortCreateRunLoopSource(ptr::null(), port.0, 0) };
        if source.is_null() {
            return None;
        }
        let source = Owned(source);
        unsafe {
            CFRunLoopAddSource(CFRunLoopGetMain(), source.0, kCFRunLoopCommonModes);
            CGEventTapEnable(port.0, true)
        };
        Some(Self {
            port,
            source,
            _context: context,
        })
    }
}
impl Drop for EventTap {
    fn drop(&mut self) {
        unsafe {
            CGEventTapEnable(self.port.0, false);
            CFRunLoopRemoveSource(CFRunLoopGetMain(), self.source.0, kCFRunLoopCommonModes)
        }
    }
}
/// A spoken engine command and what the worker learned before the UI applies it.
struct SpokenCommand {
    command: crate::engine_command::Command,
    local: Result<(), String>,
    cloud: Result<(), String>,
    offline_all: bool,
}
enum Spoken {
    Text(crate::cleanup::Outcome),
    Command(
        String,
        crate::engine_command::Command,
        Result<(), String>,
        Result<(), String>,
    ),
}
enum InstallEvent {
    Progress(String),
    Done(Result<(), String>),
}
struct Completion {
    command: Option<SpokenCommand>,
    cleanup: Option<crate::cleanup::Disposition>,
    input_failed: bool,
    generation: u64,
    result: Result<String, String>,
}
fn shape(mtm: MainThreadMarker, parent: &NSView, radius: f64) -> Retained<NSBox> {
    let shape = NSBox::new(mtm);
    shape.setBoxType(NSBoxType::Custom);
    shape.setTitlePosition(NSTitlePosition::NoTitle);
    shape.setBorderWidth(0.0);
    shape.setCornerRadius(radius);
    shape.setFillColor(&NSColor::whiteColor());
    shape.setHidden(true);
    parent.addSubview(&shape);
    shape
}
/// Click-through pill anchored bottom-centre; eases between looks on the pump timer.
struct Pill {
    panel: Retained<NSPanel>,
    body: Retained<NSBox>,
    bars: Vec<Retained<NSBox>>,
    dots: Vec<Retained<NSBox>>,
    label: Retained<NSTextField>,
    look: Look,
    size: (f64, f64),
    frame: NSRect,
    text_width: f64,
    content: bool,
    /// The engine transcribing this recording, shown beside "Recording".
    engine: &'static str,
}
impl Pill {
    fn new(mtm: MainThreadMarker) -> Result<Self, String> {
        let size = Look::Idle.size(0.0);
        let panel = NSPanel::initWithContentRect_styleMask_backing_defer(
            NSPanel::alloc(mtm),
            NSRect::new(NSPoint::ZERO, NSSize::new(size.0, size.1)),
            NSWindowStyleMask::NonactivatingPanel | NSWindowStyleMask::Borderless,
            NSBackingStoreType::Buffered,
            false,
        );
        panel.setLevel(25);
        panel.setCollectionBehavior(
            NSWindowCollectionBehavior::CanJoinAllSpaces
                | NSWindowCollectionBehavior::FullScreenAuxiliary,
        );
        panel.setHidesOnDeactivate(false);
        panel.setIgnoresMouseEvents(true);
        panel.setOpaque(false);
        panel.setHasShadow(false);
        panel.setBackgroundColor(Some(&NSColor::clearColor()));
        unsafe { panel.setReleasedWhenClosed(false) };
        let content = panel.contentView().ok_or("No panel content")?;
        let body = shape(mtm, &content, size.1 / 2.0);
        body.setBorderWidth(0.5);
        body.setHidden(false);
        let bars = (0..indicator::BARS)
            .map(|_| shape(mtm, &content, indicator::BAR_WIDTH / 2.0))
            .collect();
        let dots = (0..indicator::DOTS)
            .map(|_| shape(mtm, &content, indicator::DOT_SIZE / 2.0))
            .collect();
        let label = NSTextField::labelWithString(&NSString::new(), mtm);
        label.setFont(Some(&NSFont::systemFontOfSize_weight(11.0, unsafe {
            NSFontWeightMedium
        })));
        label.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);
        label.setHidden(true);
        content.addSubview(&label);
        let mut pill = Self {
            panel,
            body,
            bars,
            dots,
            label,
            look: Look::Idle,
            size,
            frame: NSRect::ZERO,
            text_width: 0.0,
            content: false,
            engine: "",
        };
        pill.paint();
        pill.place();
        pill.panel.orderFrontRegardless();
        Ok(pill)
    }
    /// A streaming partial: replace the text where it is. The Live pill has
    /// one fixed width, so nothing is re-laid out, hidden or eased (nolanmak/murmur-deprecated#100).
    fn set_live_text(&mut self, text: &str) {
        if self.label.stringValue().to_string() == text {
            return;
        }
        self.label.setStringValue(&NSString::from_str(text));
        self.text_width = self.label.intrinsicContentSize().width;
    }
    /// Click-through except while it offers a restart for stuck microphone
    /// ownership; the click itself is seen by the shell's event monitor.
    fn set_clickable(&self, clickable: bool) {
        if self.panel.ignoresMouseEvents() == clickable {
            self.panel.setIgnoresMouseEvents(!clickable);
        }
    }
    fn set_text(&mut self, text: &str) {
        if self.label.stringValue().to_string() == text {
            return;
        }
        self.label.setStringValue(&NSString::from_str(text));
        self.text_width = self.label.intrinsicContentSize().width;
        self.label.setHidden(true);
        self.content = false;
    }
    fn paint(&self) {
        let white = |alpha| NSColor::colorWithWhite_alpha(1.0, alpha);
        let (fill, border) = match self.look {
            Look::Idle => (NSColor::colorWithWhite_alpha(0.0, 0.5), white(0.2)),
            Look::Warning => (
                NSColor::colorWithSRGBRed_green_blue_alpha(1.0, 0.62, 0.1, 0.92),
                white(0.25),
            ),
            Look::Armed => (NSColor::colorWithWhite_alpha(0.25, 0.7), white(0.3)),
            Look::Success => (
                NSColor::colorWithSRGBRed_green_blue_alpha(0.2, 0.8, 0.4, 0.95),
                white(0.25),
            ),
            _ => (NSColor::colorWithWhite_alpha(0.06, 0.88), white(0.16)),
        };
        let text_gray = if self.look == Look::Warning {
            0.08
        } else {
            0.96
        };
        self.label
            .setTextColor(Some(&NSColor::colorWithWhite_alpha(text_gray, 1.0)));
        self.body.setFillColor(&fill);
        self.body.setBorderColor(&border);
    }
    fn place(&mut self) {
        let Some(screen) = NSScreen::mainScreen(self.panel.mtm()) else {
            return;
        };
        let visible = screen.visibleFrame();
        // Even widths keep the centre on a whole point while easing.
        let (width, height) = ((self.size.0 / 2.0).round() * 2.0, self.size.1.round());
        let frame = NSRect::new(
            NSPoint::new(
                (visible.origin.x + (visible.size.width - width) / 2.0).round(),
                (visible.origin.y + 9.0).round(),
            ),
            NSSize::new(width, height),
        );
        if frame != self.frame {
            self.frame = frame;
            self.panel.setFrame_display(frame, true);
            self.body
                .setFrame(NSRect::new(NSPoint::ZERO, NSSize::new(width, height)));
            self.body.setCornerRadius(height / 2.0);
        }
    }
    fn render(&mut self, look: Look, now: u64) {
        if look != Look::Live
            && let Some(label) = look.activity_text(self.engine)
        {
            self.set_text(&label);
        }
        if look != self.look {
            self.look = look;
            self.label.setLineBreakMode(if look == Look::Live {
                NSLineBreakMode::ByTruncatingMiddle
            } else {
                NSLineBreakMode::ByTruncatingTail
            });
            self.paint();
            self.content = false;
            for view in self.bars.iter().chain(&self.dots) {
                view.setHidden(true);
            }
            self.label.setHidden(true);
            self.panel.orderFrontRegardless();
        }
        let target = look.size(self.text_width);
        if self.size != target {
            self.size = (
                indicator::ease(self.size.0, target.0),
                indicator::ease(self.size.1, target.1),
            );
            self.place();
        }
        if !self.content && self.size == target {
            self.content = true;
            self.reveal();
        }
        if self.content {
            self.animate(now);
        }
    }
    fn reveal(&self) {
        let (width, height) = (self.frame.size.width, self.frame.size.height);
        match self.look {
            Look::Listening => self.bars.iter().for_each(|bar| bar.setHidden(false)),
            Look::Starting | Look::Processing => {
                let pitch = indicator::DOT_SIZE + indicator::DOT_GAP;
                let left = width - indicator::NOTICE_PADDING - indicator::DOTS as f64 * pitch
                    + indicator::DOT_GAP;
                for (i, dot) in self.dots.iter().enumerate() {
                    let x = left + i as f64 * pitch;
                    dot.setFrame(NSRect::new(
                        NSPoint::new(x, (height - indicator::DOT_SIZE) / 2.0),
                        NSSize::new(indicator::DOT_SIZE, indicator::DOT_SIZE),
                    ));
                    dot.setAlphaValue(0.9);
                    dot.setHidden(false);
                }
            }
            _ => {}
        }
        if self.look.activity_label().is_some() || matches!(self.look, Look::Warning | Look::Notice)
        {
            // The label cell insets its text by 2pt on each side.
            let inset = indicator::NOTICE_PADDING - 2.0;
            let line = self.label.intrinsicContentSize().height.ceil();
            self.label.setFrame(NSRect::new(
                NSPoint::new(inset, ((height - line) / 2.0).round()),
                NSSize::new(width - 2.0 * inset - self.look.animation_width(), line),
            ));
            self.label.setHidden(false);
        }
    }
    fn animate(&self, now: u64) {
        let (width, height) = (self.frame.size.width, self.frame.size.height);
        match self.look {
            Look::Listening => {
                let pitch = indicator::BAR_WIDTH + indicator::BAR_GAP;
                let left = width - indicator::NOTICE_PADDING - indicator::BARS as f64 * pitch
                    + indicator::BAR_GAP;
                for (i, bar) in self.bars.iter().enumerate() {
                    let bar_height = indicator::bar_height(i, now);
                    bar.setFrame(NSRect::new(
                        NSPoint::new(left + i as f64 * pitch, (height - bar_height).round() / 2.0),
                        NSSize::new(indicator::BAR_WIDTH, bar_height),
                    ));
                }
            }
            Look::Starting => {
                for (i, dot) in self.dots.iter().enumerate() {
                    dot.setAlphaValue(indicator::dot_alpha(i, now));
                }
            }
            Look::Processing => {
                for (i, dot) in self.dots.iter().enumerate() {
                    let mut origin = dot.frame().origin;
                    origin.y = (height - indicator::DOT_SIZE) / 2.0 + indicator::dot_lift(i, now);
                    dot.setFrameOrigin(origin);
                }
            }
            _ => {}
        }
    }
}

struct Shell {
    core: Dictation,
    sleep_events: super::macos_sleep::SleepEvents,
    control: Arc<AtomicU8>,
    focus: Option<Focus>,
    input: mpsc::Receiver<Input>,
    sender: mpsc::SyncSender<Input>,
    tap: Option<EventTap>,
    result: mpsc::Receiver<Completion>,
    completed: mpsc::Sender<Completion>,
    /// The standalone app's menu-bar item. Embedded, the host owns the only one.
    _tray: Option<TrayIcon>,
    clicks: Clicks,
    /// Embedded: the host's say on restarting the process it shares (D11).
    host: Option<Host>,
    status: MenuItem,
    speech: crate::speech::Selection,
    transcription_menu: super::macos_transcription::TranscriptionMenu,
    engines: super::macos_engines::Engines,
    /// Status lines from an explicit Parakeet model install.
    install_events: Option<mpsc::Receiver<InstallEvent>>,
    /// The engine before the last switch, for "Murmur, undo".
    previous_provider: Option<crate::speech::Provider>,
    language_menu: super::macos_language::LanguageMenu,
    vocabulary_menu: super::macos_vocabulary::VocabularyMenu,
    cleanup_menu: super::macos_cleanup::CleanupMenu,
    cleanup_service: crate::cleanup_http::Service,
    _native_menu: Menu,
    pill: Pill,
    indicator: Indicator,
    warning: Option<String>,
    permissions: Snapshot,
    onboarding: Onboarding,
    prompted_at: Instant,
    last: crate::transcript::Latest,
    history: Option<history::Worker>,
    started: Instant,
    released: Instant,
    retry_at: Instant,
    smoke: bool,
    smoke_started: bool,
    launched: Instant,
    receiving: Arc<AtomicBool>,
    microphone_startup: crate::capture::MicrophoneStartup,
    microphone_notice: Option<&'static str>,
    self_heal: crate::self_heal::SelfHeal,
    restart_log: crate::self_heal::RestartLog,
    menu: Root,
    reopen: MenuItem,
    restart_prominent: bool,
    pill_clicked: Rc<Cell<bool>>,
    _pill_monitor: Option<Retained<objc2::runtime::AnyObject>>,
    microphone_readiness: crate::readiness::Monitor<fotw_audio::platform::macos::InputSnapshot>,
    readiness_status: crate::readiness::Status,
    readiness_focus: i32,
    readiness_reason: Option<String>,
    speech_progress: crate::fallback::Progress,
    speech_stage: crate::fallback::Stage,
    remote_mode: bool,
    recording_remote: bool,
    /// The dictation being finished was Control+Option.
    recording_speak: bool,
    remote_toggle: MenuItem,
    remote_profile: MenuItem,
    /// Selected by the user before the first remote review.
    profile: Option<crate::remote::Profile>,
    review: crate::remote_review::Review,
    clipboard_lease: crate::remote_clipboard::Lease,
    local_lease: LocalLease,
    local_fixture: bool,
    fixture_target: Option<Focus>,
    remote_copy_generation: u64,
    selected_remote: crate::remote_review::Selection<RustDeskWindow>,
    /// Last app asked to expose accessibility, when, and when focus was last checked.
    prewarmed: (i32, Instant),
    prewarm_checked: Instant,
}
impl Shell {
    fn new(mtm: MainThreadMarker, embed: Option<Embed>) -> Result<Self, String> {
        // Opt-in native integration fixture. No credentials or microphone are used.
        let remote_fixture = std::env::args().any(|arg| arg == "--remote-fixture");
        let local_fixture =
            cfg!(debug_assertions) && std::env::args().any(|arg| arg == "--local-fixture");
        let embedded = embed.is_some();
        let Items {
            root: menu,
            status,
            transcription_menu,
            language_menu,
            vocabulary_menu,
            cleanup_menu,
            reopen,
            remote_toggle,
            remote_profile,
        } = Items::build(
            embedded,
            local_fixture,
            Paths {
                profile: crate::vocabulary::Profile::path(),
                cleanup: crate::cleanup_config::Settings::path(),
                policy: crate::cleanup_config::NetworkPolicy::path(),
            },
        )?;
        let speech = crate::speech::Selection::load(crate::speech::Settings::path());
        if speech.error().is_some() {
            status.set_text(INVALID_SPEECH);
        }
        transcription_menu.refresh(
            speech.provider(),
            cleanup_menu.speech_label(
                speech_label(speech.provider()),
                offline_label(speech.settings()),
            ),
        );
        // The Edit menu gives the vocabulary editor its copy and paste
        // shortcuts. An accessory app shows no menu bar, and the recorder
        // installs no main menu of its own, so this is safe embedded too.
        let native_menu = Menu::new();
        let application_menu = muda::Submenu::new("Murmur", true);
        application_menu
            .append(&muda::PredefinedMenuItem::hide(None))
            .map_err(|e| e.to_string())?;
        native_menu
            .append(&application_menu)
            .map_err(|e| e.to_string())?;
        native_menu
            .append(&super::macos_vocabulary::edit_menu()?)
            .map_err(|e| e.to_string())?;
        native_menu.init_for_nsapp();
        if remote_fixture {
            remote_toggle.set_text("Remote review mode: On");
        }
        let (clicks, host, tray) = match embed {
            Some(embed) => (
                Clicks::Forwarded(embed.menu_events),
                Some(Host {
                    may_relaunch: embed.may_relaunch,
                    request_quit: embed.request_quit,
                }),
                None,
            ),
            None => {
                let Root::Bar(bar) = &menu else {
                    unreachable!("the standalone menu is a menu bar item's menu")
                };
                let tray = TrayIconBuilder::new()
                    .with_title("Control")
                    .with_tooltip("Murmur")
                    .with_menu(Box::new(bar.clone()))
                    .build()
                    .map_err(|e| e.to_string())?;
                (Clicks::Global, None, Some(tray))
            }
        };
        let engines = super::macos_engines::Engines::new(speech.settings());
        let pill = Pill::new(mtm)?;
        let pill_clicked = Rc::new(Cell::new(false));
        let pill_monitor = {
            let clicked = pill_clicked.clone();
            let panel = Retained::as_ptr(&pill.panel).cast::<c_void>() as usize;
            let block = RcBlock::new(move |event: NonNull<NSEvent>| -> *mut NSEvent {
                embed::contain(|| {
                    // AppKit passes a valid event for the duration of the handler.
                    let window = unsafe { event.as_ref() }.window(mtm);
                    if window
                        .is_some_and(|w| Retained::as_ptr(&w).cast::<c_void>() as usize == panel)
                    {
                        clicked.set(true);
                    }
                });
                event.as_ptr() // observe only; AppKit still delivers the click
            });
            // The handler returns the event it was given, a valid pointer.
            unsafe {
                NSEvent::addLocalMonitorForEventsMatchingMask_handler(
                    NSEventMask::LeftMouseDown,
                    &block,
                )
            }
        };
        let restart_log = crate::self_heal::RestartLog::load(
            crate::self_heal::RestartLog::default_path()
                .unwrap_or_else(|_| std::env::temp_dir().join("murmur-microphone-restarts")),
        );
        let (sender, input) = mpsc::sync_channel(128);
        let permissions = permission_snapshot(signed_ad_hoc());
        let tap = permissions
            .input_monitoring
            .then(|| EventTap::new(sender.clone()))
            .flatten();
        eprintln!("{}", permissions.report(tap.is_some()));
        let (completed, result) = mpsc::channel();
        Ok(Self {
            core: Dictation::default(),
            sleep_events: super::macos_sleep::SleepEvents::new(),
            control: Arc::new(AtomicU8::new(2)),
            focus: None,
            input,
            sender,
            tap,
            result,
            completed,
            _tray: tray,
            clicks,
            host,
            status,
            speech,
            transcription_menu,
            engines,
            install_events: None,
            previous_provider: None,
            language_menu,
            vocabulary_menu,
            cleanup_menu,
            cleanup_service: Default::default(),
            _native_menu: native_menu,
            pill,
            indicator: Indicator::default(),
            warning: None,
            permissions,
            onboarding: Onboarding::default(),
            prompted_at: Instant::now(),
            last: if local_fixture {
                LOCAL_FIXTURE_TEXT.into()
            } else if remote_fixture {
                "Synthetic dictation test — Café 👋".into()
            } else {
                crate::transcript::Latest::default()
            },
            history: if local_fixture || remote_fixture {
                None
            } else {
                crate::vocabulary::Profile::path().ok().and_then(|path| {
                    history::Worker::start(path.with_file_name("dictation-history.enc"))
                })
            },
            started: Instant::now(),
            released: Instant::now(),
            retry_at: Instant::now(),
            smoke: std::env::args().any(|a| a == "--smoke"),
            smoke_started: false,
            launched: Instant::now(),
            receiving: Arc::new(AtomicBool::new(false)),
            microphone_startup: Default::default(),
            microphone_notice: None,
            self_heal: crate::self_heal::SelfHeal::new(Default::default()),
            restart_log,
            menu,
            reopen,
            restart_prominent: false,
            pill_clicked,
            _pill_monitor: pill_monitor,
            microphone_readiness: crate::readiness::Monitor::new(Duration::from_secs(30)),
            readiness_status: crate::readiness::Status::Inactive,
            readiness_focus: 0,
            readiness_reason: None,
            speech_progress: Default::default(),
            speech_stage: Default::default(),
            remote_mode: remote_fixture,
            recording_remote: remote_fixture,
            recording_speak: false,
            remote_toggle,
            remote_profile,
            profile: None,
            review: Default::default(),
            clipboard_lease: Default::default(),
            local_lease: LocalLease::default(),
            local_fixture,
            fixture_target: None,
            remote_copy_generation: 0,
            selected_remote: Default::default(),
            prewarmed: (0, Instant::now()),
            prewarm_checked: Instant::now(),
        })
    }
    fn status(&self, message: &str) {
        self.status.set_text(message);
    }
    fn refresh_speech_menu(&mut self) {
        let title = self.cleanup_menu.speech_label(
            speech_label(self.speech.provider()),
            offline_label(self.speech.settings()),
        );
        self.transcription_menu
            .refresh(self.speech.provider(), title);
    }
    /// Load and warm Parakeet in the background when the next dictation may
    /// use it, so the first utterance pays no model load or Core ML compile.
    /// With streaming chosen only the streaming engine is warmed (nolanmak/murmur-deprecated#100): its
    /// batch fallback loads on demand, so both 0.6B models are not resident
    /// together just in case.
    fn warm_local_engine(&self) {
        let Some(settings) = self.speech.settings() else {
            return;
        };
        if settings.provider == crate::speech::Provider::LocalStreaming {
            crate::local_streaming::Endpoint::shared().service().warm();
            return;
        }
        let engine = if self.cleanup_menu.offline_all() {
            Some(settings.effective_local_engine())
        } else {
            settings.provider.local_engine()
        };
        if engine == Some(crate::speech::LocalEngine::Parakeet) {
            crate::local_parakeet::Endpoint::shared().service().warm();
        }
    }
    fn handle_transcription(&mut self, action: super::macos_transcription::Action) {
        use super::macos_transcription::Action;
        if self.core.phase != Phase::Idle || self.install_events.is_some() {
            self.refresh_speech_menu();
            self.show("Finish dictation or the model install before changing transcription");
            return;
        }
        self.engines.cancel();
        match action {
            Action::Choose(provider) => {
                let before = self.speech.provider().cloned();
                match crate::speech::Settings::path()
                    .and_then(|path| self.speech.choose(provider, &path))
                {
                    Ok(()) => {
                        release_streaming_if_left(before.as_ref(), self.speech.provider());
                        if before.as_ref() != self.speech.provider() {
                            self.previous_provider = before;
                        }
                        self.refresh_speech_menu();
                        self.warm_local_engine();
                        self.show("Transcription engine saved for the next recording");
                    }
                    Err(error) => {
                        self.refresh_speech_menu();
                        self.show(&error);
                    }
                }
            }
            Action::InstallParakeet => self.install_parakeet(),
        }
    }
    /// The only path that downloads a model in the app: an explicit menu
    /// action while no dictation runs. Dictation refuses until it finishes.
    fn install_parakeet(&mut self) {
        let (tx, rx) = mpsc::channel();
        self.install_events = Some(rx);
        self.transcription_menu
            .set_install_text("Installing Parakeet model…");
        self.show("Installing the Parakeet model; dictation waits until it finishes");
        std::thread::spawn(move || {
            let progress_tx = tx.clone();
            let progress: crate::local_parakeet::Progress = Arc::new(move |line: String| {
                let _ = progress_tx.send(InstallEvent::Progress(line));
            });
            let service = crate::local_parakeet::Endpoint::shared().service().clone();
            let result = crate::capture::block_on_detached(async move {
                service
                    .install(crate::local_parakeet::InstallSources::default(), progress)
                    .await
            })
            .and_then(|r| r);
            let _ = tx.send(InstallEvent::Done(result));
        });
    }
    fn drain_install_events(&mut self) {
        let Some(events) = &self.install_events else {
            return;
        };
        let mut last = None;
        let mut done = None;
        loop {
            match events.try_recv() {
                Ok(InstallEvent::Progress(line)) => last = Some(line),
                Ok(InstallEvent::Done(result)) => {
                    done = Some(result);
                    break;
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    done = Some(Err("The Parakeet model install stopped unexpectedly".into()));
                    break;
                }
            }
        }
        if let Some(line) = last {
            self.status(&format!("Installing Parakeet model · {line}"));
        }
        if let Some(result) = done {
            self.install_events = None;
            self.transcription_menu
                .set_install_text("Install Parakeet model…");
            match result {
                Ok(()) => self.show("Parakeet model installed · loading it for the next dictation"),
                Err(error) => self.show(&error),
            }
        }
    }
    fn apply_engine_command(&mut self, spoken: &SpokenCommand) {
        let decision = crate::engine_command::decide(
            spoken.command,
            self.speech.provider(),
            self.previous_provider.as_ref(),
            self.speech.local_engine(),
            spoken.offline_all,
            &spoken.local,
            &spoken.cloud,
        );
        self.apply_engine_decision(decision);
    }
    /// The engine shortcut: count presses, show the candidate, and apply it
    /// once its notice has gone away.
    fn pump_engines(&mut self) {
        use super::macos_engines::Step;
        let idle = self.core.phase == Phase::Idle
            && self.install_events.is_none()
            && !self.cleanup_menu.network_error();
        let now = self.now();
        for step in self
            .engines
            .poll(&self.speech, self.cleanup_menu.offline_all(), idle, now)
        {
            match step {
                Step::Show(text) => self.show(&text),
                Step::Decide(decision) => self.apply_engine_decision(decision),
            }
        }
        self.transcription_menu.set_enabled(
            idle_menu(self.core.phase, &self.install_events),
            self.engines.known(),
        );
    }
    fn apply_engine_decision(&mut self, decision: crate::engine_command::Decision) {
        use crate::engine_command::Decision;
        let current = self.speech.provider().cloned();
        match decision {
            Decision::Switch { to, message } => {
                match crate::speech::Settings::path().and_then(|path| self.speech.choose(to, &path))
                {
                    Ok(()) => {
                        release_streaming_if_left(current.as_ref(), self.speech.provider());
                        self.previous_provider = current;
                        self.refresh_speech_menu();
                        self.warm_local_engine();
                        self.show(&message);
                    }
                    Err(error) => self.show(&error),
                }
            }
            Decision::Refuse(message) | Decision::Report(message) => self.show(&message),
        }
    }
    fn show(&mut self, message: &str) {
        // A fresh result owns the transient notice. If native cleanup is still
        // pending, the next pump reinstates that higher-priority explanation.
        self.microphone_notice = None;
        self.status(message);
        if let Some(text) = self.indicator.message(message, self.now()) {
            self.pill.set_text(&text);
        }
    }
    fn now(&self) -> u64 {
        self.launched.elapsed().as_millis() as u64
    }
    /// Keep the cached permission status in sync for both polling and user actions.
    fn refresh_permissions(&mut self) -> Snapshot {
        let snapshot = permission_snapshot(self.permissions.ad_hoc);
        if permissions::newly_granted(&self.permissions, &snapshot)
            .contains(&Grant::InputMonitoring)
            || (snapshot.input_monitoring && self.tap.is_none())
        {
            // A listener created before the grant may never receive events.
            self.tap = EventTap::new(self.sender.clone());
        }
        self.permissions = snapshot;
        let warning = snapshot.warning().or_else(|| {
            self.tap.is_none().then(|| {
                format!(
                    "Keyboard access unavailable — Reopen Murmur or use Start dictation in the {} menu",
                    crate::menu_name()
                )
            })
        });
        if warning != self.warning {
            let show = warning.is_some() || self.core.phase == Phase::Idle;
            self.warning = warning;
            if show {
                self.status(&self.ready());
            }
        }
        snapshot
    }
    fn check_permissions(&mut self) {
        let snapshot = self.refresh_permissions();
        if self.onboarding.waiting() && self.prompted_at.elapsed() >= PROMPT_WAIT {
            self.onboarding.expire_wait(&snapshot);
        }
        if self.core.phase == Phase::Idle
            && self.microphone_startup.state() == crate::capture::MicrophoneState::Idle
            && let Some(grant) = self.onboarding.next(&snapshot)
        {
            self.prompted_at = Instant::now();
            perform(permissions::request(grant, &snapshot));
        }
    }
    /// Refuses a dictation that cannot be delivered, naming the grant and opening its pane.
    fn permitted(&mut self, route: Route) -> bool {
        let snapshot = self.refresh_permissions();
        let Err(grant) = snapshot.gate(route) else {
            return true;
        };
        self.last.begin();
        self.cancel();
        open_settings(grant);
        self.show(&permissions::blocked_message(grant, &snapshot));
        false
    }
    fn ready(&self) -> String {
        if let Some(message) = self
            .self_heal
            .notice(self.microphone_startup.state(), self.core.phase)
        {
            return message.into();
        }
        if let Some(warning) = &self.warning {
            return warning.clone();
        }
        if self.cleanup_menu.network_error() {
            return "Privacy settings invalid · choose Offline-all to repair".into();
        }
        if self.speech.error().is_some() {
            return INVALID_SPEECH.into();
        }
        match self.microphone_readiness.message() {
            Some(message) => match &self.readiness_reason {
                Some(reason)
                    if self.microphone_readiness.status() != crate::readiness::Status::Ready =>
                {
                    format!("{reason} · {message}")
                }
                _ => message.into(),
            },
            None if self.remote_mode => "Choose Start dictation for remote review".into(),
            None => "Hold Control to dictate".into(),
        }
    }
    fn cancel(&mut self) {
        if let Some(tap) = &self.tap {
            tap._context.space.borrow_mut().suspend();
        }
        self.indicator.disarm();
        self.microphone_readiness.cancel();
        self.review.cancel();
        self.control.store(2, Ordering::Release);
        if self.core.cancel() {
            self.focus = None;
            self.show("Cancelled");
        }
    }
    fn start(&mut self) {
        // A pending switch belongs to no dictation: this one keeps the engine
        // that is saved now.
        self.engines.cancel();
        self.pill.engine = self.speech.settings().map_or("", |s| {
            crate::engine_hotkey::tag(&s.provider, s.local_engine, self.cleanup_menu.offline_all())
        });
        // Gate both shortcut and menu starts before focus preflight or capture.
        // A remote desktop forwards its Control key here; dictating then would
        // only spend speech credits on this Mac's microphone.
        if let Some(remote) = crate::remote_session::current() {
            self.last.begin();
            self.cancel();
            self.show(remote.message());
            return;
        }
        let Some(route) = crate::remote_review::recording_destination(
            self.remote_mode,
            is_rustdesk_app(focused_app_pid()),
        ) else {
            self.cancel();
            self.show("Enable Remote review mode to dictate for RustDesk");
            return;
        };
        if !self.permitted(route) {
            return;
        }
        self.microphone_readiness.cancel();
        if self.microphone_startup.state() != crate::capture::MicrophoneState::Idle {
            self.last.begin();
            self.cancel();
            self.show(&self.ready());
            return;
        }
        if self.speech.error().is_some() || self.cleanup_menu.network_error() {
            self.cancel();
            self.show(&self.ready());
            return;
        }
        // A new attempt supersedes any previous copy or review action.
        self.last.begin();
        // The install menu item promises dictation waits for it, whatever the
        // engine. The hotkey path has already entered Recording, so cancel.
        if let Some(hold) = crate::local_parakeet::Endpoint::shared()
            .service()
            .dictation_hold()
        {
            self.cancel();
            self.show(hold);
            return;
        }
        self.recording_remote = route == Route::RemoteReview;
        let focus = self.preflight_focus();
        // Focus settling can outlast a grant change, even when it finds no target.
        if !self.permitted(route) {
            return;
        }
        let focus = match focus {
            Ok(focus) => focus,
            Err(reason) => {
                self.cancel();
                self.show(reason.message());
                return;
            }
        };
        self.begin_attempt(focus, "◌ Starting microphone…");
        let control = self.control.clone();
        let completed = self.completed.clone();
        let generation = self.core.generation();
        let receiving = self.receiving.clone();
        let startup = self.microphone_startup.clone();
        let progress = self.speech_progress.clone();
        let speech = self.speech.clone();
        let previous = self.previous_provider.clone();
        let remote_cleanup = self.recording_remote;
        let cleanup_service = self.cleanup_service.clone();
        std::thread::spawn(move || {
            let fault = Arc::new(AtomicBool::new(false));
            let mut cleanup_notice = None;
            let mut spoken_command = None;
            let result = crate::core::contain_worker(|| {
                let vocabulary =
                    crate::vocabulary::Profile::load(&crate::vocabulary::Profile::path()?)?;
                let policy = crate::cleanup_config::NetworkPolicy::load(
                    &crate::cleanup_config::NetworkPolicy::path()?,
                )?;
                let privacy = if policy.offline_all {
                    crate::cleanup::Privacy::OfflineAll
                } else {
                    crate::cleanup::Privacy::Configured
                };
                let settings = crate::cleanup_config::Settings::path()
                    .and_then(|p| crate::cleanup_config::Settings::load(&p));
                let provider = speech
                    .capture_provider_with_privacy(policy.offline_all, crate::config::load)?;
                let changes = fotw_audio::device_change::DeviceChangeSignal::new();
                let input_changes = changes.clone();
                let input = crate::capture::InputPreparation::new(move || {
                    let platform = fotw_audio::platform::macos::MacOsPlatform::new();
                    let watch = platform
                        .watch_devices(input_changes)
                        .map_err(|_| "Cannot monitor microphone changes; try again".to_string())?;
                    let tap = platform
                        .open_mic(&DeviceId::new("default"), FormatRequest::any())
                        .map_err(|_| "No microphone available".to_string())?;
                    Ok(crate::capture::PreparedInput::watched(tap, watch))
                })
                .with_fault_signal(fault.clone());
                let outcome = crate::capture::block_on_detached(async {
                    let raw = crate::capture::run_provider_raw_with_preparation(
                        input,
                        provider,
                        control.clone(),
                        receiving,
                        progress,
                        startup,
                        changes,
                        vocabulary.clone(),
                    )
                    .await?;
                    // A whole-utterance engine command is never cleaned up,
                    // expanded or inserted; it is applied by the UI instead.
                    if let Some(command) = crate::engine_command::parse(&raw) {
                        // Probe the local engine this command would land on.
                        let engine = crate::engine_command::target(
                            command,
                            previous.as_ref(),
                            speech.local_engine(),
                        );
                        // In the saved language, as the next dictation will use it.
                        let (local, cloud) = crate::engine_command::probe(
                            engine.as_ref(),
                            speech.settings(),
                            &vocabulary.language,
                            || crate::config::load().map(|_| ()),
                        )
                        .await;
                        return Ok::<_, String>(Spoken::Command(raw, command, local, cloud));
                    }
                    let outcome = cleanup_service
                        .run(
                            &raw,
                            &vocabulary,
                            settings.as_ref().map_err(String::as_str),
                            privacy,
                            control,
                            crate::config::load_named,
                        )
                        .await?;
                    Ok::<_, String>(Spoken::Text(outcome.for_destination(&raw, remote_cleanup)))
                })??;
                match outcome {
                    Spoken::Text(outcome) => {
                        cleanup_notice = Some(outcome.disposition);
                        Ok(outcome.text)
                    }
                    Spoken::Command(raw, command, local, cloud) => {
                        spoken_command = Some(SpokenCommand {
                            command,
                            local,
                            cloud,
                            offline_all: policy.offline_all,
                        });
                        Ok(raw)
                    }
                }
            });
            let _ = completed.send(Completion {
                command: spoken_command,
                cleanup: cleanup_notice,
                input_failed: fault.load(Ordering::Acquire),
                generation,
                result,
            });
        });
    }
    fn preflight_focus(&mut self) -> Result<Option<Focus>, DeliveryFailure> {
        let focus = if self.remote_mode {
            Focus::current().ok()
        } else {
            settle_focus(|| Focus::current().ok(), probe, std::thread::sleep)
        };
        match preflight(focus.as_ref().map(probe), self.remote_mode) {
            Preflight::Use => Ok(focus),
            Preflight::ReviewOnly => Ok(None),
            Preflight::Refuse(failure) => Err(failure),
        }
    }
    /// Asks the frontmost app to build its accessibility tree before Control is held.
    fn prewarm(&mut self) {
        if self.prewarm_checked.elapsed() < Duration::from_millis(250) {
            return;
        }
        self.prewarm_checked = Instant::now();
        let pid = focused_app_pid();
        let (last, at) = self.prewarmed;
        // Chrome can drop the request later, so repeat it periodically.
        if pid <= 0 || (pid == last && at.elapsed() < Duration::from_secs(3)) {
            return;
        }
        let app = Owned(unsafe { AXUIElementCreateApplication(pid) });
        initialize_accessibility(&app, request_accessibility);
        self.prewarmed = (pid, Instant::now());
    }
    fn begin_attempt(&mut self, focus: Option<Focus>, status: &str) {
        self.focus = focus;
        self.control = Arc::new(AtomicU8::new(0));
        self.sleep_events.track(self.control.clone());
        self.receiving = Arc::new(AtomicBool::new(false));
        self.speech_progress = Default::default();
        self.speech_stage = Default::default();
        self.started = Instant::now();
        self.last.begin();
        self.indicator.clear();
        self.status(status);
    }
    fn simulate_completion(&mut self, text: &str, duplicate: bool) {
        if !self.local_fixture || self.remote_mode || !self.core.start_manual() {
            return;
        }
        let focus = match self.preflight_focus() {
            Ok(focus) => focus,
            Err(reason) => {
                self.cancel();
                self.show(reason.message());
                return;
            }
        };
        self.begin_attempt(focus, "Synthetic result queued");
        let generation = self.core.generation();
        self.core.stop();
        let _ = self.completed.send(Completion {
            command: None,
            cleanup: None,
            input_failed: false,
            generation,
            result: Ok(text.into()),
        });
        if duplicate {
            let _ = self.completed.send(Completion {
                command: None,
                cleanup: None,
                input_failed: false,
                generation,
                result: Ok("Late synthetic duplicate".into()),
            });
        }
    }
    fn finish(&mut self) {
        self.microphone_readiness.cancel();
        self.released = Instant::now();
        self.control.store(1, Ordering::Release);
        self.status("Finishing… · Esc to cancel");
    }
    /// Leave nothing of dictation running (D6). Loaded models are released
    /// by the caller, since they outlive any one shell.
    fn unmount(&mut self) {
        // Cancel, not stop: a dictation in progress must insert nothing.
        self.microphone_readiness.cancel();
        self.review.cancel();
        self.control.store(2, Ordering::Release);
        self.core.cancel();
        self.focus = None;
        self.indicator.disarm();
        // Disables the event tap and takes it off the run loop.
        self.tap = None;
        if let Some(monitor) = self._pill_monitor.take() {
            // The token came from `addLocalMonitorForEventsMatchingMask`.
            unsafe { NSEvent::removeMonitor(&monitor) };
        }
        self.pill.panel.orderOut(None);
    }
    fn suspend_for_sleep(&mut self) {
        self.microphone_readiness.cancel();
        self.control.store(2, Ordering::Release);
        let interrupted = self.core.cancel();
        self.review.cancel();
        self.focus = None;
        self.indicator.disarm();
        if let Some(tap) = &self.tap {
            tap._context.space.borrow_mut().suspend();
        }
        let mut tap_disabled = false;
        for event in self.input.try_iter() {
            tap_disabled |= matches!(event, Input::TapDisabled);
        }
        if tap_disabled && let Some(tap) = &self.tap {
            // Discard stale shortcuts without losing monitor recovery.
            unsafe { CGEventTapEnable(tap.port.0, true) }
        }
        while let Some(id) = self.clicks.next() {
            // Explicit app exit wins; stale dictation/menu commands do not replay.
            // Embedded there is no Quit item, and the process is the host's.
            if id == "quit" && !embed::embedded() {
                std::process::exit(0);
            }
        }
        self.smoke_started = true;
        if interrupted {
            self.show("Sleep interrupted dictation; release the shortcut and try again");
        }
    }
    fn poll_microphone_readiness(&mut self) {
        use crate::{capture::MicrophoneState as Mic, permissions::Access};
        if self.readiness_focus != focused_app_pid() {
            self.microphone_readiness.cancel();
        }
        let allowed = self.core.phase == Phase::Idle
            && self.permissions.microphone == Access::Granted
            && !self.onboarding.waiting();
        let native_available = self.microphone_startup.state() == Mic::Idle
            || (self.microphone_startup.state() == Mic::Inspecting
                && self.microphone_readiness.pending());
        // A failed capture can still be finishing cleanup. Preserve the episode,
        // but never compete with or bypass that native owner.
        if allowed && !native_available {
            return;
        }
        self.microphone_readiness.tick(
            self.launched.elapsed(),
            allowed,
            &self.microphone_startup,
            || fotw_audio::platform::macos::default_input_snapshot().ok(),
        );
        let status = self.microphone_readiness.status();
        if status != self.readiness_status {
            self.readiness_status = status;
            // Metadata completions have no recording, focus or insertion action.
            // Only an idle status may change, after cancellation/input handling.
            if self.core.phase == Phase::Idle {
                self.status(&self.ready());
            }
        }
    }
    /// Exits and reopens the enclosing app bundle; returns only on failure.
    /// Process exit is the one release Core Audio guarantees for a stuck
    /// input, and it closes the speech helper's stdin so it exits too. The
    /// relauncher waits for this process to disappear (killing it if exit
    /// hangs on a blocked native call), so two instances never share the
    /// hotkey or the microphone.
    fn relaunch(&mut self) -> Result<(), &'static str> {
        if let Some(host) = &self.host
            && !(host.may_relaunch)()
        {
            return Err(RESTART_DEFERRED);
        }
        self.relaunch_permitted()
    }
    /// Restart without asking the host: the caller already has its yes.
    /// Standalone this never returns. Embedded it returns once the host has
    /// been asked to quit; the helper reopens the app when the process ends.
    fn relaunch_permitted(&mut self) -> Result<(), &'static str> {
        let bundle = std::env::current_exe()
            .ok()
            .and_then(|exe| permissions::app_bundle(&exe))
            .ok_or("Reopen needs Murmur.app; quit and relaunch it")?;
        self.control.store(2, Ordering::Release);
        std::process::Command::new("/bin/sh")
            .args(["-c", RELAUNCH_SCRIPT])
            .arg(bundle)
            .arg(std::process::id().to_string())
            .stdin(std::process::Stdio::null())
            .spawn()
            .map_err(|_| "Cannot restart Murmur; quit and open it again")?;
        match &self.host {
            // The host's own quit path, so its library and runtime shut
            // down cleanly. The helper force-kills after about 5 s if that
            // hangs behind a blocked audio call.
            Some(host) => {
                (host.request_quit)();
                Ok(())
            }
            None => std::process::exit(0),
        }
    }
    /// Never leave dictation locked behind microphone ownership that cannot
    /// clear itself: relaunch automatically while idle (bounded), and make
    /// the pill and menu offer the restart in the meantime.
    fn heal_microphone(&mut self, microphone: crate::capture::MicrophoneState) {
        use crate::self_heal::Action;
        let busy = self.core.phase != Phase::Idle
            || self.review.pending()
            || self.install_events.is_some();
        let wall = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        // Embedded, the host is asked before a restart is announced and
        // again before it happens; a refusal spends nothing (D11).
        let host = self.host.as_ref();
        let action = self.self_heal.observe_gated(
            self.launched.elapsed(),
            microphone,
            busy,
            &mut self.restart_log,
            wall,
            &mut || host.is_none_or(|host| (host.may_relaunch)()),
        );
        let bundled = || {
            std::env::current_exe()
                .ok()
                .and_then(|exe| permissions::app_bundle(&exe))
                .is_some()
        };
        match action {
            // `cargo run` has no bundle to reopen: offer only the manual path.
            Action::Announce if !bundled() => {
                self.self_heal.give_up();
            }
            Action::Announce => {
                eprintln!("microphone ownership stuck ({microphone:?}); restarting")
            }
            Action::Relaunch => {
                if let Err(error) = self.relaunch_permitted() {
                    eprintln!("microphone self-heal: {error}");
                    self.self_heal.give_up();
                }
            }
            Action::Manual => {
                eprintln!("microphone ownership stuck ({microphone:?}); restart budget spent")
            }
            Action::Wait => {}
        }
        let stuck = self.self_heal.stuck();
        self.pill.set_clickable(stuck);
        if self.pill_clicked.replace(false)
            && stuck
            && let Err(error) = self.relaunch()
        {
            self.show(error);
        }
        self.set_restart_prominent(stuck);
    }
    /// While stuck, the restart leads the menu right under the status line.
    fn set_restart_prominent(&mut self, prominent: bool) {
        if prominent == self.restart_prominent {
            return;
        }
        let quit = self
            .menu
            .items()
            .iter()
            .position(|item| item.id() == &embed::id("quit"));
        if self.menu.remove(&self.reopen).is_err() {
            return;
        }
        let position = if prominent {
            1
        } else {
            quit.map_or(self.menu.items().len(), |at| at.saturating_sub(1))
        };
        let _ = self.menu.insert(&self.reopen, position);
        self.reopen.set_text(if prominent {
            "Restart Murmur (resets stuck microphone)"
        } else {
            "Reopen Murmur"
        });
        self.restart_prominent = prominent;
    }
    fn pump(&mut self) {
        if self.sleep_events.take() {
            self.suspend_for_sleep();
            return;
        }
        self.observe_remote_window();
        if self.core.phase == Phase::Idle
            && self.microphone_startup.state() == crate::capture::MicrophoneState::Idle
        {
            self.prewarm();
        }
        if self.cleanup_menu.refresh_if_due() {
            self.refresh_speech_menu();
        }
        self.pump_engines();
        self.drain_install_events();
        self.cleanup_menu
            .menu
            .set_enabled(self.core.phase == Phase::Idle);
        self.language_menu.refresh_if_due();
        self.vocabulary_menu.refresh_if_due();
        self.vocabulary_menu
            .menu
            .set_enabled(self.core.phase == Phase::Idle);
        if self.smoke && !self.smoke_started && self.launched.elapsed() > Duration::from_secs(2) {
            self.smoke_started = true;
            if self.core.start_manual() {
                self.start();
            }
        }
        if self.smoke
            && self.core.phase == Phase::Recording
            && self.started.elapsed() > Duration::from_secs(10)
            && self.core.stop()
        {
            self.finish();
        }
        if let Some(tap) = &self.tap {
            tap._context.busy.set(
                self.core.phase == Phase::Processing
                    || (self.core.phase == Phase::Idle
                        && self.microphone_startup.state()
                            != crate::capture::MicrophoneState::Idle),
            );
            let action = tap
                ._context
                .space
                .borrow_mut()
                .tick(tap._context.origin.elapsed().as_millis() as u64);
            if let Some(command) = action.command {
                send_command(&tap._context, command);
            }
        }

        if self
            .tap
            .as_ref()
            .is_some_and(|tap| tap._context.dropped.swap(false, Ordering::AcqRel))
        {
            self.cancel();
            self.show("Input queue overflow; dictation cancelled");
        }
        while let Ok(event) = self.input.try_recv() {
            if matches!(event, Input::Flags(false, _) | Input::HotkeyAbort) {
                self.microphone_readiness.cancel();
            }
            match event {
                Input::HotkeyDown if !self.remote_mode => {
                    let now = self.now();
                    self.indicator.arm(now)
                }
                Input::HotkeyAbort => self.indicator.disarm(),
                Input::HotkeyDown => {}
                Input::Flags(..) if self.remote_mode => {}
                Input::Flags(down, other) => match self.core.flags(down, other) {
                    Some("start") => self.start(),
                    Some("finish") => {
                        // Control+Option: the agent should answer aloud.
                        self.recording_speak = self
                            .tap
                            .as_ref()
                            .is_some_and(|tap| tap._context.control.borrow().speak());
                        self.finish()
                    }
                    Some("cancel") => {
                        self.control.store(2, Ordering::Release);
                        self.focus = None;
                        self.show("Cancelled Control shortcut")
                    }
                    _ => {}
                },
                Input::Cancel => self.cancel(),
                Input::TapDisabled => {
                    self.cancel();
                    if let Some(tap) = &self.tap {
                        unsafe { CGEventTapEnable(tap.port.0, true) }
                    }
                }
            }
        }
        while let Some(id) = self.clicks.next() {
            let id = id.as_str();
            if super::macos_cleanup::CleanupMenu::handles(id) {
                if self.core.phase != Phase::Idle {
                    self.show("Finish dictation before changing cleanup or privacy");
                    continue;
                }
                if let Some(result) = self.cleanup_menu.handle(id) {
                    self.refresh_speech_menu();
                    self.warm_local_engine();
                    match result {
                        Ok(message) => self.show(&message),
                        Err(error) => self.show(&error),
                    }
                }
                continue;
            }
            if super::macos_vocabulary::VocabularyMenu::handles(id) {
                if self.core.phase != Phase::Idle {
                    self.show("Finish dictation before editing vocabulary");
                    continue;
                }
                // A modal editor must not collect shortcuts for replay when it
                // closes. Keep ordinary editing keys available to AppKit.
                self.core.cancel();
                self.microphone_readiness.cancel();
                self.indicator.disarm();
                if let Some(tap) = &self.tap {
                    tap._context.busy.set(true);
                    tap._context.space.borrow_mut().suspend();
                }
                let result = self.vocabulary_menu.handle(id);
                if let Some(tap) = &self.tap {
                    tap._context.space.borrow_mut().suspend();
                    tap._context.busy.set(
                        self.core.phase != Phase::Idle
                            || self.microphone_startup.state()
                                != crate::capture::MicrophoneState::Idle,
                    );
                }
                let mut tap_disabled = false;
                for event in self.input.try_iter() {
                    tap_disabled |= matches!(event, Input::TapDisabled);
                }
                if tap_disabled && let Some(tap) = &self.tap {
                    // Preserve monitor recovery while discarding stale editor shortcuts.
                    unsafe { CGEventTapEnable(tap.port.0, true) }
                }
                // Commands made behind a modal must not start recording after
                // it closes; the next action must be a fresh deliberate command.
                self.clicks.discard();
                match result {
                    Ok(message) => self.show(&message),
                    Err(error) => self.show(&error),
                }
                continue;
            }
            if let Some(result) = self.language_menu.handle(id) {
                match result {
                    Ok(message) => self.show(&message),
                    Err(error) => self.show(&error),
                }
                continue;
            }
            if let Some(action) = self.transcription_menu.handle(id) {
                self.handle_transcription(action);
                continue;
            }
            match id {
                "remote_mode" => {
                    if self.local_lease.pending() || self.clipboard_lease.pending() {
                        self.show("Restore previous clipboard before changing modes");
                        continue;
                    }
                    self.cancel();
                    self.core.flags(false, false);
                    self.remote_mode = !self.remote_mode;
                    self.remote_toggle.set_text(if self.remote_mode {
                        "Remote review mode: On"
                    } else {
                        "Remote review mode: Off"
                    });
                    if self.remote_mode {
                        self.show("Choose Start dictation for remote review");
                    } else {
                        self.indicator.clear();
                        self.status(&self.ready());
                    }
                }
                "remote_profile" => {
                    use crate::remote::Profile;
                    let profile = match self.profile {
                        None | Some(Profile::LinuxTerminal) => Profile::Mac,
                        Some(Profile::Mac) => Profile::Linux,
                        Some(Profile::Linux) => Profile::LinuxTerminal,
                    };
                    self.profile = Some(profile);
                    self.remote_profile
                        .set_text(format!("Remote paste shortcut: {}", profile_name(profile)));
                }
                "remote_review" if self.core.phase == Phase::Idle && self.recording_remote => {
                    self.review_remote()
                }
                "remote_restore" if self.core.phase == Phase::Idle => {
                    self.restore_remote_clipboard()
                }
                "fixture_paste" if self.local_fixture && self.core.phase == Phase::Idle => {
                    let result = Focus::current()
                        .map_err(|_| DeliveryFailure::MissingTarget)
                        .and_then(|target| {
                            target.insert(LOCAL_FIXTURE_TEXT, &mut self.local_lease)
                        });
                    match result {
                        Ok(outcome) => self.show(outcome.message()),
                        Err(reason) => {
                            self.show(reason.recovery_message(self.local_lease.pending()))
                        }
                    }
                }
                "fixture_capture" if self.local_fixture && self.core.phase == Phase::Idle => {
                    match Focus::current() {
                        Ok(target) if target.target.secure => {
                            self.fixture_target = None;
                            self.show(DeliveryFailure::SecureTarget.message());
                        }
                        Ok(target) if !target.target.editable => {
                            self.fixture_target = None;
                            self.show(DeliveryFailure::UnsupportedTarget.message());
                        }
                        Ok(target) => {
                            self.fixture_target = Some(target);
                            self.show("Synthetic target captured");
                        }
                        Err(_) => {
                            self.fixture_target = None;
                            self.show(DeliveryFailure::MissingTarget.message());
                        }
                    }
                }
                "fixture_send" if self.local_fixture && self.core.phase == Phase::Idle => {
                    let result = self
                        .fixture_target
                        .take()
                        .ok_or(DeliveryFailure::MissingTarget)
                        .and_then(|target| {
                            target.insert(LOCAL_FIXTURE_TEXT, &mut self.local_lease)
                        });
                    match result {
                        Ok(outcome) => self.show(outcome.message()),
                        Err(reason) => {
                            self.show(reason.recovery_message(self.local_lease.pending()))
                        }
                    }
                }
                "fixture_complete" if self.local_fixture => {
                    self.simulate_completion(LOCAL_FIXTURE_TEXT, false)
                }
                "fixture_empty" if self.local_fixture => self.simulate_completion("", false),
                "fixture_duplicate" if self.local_fixture => {
                    self.simulate_completion(LOCAL_FIXTURE_TEXT, true)
                }
                "local_restore" if self.core.phase == Phase::Idle && !self.remote_mode => {
                    self.restore_local_clipboard();
                }
                "start" if self.core.start_manual() => {
                    self.start();
                }
                "stop" if self.core.stop() => {
                    self.finish();
                }
                "cancel" => self.cancel(),
                "copy" if self.recording_remote && self.core.phase == Phase::Idle => {
                    self.review_remote()
                }
                "copy" if self.core.phase == Phase::Idle => {
                    if self.last.is_empty() {
                        self.show("No current transcript to copy");
                    } else {
                        self.review_local_transcripts(&[self.last.to_string()], false);
                    }
                }
                "history_enable"
                    if self.core.phase == Phase::Idle
                        && confirm_history(
                            "Enable local transcript history?",
                            "Murmur saves up to 20 finalized transcripts for seven days, encrypted with a Keychain key. Audio stays in memory.",
                            "Enable History",
                        ) =>
                {
                    self.request_history(HistoryAction::Enable);
                }
                "history_review" if self.core.phase == Phase::Idle => {
                    self.request_history(HistoryAction::Review);
                }
                "history_disable"
                    if self.core.phase == Phase::Idle
                        && confirm_history(
                            "Turn off history and delete saved transcripts?",
                            "This removes all saved transcripts from this Mac.",
                            "Turn Off and Delete",
                        ) =>
                {
                    self.request_history(HistoryAction::Disable);
                }
                "setup" => {
                    self.cancel();
                    let snapshot = self.refresh_permissions();
                    match snapshot.missing().first() {
                        Some(&grant) => {
                            open_settings(grant);
                            self.show(&permissions::blocked_message(grant, &snapshot));
                        }
                        None => self.show("All permissions granted"),
                    }
                }
                "reopen" => {
                    // Input Monitoring grants apply only to a newly launched process.
                    if let Err(error) = self.relaunch() {
                        self.show(error);
                    }
                }
                // Embedded, the process is the host's to end.
                "quit" if !embed::embedded() => {
                    self.unmount();
                    std::process::exit(0)
                }
                _ => {}
            }
        }
        if self.core.phase == Phase::Recording && self.started.elapsed() >= Duration::from_secs(120)
        {
            self.core.stop();
            self.finish();
        }
        if self.core.phase == Phase::Processing
            && crate::core::processing_overdue(self.released.elapsed())
        {
            self.cancel();
            self.show("Transcription did not finish; no text inserted");
        }
        while let Ok(done) = self.result.try_recv() {
            if self.sleep_events.take() {
                self.suspend_for_sleep();
                return;
            }
            if self.control.load(Ordering::Acquire) == 2 {
                self.core.cancel();
                self.focus = None;
                self.indicator.disarm();
                continue;
            }
            let Some(effect) = self.core.complete(done.generation, done.result) else {
                continue;
            };
            let history_queued = match (&self.history, &effect) {
                (Some(worker), CompletionEffect::Transcript(text)) if done.command.is_none() => {
                    worker.record(done.generation, text)
                }
                _ => true,
            };
            match effect {
                CompletionEffect::Transcript(_) if done.command.is_some() => {
                    if let Some(spoken) = done.command.as_ref() {
                        self.apply_engine_command(spoken);
                    }
                }
                CompletionEffect::Transcript(text) => {
                    let text = if std::mem::take(&mut self.recording_speak) {
                        crate::agent::speak_note(&text)
                    } else {
                        text
                    };
                    let cleanup_suffix = match done.cleanup {
                        Some(crate::cleanup::Disposition::Fallback) => {
                            " · raw text; cleanup unavailable"
                        }
                        Some(crate::cleanup::Disposition::Offline) => " · Offline-all",
                        _ => "",
                    };
                    self.last.set(text.clone());
                    let snapshot = permission_snapshot(self.permissions.ad_hoc);
                    if let Err(grant) = snapshot.gate(Route::Local) {
                        let recovery = if self.recording_remote {
                            "Restore access to review for RustDesk"
                        } else {
                            "Use Copy Last Transcript"
                        };
                        self.show(&format!(
                            "{} off. {recovery}. Use Set up permissions in the Dictation menu",
                            grant.name()
                        ));
                    } else if !self.recording_remote && text.contains('\n') {
                        self.show(&self.speech_progress.stage().completion_message(
                            "Formatted text ready · choose Copy Last Transcript",
                        ));
                    } else if self.recording_remote {
                        self.show(&self.speech_progress.stage().completion_message(&format!(
                            "Transcript ready · Review for RustDesk…{cleanup_suffix}"
                        )));
                    } else {
                        let result = self
                            .focus
                            .as_ref()
                            .ok_or(DeliveryFailure::MissingTarget)
                            .and_then(|f| f.insert(&text, &mut self.local_lease));
                        match result {
                            Ok(outcome) => {
                                self.show(&self.speech_progress.stage().completion_message(
                                    &format!("{}{cleanup_suffix}", outcome.message()),
                                ))
                            }
                            Err(reason) => {
                                self.show(reason.recovery_message(self.local_lease.pending()))
                            }
                        }
                    }
                }
                CompletionEffect::Empty => self.show(crate::core::NO_SPEECH),
                CompletionEffect::Error(e) => {
                    if done.input_failed {
                        self.readiness_reason = Some(e.clone());
                        self.readiness_focus = focused_app_pid();
                        self.microphone_readiness.fault(self.launched.elapsed());
                    }
                    self.show(&e);
                }
            }
            if !history_queued {
                self.show("Transcript ready · history busy · choose Copy Last Transcript");
            }
            self.focus = None;
        }
        if self.retry_at.elapsed() > Duration::from_secs(3) {
            self.retry_at = Instant::now();
            self.check_permissions();
            self.pill.place();
        }
        self.poll_history();
        self.poll_microphone_readiness();
        let now = self.now();
        let stage = self.speech_progress.stage();
        if stage != self.speech_stage
            && matches!(self.core.phase, Phase::Recording | Phase::Processing)
        {
            self.speech_stage = stage;
            let verb = if self.core.phase == Phase::Recording {
                "Recording"
            } else {
                "Transcribing"
            };
            if matches!(stage, crate::fallback::Stage::CheckingLocal(_)) {
                self.status(&format!("{} · Esc to cancel", stage.label()));
            } else {
                self.status(&format!("{verb} · {} · Esc to cancel", stage.label()));
            }
        }
        let receiving = self.receiving.load(Ordering::Acquire);
        let microphone = self.microphone_startup.state();
        self.heal_microphone(microphone);
        let notice = self.self_heal.notice(microphone, self.core.phase);
        if let Some(message) = notice {
            if notice != self.microphone_notice {
                self.indicator.clear();
                self.pill.set_text(&indicator::shorten(message));
            }
            // Other completion/permission messages cannot hide unresolved input
            // ownership. Keep the full explanation available in the menu.
            self.status.set_text(message);
        } else if self.microphone_notice.is_some() {
            self.indicator.clear();
            if self.core.phase == Phase::Idle {
                self.status(&self.ready());
            } else if self.core.phase == Phase::Processing {
                self.status(&format!("Transcribing · {} · Esc to cancel", stage.label()));
            }
        }
        self.microphone_notice = notice;
        let mut look = self.indicator.look_with_microphone(
            now,
            self.core.phase,
            receiving,
            self.warning.is_some(),
            microphone,
        );
        // A streaming engine's partial replaces the listening bars while
        // Control is held (nolanmak/murmur-deprecated#100). Display only: it is never inserted.
        if matches!(look, Look::Listening | Look::Starting)
            && let Some(text) = self.speech_progress.live()
        {
            look =
                self.indicator
                    .look_live(now, self.core.phase, receiving, self.warning.is_some());
            if look == Look::Live {
                let label = look.activity_label().unwrap_or_default();
                let text = format!("{label} · {}", indicator::live_text(&text));
                if self.pill.look == Look::Live {
                    self.pill.set_live_text(&text);
                } else {
                    // Entering Live: the next render lays the label out.
                    self.pill.set_text(&text);
                }
            }
        }
        if look == Look::Warning
            && let Some(warning) = &self.warning
        {
            self.pill.set_text(&indicator::shorten(warning));
        }
        if (look == Look::Warning && self.pill.look != Look::Warning)
            || (self.pill.look == Look::Success && matches!(look, Look::Idle | Look::Armed))
        {
            self.status(&self.ready());
        }
        self.pill.render(look, now);
    }
}
fn profile_name(profile: crate::remote::Profile) -> &'static str {
    use crate::remote::Profile;
    match profile {
        Profile::Mac => "macOS ⌘V",
        Profile::Linux => "Linux Ctrl+V",
        Profile::LinuxTerminal => "Linux terminal Ctrl+Shift+V",
    }
}
/// This is a window observation, not proof of an active remote connection.
struct RustDeskWindow {
    element: Owned,
    token: crate::remote_review::Window,
    title: String,
}
impl RustDeskWindow {
    fn selected() -> Option<Self> {
        if !unsafe { AXIsProcessTrusted() } {
            return None;
        }
        let system = Owned(unsafe { AXUIElementCreateSystemWide() });
        let app = attribute(system.0, "AXFocusedApplication")?;
        let mut process = 0;
        unsafe { AXUIElementGetPid(app.0, &mut process) };
        if !is_rustdesk_app(process) {
            return None;
        }
        let element = attribute(app.0, "AXFocusedWindow")?;
        let title = string(attribute(element.0, "AXTitle")?.0);
        if !title.ends_with(" - Remote Desktop - RustDesk") {
            return None;
        }
        let token = crate::remote_review::Window {
            process,
            element: unsafe { CFHash(element.0) } as u64,
        };
        Some(Self {
            element,
            token,
            title,
        })
    }
    fn revalidate(&self) -> Option<crate::remote_review::Window> {
        let system = Owned(unsafe { AXUIElementCreateSystemWide() });
        let foreground = attribute(system.0, "AXFocusedApplication")?;
        let mut pid = 0;
        unsafe { AXUIElementGetPid(foreground.0, &mut pid) };
        if pid != self.token.process && pid != std::process::id() as i32 {
            return None;
        }
        let app = Owned(unsafe { AXUIElementCreateApplication(self.token.process) });
        let window = attribute(app.0, "AXFocusedWindow")?;
        let title = string(attribute(window.0, "AXTitle")?.0);
        (unsafe { CFEqual(window.0, self.element.0) } && title == self.title).then_some(self.token)
    }
}
impl Shell {
    fn copy_remote(&mut self, text: &str) {
        let mtm = MainThreadMarker::new().expect("shell main thread");
        let mut clipboard =
            super::macos_clipboard::MacClipboard::new(NSPasteboard::generalPasteboard(), mtm);
        self.remote_copy_generation = self
            .remote_copy_generation
            .checked_add(1)
            .expect("remote copy counter exhausted");
        let attempt = crate::remote::Attempt(self.remote_copy_generation);
        match self.clipboard_lease.share(&mut clipboard, attempt, text) {
            Ok(()) => self.show("Copied · paste manually in RustDesk"),
            Err(reason) => self.show_remote_copy_failure(reason),
        }
    }
    fn show_remote_copy_failure(&mut self, reason: crate::remote_clipboard::Error) {
        eprintln!("remote_copy reason={reason:?}");
        self.show(reason.message());
    }
    fn observe_remote_window(&mut self) {
        use crate::remote_review::Foreground;
        if self.last.is_empty() {
            self.selected_remote.observe(Foreground::Other);
            return;
        }
        let system = Owned(unsafe { AXUIElementCreateSystemWide() });
        let foreground = attribute(system.0, "AXFocusedApplication");
        let mut pid = 0;
        if let Some(app) = foreground {
            unsafe { AXUIElementGetPid(app.0, &mut pid) };
        }
        if pid == std::process::id() as i32 {
            self.selected_remote.observe(Foreground::ReviewUi);
        } else if let Some(window) = RustDeskWindow::selected() {
            self.selected_remote
                .observe(Foreground::Destination(window));
        } else {
            self.selected_remote.observe(Foreground::Other);
        }
    }
    fn review_remote(&mut self) {
        use crate::remote_review::Error;
        if !self.remote_mode {
            self.show("Enable Remote review mode to review this transcript");
            return;
        }
        let Some(profile) = self.profile else {
            self.show("Choose a Remote paste shortcut before reviewing");
            return;
        };
        self.observe_remote_window();
        let selected = self.selected_remote.take();
        let id = match self
            .review
            .prepare(&self.last, selected.as_ref().map(|s| s.token))
        {
            Ok(id) => id,
            Err(Error::InvalidText) => {
                self.show_remote_copy_failure(crate::remote_clipboard::Error::InvalidText);
                return;
            }
            Err(_) => {
                remote_selection_diagnostic();
                self.show(
                    "Focus the intended RustDesk remote window, then choose Review for RustDesk",
                );
                return;
            }
        };
        let selected = selected.expect("review validated selected window");
        let mtm = MainThreadMarker::new().expect("shell main thread");
        let Some(confirmed) = review_dialog(&selected.title, &self.last, profile, mtm) else {
            self.review.cancel();
            self.show("Remote copy cancelled");
            return;
        };
        let text = match self.review.confirm(id, selected.revalidate(), confirmed) {
            Ok(text) => text,
            Err(Error::ConfirmationNeeded) => {
                self.review.cancel();
                self.show("Confirm the intended session before sharing; nothing copied");
                return;
            }
            Err(_) => {
                self.show("RustDesk window changed; review again before sharing");
                return;
            }
        };
        self.copy_remote(&text);
    }
    fn restore_local_clipboard(&mut self) {
        if !self.local_lease.pending() {
            self.show("No local clipboard recovery pending");
            return;
        }
        let main = MainThreadMarker::new().expect("app runs on main thread");
        let mut board = MacLocalBoard::new(NSPasteboard::generalPasteboard(), main, || false);
        match self.local_lease.restore(&mut board) {
            Ok(()) => self.show("Previous clipboard restored"),
            Err(crate::local_clipboard::Failure::Changed) => {
                self.show("Clipboard changed; newer copy kept")
            }
            Err(_) => self.show(&format!(
                "Clipboard restore failed; retry from {} menu",
                crate::menu_name()
            )),
        }
    }
    fn request_history(&mut self, action: HistoryAction) {
        if !self
            .history
            .as_ref()
            .is_some_and(|worker| worker.send(self.core.generation(), action))
        {
            self.show("Local history unavailable · try again");
        }
    }

    fn poll_history(&mut self) {
        while let Some((generation, result)) =
            self.history.as_ref().and_then(history::Worker::receive)
        {
            if self.core.phase != Phase::Idle || generation != self.core.generation() {
                continue;
            }
            match result {
                Ok(HistoryReply::Enabled) => self.show("Local transcript history enabled"),
                Ok(HistoryReply::Disabled) => {
                    self.show("Local history off · saved transcripts deleted")
                }
                Ok(HistoryReply::Review(entries)) if entries.is_empty() => {
                    self.show("No saved transcripts")
                }
                Ok(HistoryReply::Review(entries)) => self.review_local_transcripts(&entries, true),
                Err(message) => self.show(message),
            }
        }
    }

    fn review_local_transcripts(&mut self, entries: &[String], saved: bool) {
        if self.remote_mode || self.clipboard_lease.pending_attempt().is_some() {
            self.show("Turn off remote review and restore its clipboard before copying local text");
            return;
        }
        let mtm = MainThreadMarker::new().expect("app runs on main thread");
        let mut index = 0;
        let mut retry = false;
        while let Some(text) = entries.get(index) {
            let alert = NSAlert::new(mtm);
            let title = if saved {
                format!("Saved transcript {} of {}", index + 1, entries.len())
            } else {
                "Review last transcript".into()
            };
            alert.setMessageText(&NSString::from_str(&title));
            let detail = if retry {
                crate::local_delivery::CopyFailure::WriteFailedAfterClear.message()
            } else {
                "Copy replaces your clipboard and may sync to other devices. Paste manually into the intended field."
            };
            alert.setInformativeText(&NSString::from_str(detail));
            alert.setAccessoryView(Some(&transcript_preview(text, 0.0, mtm)));
            alert.addButtonWithTitle(&NSString::from_str(if retry {
                "Retry Copy"
            } else {
                "Copy for manual paste"
            }));
            alert.addButtonWithTitle(&NSString::from_str("Close"));
            let older = index + 1 < entries.len();
            if older {
                alert.addButtonWithTitle(&NSString::from_str("Older"));
            }
            if index > 0 {
                alert.addButtonWithTitle(&NSString::from_str("Newer"));
            }
            match alert.runModal() {
                1000 => {
                    let mut board =
                        MacLocalBoard::new(NSPasteboard::generalPasteboard(), mtm, || false);
                    match crate::recovery::copy_selected(
                        &mut board,
                        self.local_lease.pending(),
                        entries,
                        Some(index),
                    ) {
                        Ok(()) => self.show("Transcript copied · paste manually"),
                        Err(crate::local_delivery::CopyFailure::WriteFailedAfterClear) => {
                            retry = true;
                            continue;
                        }
                        Err(reason) => self.show(reason.message()),
                    }
                    return;
                }
                1002 if older => {
                    index += 1;
                    retry = false;
                }
                1002 | 1003 if index > 0 => {
                    index -= 1;
                    retry = false;
                }
                _ => return,
            }
        }
    }
    fn restore_remote_clipboard(&mut self) {
        use crate::remote_clipboard::{Recovery, RestoreReason};
        let Some(attempt) = self.clipboard_lease.pending_attempt() else {
            self.show("No previous clipboard to restore");
            return;
        };
        let mtm = MainThreadMarker::new().expect("shell main thread");
        let alert = NSAlert::new(mtm);
        alert.setMessageText(&NSString::from_str("Restore previous clipboard?"));
        alert.setInformativeText(&NSString::from_str("Finish your manual paste first. This changes the local clipboard and may sync through RustDesk. A newer clipboard copy will be kept. Recovery is available only until this app quits."));
        alert.addButtonWithTitle(&NSString::from_str("Restore"));
        alert.addButtonWithTitle(&NSString::from_str("Cancel"));
        if alert.runModal() != 1000 {
            return;
        }
        let mut clipboard =
            super::macos_clipboard::MacClipboard::new(NSPasteboard::generalPasteboard(), mtm);
        match self.clipboard_lease.recover(
            &mut clipboard,
            attempt,
            Some(RestoreReason::UserRequested),
        ) {
            Ok(Recovery::Restored) => self.show("Previous clipboard restored"),
            Ok(Recovery::OwnershipLost) => self.show("Newer clipboard kept"),
            Ok(_) => self.show("No previous clipboard to restore"),
            Err(_) => self.show("Restore failed; recovery retained for retry"),
        }
    }
}
fn remote_selection_diagnostic() {
    let system = Owned(unsafe { AXUIElementCreateSystemWide() });
    let key = cfstr("AXFocusedApplication");
    let mut raw = ptr::null();
    let result = unsafe { AXUIElementCopyAttributeValue(system.0, key.0, &mut raw) };
    let app = Owned(raw);
    if result != 0 || app.0.is_null() {
        eprintln!("remote_selection focused_app_error={result}");
        return;
    }
    let mut pid = 0;
    unsafe { AXUIElementGetPid(app.0, &mut pid) };
    let rustdesk = is_rustdesk_app(pid);
    let window = attribute(app.0, "AXFocusedWindow");
    let supported_title = window
        .as_ref()
        .and_then(|w| attribute(w.0, "AXTitle"))
        .is_some_and(|title| string(title.0).ends_with(" - Remote Desktop - RustDesk"));
    eprintln!(
        "remote_selection own_app={} rustdesk={} window={} supported_title={}",
        pid == std::process::id() as i32,
        rustdesk,
        window.is_some(),
        supported_title
    );
}
fn confirm_history(title: &str, detail: &str, confirm: &str) -> bool {
    let mtm = MainThreadMarker::new().expect("app runs on main thread");
    let alert = NSAlert::new(mtm);
    alert.setMessageText(&NSString::from_str(title));
    alert.setInformativeText(&NSString::from_str(detail));
    alert.addButtonWithTitle(&NSString::from_str("Cancel"));
    alert.addButtonWithTitle(&NSString::from_str(confirm));
    alert.runModal() == 1001
}

fn transcript_preview(transcript: &str, y: f64, mtm: MainThreadMarker) -> Retained<NSScrollView> {
    let scroll = NSScrollView::initWithFrame(
        NSScrollView::alloc(mtm),
        NSRect::new(NSPoint::new(0.0, y), NSSize::new(480.0, 175.0)),
    );
    scroll.setHasVerticalScroller(true);
    let text = NSTextView::initWithFrame(
        NSTextView::alloc(mtm),
        NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(455.0, 175.0)),
    );
    text.setString(&NSString::from_str(transcript));
    text.setEditable(false);
    text.setSelectable(true);
    text.setVerticallyResizable(true);
    scroll.setDocumentView(Some(&text));
    scroll
}
fn review_dialog(
    title: &str,
    transcript: &str,
    profile: crate::remote::Profile,
    mtm: MainThreadMarker,
) -> Option<bool> {
    let alert = NSAlert::new(mtm);
    alert.setMessageText(&NSString::from_str("Review for RustDesk"));
    alert.setInformativeText(&NSString::from_str(&format!(
            "Selected window: {}\n\nCopy shares text through RustDesk clipboard sync. Disconnect other sessions first. Connection, remote focus, and receipt cannot be verified here.\n\nAfter copying, focus the intended remote field and paste using {}. No paste shortcut or Enter will be sent. The remote clipboard may change.",
            title, profile_name(profile))));
    let content = NSView::initWithFrame(
        NSView::alloc(mtm),
        NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(480.0, 220.0)),
    );
    content.addSubview(&transcript_preview(transcript, 45.0, mtm));
    // SAFETY: This checkbox has no target or action; its state is read after the modal closes.
    let confirmation = unsafe {
        NSButton::checkboxWithTitle_target_action(
            &NSString::from_str("Only my intended session is connected; its target field is safe."),
            None,
            None,
            mtm,
        )
    };
    confirmation.setFrame(NSRect::new(
        NSPoint::new(0.0, 0.0),
        NSSize::new(480.0, 40.0),
    ));
    content.addSubview(&confirmation);
    alert.setAccessoryView(Some(&content));
    alert.addButtonWithTitle(&NSString::from_str("Copy for manual paste"));
    alert.addButtonWithTitle(&NSString::from_str("Cancel"));
    (alert.runModal() == 1000).then(|| confirmation.state() == 1)
}
/// Development-only UI smoke path: synthetic text, no microphone, credentials, or clipboard access.
pub fn preview_remote_review() -> Result<(), String> {
    let mtm = MainThreadMarker::new().ok_or("AppKit requires the main thread")?;
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Regular);
    app.finishLaunching();
    let result = review_dialog(
        "Synthetic test window",
        "Café 👋 — This is a synthetic review fixture. No text will be copied or sent.",
        crate::remote::Profile::LinuxTerminal,
        mtm,
    );
    println!(
        "Review preview: {}",
        match result {
            Some(true) => "confirmed",
            Some(false) => "confirmation missing",
            None => "cancelled",
        }
    );
    Ok(())
}
/// How long a dismissed system prompt blocks the next onboarding step.
const PROMPT_WAIT: Duration = Duration::from_secs(20);
fn microphone_access() -> Access {
    let platform = fotw_audio::platform::macos::MacOsPlatform::new();
    match platform.permission(Permission::Microphone) {
        PermissionState::Granted => Access::Granted,
        PermissionState::NotDetermined => Access::Undetermined,
        _ => Access::Denied,
    }
}
fn permission_snapshot(ad_hoc: bool) -> Snapshot {
    Snapshot {
        microphone: microphone_access(),
        accessibility: unsafe { AXIsProcessTrusted() },
        input_monitoring: unsafe { CGPreflightListenEventAccess() },
        ad_hoc,
    }
}
/// Reads this process's own signature; no special access is required.
fn signed_ad_hoc() -> bool {
    let mut code = ptr::null();
    if unsafe { SecCodeCopySelf(0, &mut code) } != 0 || code.is_null() {
        return false;
    }
    let code = Owned(code);
    let mut info = ptr::null();
    // kSecCSSigningInformation
    if unsafe { SecCodeCopySigningInformation(code.0, 1 << 1, &mut info) } != 0 || info.is_null() {
        return false;
    }
    let info = Owned(info);
    let value = unsafe { CFDictionaryGetValue(info.0, kSecCodeInfoFlags) };
    let mut flags = 0u32;
    // kCFNumberSInt32Type
    !value.is_null()
        && unsafe { CFNumberGetValue(value, 3, (&raw mut flags).cast()) }
        && permissions::is_ad_hoc(flags)
}
fn perform(request: Request) {
    match request {
        Request::MicrophonePrompt => request_microphone(),
        Request::AccessibilityPrompt => prompt_accessibility(),
        Request::InputMonitoringPrompt => {
            unsafe { CGRequestListenEventAccess() };
        }
        Request::OpenSettings(grant) => open_settings(grant),
    }
}
fn open_settings(grant: Grant) {
    let _ = std::process::Command::new("open")
        .arg(grant.settings_url())
        .spawn();
}
fn prompt_accessibility() {
    let keys = [unsafe { kAXTrustedCheckOptionPrompt }];
    let values = [unsafe { kCFBooleanTrue }];
    let options = Owned(unsafe {
        CFDictionaryCreate(
            ptr::null(),
            keys.as_ptr(),
            values.as_ptr(),
            1,
            (&raw const kCFTypeDictionaryKeyCallBacks).cast(),
            (&raw const kCFTypeDictionaryValueCallBacks).cast(),
        )
    });
    unsafe { AXIsProcessTrustedWithOptions(options.0) };
}
fn request_microphone() {
    let handler = RcBlock::new(|_granted: objc2::runtime::Bool| {});
    if let Some(class) = objc2::runtime::AnyClass::get(c"AVCaptureDevice") {
        // AVFoundation owns a copied completion block. No UI is touched off-thread.
        unsafe {
            let _: () = objc2::msg_send![class,requestAccessForMediaType:&*NSString::from_str("soun"),completionHandler:&*handler];
        }
    }
}

/// What a host app gives the dictation shell it mounts in its own process.
pub struct Embed {
    /// Asked before dictation restarts the process to free a stuck
    /// microphone. False means not now.
    pub may_relaunch: Box<dyn Fn() -> bool>,
    /// Clicks on dictation's menu items, forwarded by the host: the host is
    /// the only reader of the process-wide menu events.
    pub menu_events: mpsc::Receiver<muda::MenuId>,
    /// Ask the host to quit through its normal path. Called once a restart
    /// is permitted and the relaunch helper is waiting for this process to
    /// exit, so the host's library and runtime shut down cleanly.
    pub request_quit: Box<dyn Fn()>,
}

/// The host's side of a restart.
struct Host {
    may_relaunch: Box<dyn Fn() -> bool>,
    request_quit: Box<dyn Fn()>,
}

/// A dictation shell running inside a host app. Dropping it leaves nothing of
/// dictation running. It holds main-thread objects, so it is `!Send`.
pub struct Mounted {
    shell: Rc<RefCell<Shell>>,
    timer: Retained<NSTimer>,
    submenu: muda::Submenu,
}

impl Mounted {
    /// Dictation's menu. The host shows its items in its own tray menu.
    #[must_use]
    pub fn submenu(&self) -> &muda::Submenu {
        &self.submenu
    }

    /// Whether dictation stopped itself after an internal error. The host
    /// drops a poisoned mount.
    #[must_use]
    pub fn poisoned(&self) -> bool {
        embed::poisoned()
    }
}

impl Drop for Mounted {
    fn drop(&mut self) {
        self.timer.invalidate();
        // The timer is the only other borrower and it has just stopped.
        if let Ok(mut shell) = self.shell.try_borrow_mut() {
            shell.unmount();
        }
        crate::speechd::release_shared();
    }
}

/// Run the dictation shell inside the caller's process and run loop. The
/// caller owns the activation policy, the tray icon and `NSApplication::run`;
/// this touches none of them.
///
/// # Errors
///
/// A message when the shell cannot be built.
pub fn mount(mtm: MainThreadMarker, embed: Embed) -> Result<Mounted, String> {
    embed::set_embedded(true);
    embed::clear_poison();
    // The last unmount's release may still be stopping the helper; this
    // mount's helper must not be the one it stops.
    crate::speechd::resume_shared();
    let (shell, timer) = start(mtm, Some(embed)).inspect_err(|_| {
        crate::speechd::release_shared();
    })?;
    let Root::Sub(submenu) = shell.borrow().menu.clone() else {
        unreachable!("an embedded shell builds a submenu")
    };
    Ok(Mounted {
        shell,
        timer,
        submenu,
    })
}

/// Build the shell and start its 20 ms pump: everything `run` and `mount`
/// share.
fn start(
    mtm: MainThreadMarker,
    embed: Option<Embed>,
) -> Result<(Rc<RefCell<Shell>>, Retained<NSTimer>), String> {
    let shell = Rc::new(RefCell::new(Shell::new(mtm, embed)?));
    shell.borrow_mut().check_permissions();
    shell.borrow().warm_local_engine();
    {
        let mut s = shell.borrow_mut();
        let wall = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        if s.restart_log.restarted_recently(wall) {
            s.show(crate::self_heal::RESTARTED);
        }
    }
    if shell.borrow().remote_mode {
        shell
            .borrow_mut()
            .show("Synthetic fixture · Review for RustDesk");
    }
    let weak = Rc::downgrade(&shell);
    let block = RcBlock::new(move |_: NonNull<NSTimer>| {
        // After a caught panic the shell is never ticked again (D11).
        if embed::poisoned() {
            return;
        }
        embed::contain(|| {
            if let Some(shell) = weak.upgrade()
                && let Ok(mut s) = shell.try_borrow_mut()
            {
                s.pump();
            }
        });
    });
    let timer =
        unsafe { NSTimer::scheduledTimerWithTimeInterval_repeats_block(0.02, true, &block) };
    Ok((shell, timer))
}

/// The dictation menu's container: the standalone tray's menu, or the
/// submenu an embedding host shows inside its own.
#[derive(Clone)]
enum Root {
    Bar(Menu),
    Sub(muda::Submenu),
}

impl Root {
    fn append(&self, item: &dyn muda::IsMenuItem) -> Result<(), String> {
        match self {
            Self::Bar(menu) => menu.append(item),
            Self::Sub(menu) => menu.append(item),
        }
        .map_err(|e| e.to_string())
    }
    fn insert(&self, item: &dyn muda::IsMenuItem, position: usize) -> Result<(), String> {
        match self {
            Self::Bar(menu) => menu.insert(item, position),
            Self::Sub(menu) => menu.insert(item, position),
        }
        .map_err(|e| e.to_string())
    }
    fn remove(&self, item: &dyn muda::IsMenuItem) -> Result<(), String> {
        match self {
            Self::Bar(menu) => menu.remove(item),
            Self::Sub(menu) => menu.remove(item),
        }
        .map_err(|e| e.to_string())
    }
    fn items(&self) -> Vec<muda::MenuItemKind> {
        match self {
            Self::Bar(menu) => menu.items(),
            Self::Sub(menu) => menu.items(),
        }
    }
}

/// Where the menus that edit files keep them.
struct Paths {
    profile: Result<std::path::PathBuf, String>,
    cleanup: Result<std::path::PathBuf, String>,
    policy: Result<std::path::PathBuf, String>,
}

/// The dictation menu and the items the shell updates later.
struct Items {
    root: Root,
    status: MenuItem,
    transcription_menu: super::macos_transcription::TranscriptionMenu,
    language_menu: super::macos_language::LanguageMenu,
    vocabulary_menu: super::macos_vocabulary::VocabularyMenu,
    cleanup_menu: super::macos_cleanup::CleanupMenu,
    reopen: MenuItem,
    remote_toggle: MenuItem,
    remote_profile: MenuItem,
}

impl Items {
    /// Embedded, the menu is every item in the same order except "Quit",
    /// which belongs to the host app (D7).
    fn build(embedded: bool, local_fixture: bool, paths: Paths) -> Result<Self, String> {
        let item = |name: &str, text: &str| MenuItem::with_id(embed::id(name), text, true, None);
        let root = if embedded {
            Root::Sub(muda::Submenu::with_id(embed::id("menu"), "Dictation", true))
        } else {
            Root::Bar(Menu::new())
        };
        let status = MenuItem::with_id(embed::id("status"), "Hold Control to dictate", false, None);
        let shortcut_help = MenuItem::with_id(
            embed::id("shortcut_help"),
            "Space shortcuts (Spotlight, input sources) · use Control alone or Start dictation",
            false,
            None,
        );
        let transcription_menu = super::macos_transcription::TranscriptionMenu::new()?;
        let language_menu = super::macos_language::LanguageMenu::new(paths.profile.clone())?;
        let vocabulary_menu = super::macos_vocabulary::VocabularyMenu::new(paths.profile)?;
        let cleanup_menu = super::macos_cleanup::CleanupMenu::new(paths.cleanup, paths.policy)?;
        let cancel = item("cancel", "Cancel dictation (Esc)");
        let start = item("start", "Start dictation");
        let stop = item("stop", "Stop dictation");
        let copy = item("copy", "Copy Last Transcript…");
        let history =
            muda::Submenu::with_id(embed::id("history"), "Local Transcript History", true);
        for entry in [
            item("history_review", "Review Saved Transcripts…"),
            item("history_enable", "Enable Local History…"),
            item("history_disable", "Turn Off and Delete History…"),
        ] {
            history.append(&entry).map_err(|error| error.to_string())?;
        }
        let setup = item("setup", "Set up permissions");
        let reopen = item("reopen", "Reopen Murmur");
        let quit = item("quit", "Quit Murmur");
        let remote_toggle = item("remote_mode", "Remote review mode: Off");
        let remote_review = item("remote_review", "Review for RustDesk…");
        let remote_profile = item("remote_profile", "Remote paste shortcut: Choose…");
        let restore = item("remote_restore", "Restore previous clipboard…");
        let local_restore = item("local_restore", "Restore clipboard from local paste…");
        root.append(&status)?;
        root.append(&shortcut_help)?;
        root.append(&transcription_menu.menu)?;
        root.append(&language_menu.menu)?;
        root.append(&vocabulary_menu.menu)?;
        root.append(&cleanup_menu.menu)?;
        for entry in [
            &start,
            &stop,
            &cancel,
            &copy,
            &remote_toggle,
            &remote_profile,
            &remote_review,
            &restore,
            &local_restore,
            &setup,
            &reopen,
            &quit,
        ] {
            let hosts = entry.id() == quit.id();
            if !(embedded && hosts) {
                root.append(entry)?;
            }
        }
        root.append(&history)?;
        if local_fixture {
            for (name, text) in [
                ("fixture_paste", "Insert synthetic test phrase"),
                ("fixture_capture", "Capture synthetic test target"),
                ("fixture_send", "Insert at captured synthetic target"),
                ("fixture_complete", "Simulate synthetic dictation result"),
                ("fixture_empty", "Simulate empty dictation result"),
                ("fixture_duplicate", "Simulate duplicate dictation result"),
            ] {
                root.append(&item(name, text))?;
            }
        }
        Ok(Self {
            root,
            status,
            transcription_menu,
            language_menu,
            vocabulary_menu,
            cleanup_menu,
            reopen,
            remote_toggle,
            remote_profile,
        })
    }
}

/// One line of a menu, for tests: nesting depth, id, text.
#[doc(hidden)]
pub type MenuLine = (usize, String, String);

/// The dictation menu as built for the given mode, flattened, with its
/// editable files under `dir`. Separators are left out. For tests.
#[doc(hidden)]
pub fn menu_outline(embedded: bool, dir: &std::path::Path) -> Result<Vec<MenuLine>, String> {
    fn walk(items: Vec<muda::MenuItemKind>, depth: usize, out: &mut Vec<MenuLine>) {
        for kind in items {
            let id = kind.id().0.clone();
            match kind {
                muda::MenuItemKind::MenuItem(i) => out.push((depth, id, i.text())),
                muda::MenuItemKind::Check(i) => out.push((depth, id, i.text())),
                muda::MenuItemKind::Icon(i) => out.push((depth, id, i.text())),
                muda::MenuItemKind::Submenu(menu) => {
                    out.push((depth, id, menu.text()));
                    walk(menu.items(), depth + 1, out);
                }
                muda::MenuItemKind::Predefined(_) => {}
            }
        }
    }
    let was = embed::embedded();
    embed::set_embedded(embedded);
    let items = Items::build(
        embedded,
        false,
        Paths {
            profile: Ok(dir.join("vocabulary.json")),
            cleanup: Ok(dir.join("cleanup.json")),
            policy: Ok(dir.join("network-policy.json")),
        },
    );
    embed::set_embedded(was);
    let mut out = Vec::new();
    walk(items?.root.items(), 0, &mut out);
    Ok(out)
}

/// `$0` is the app bundle, `$1` this process. Waits up to ~5 s for a clean
/// exit, then kills it (exit can hang behind a blocked Core Audio call), and
/// opens the bundle only once the old process is gone or after ~10 s.
const RELAUNCH_SCRIPT: &str = r#"i=0
while kill -0 "$1" 2>/dev/null; do
  i=$((i + 1))
  [ "$i" -eq 50 ] && kill -9 "$1" 2>/dev/null
  [ "$i" -ge 100 ] && break
  sleep 0.1
done
sleep 0.5
exec /usr/bin/open "$0""#;

/// Shown when the host refuses a restart because it is busy (D11).
const RESTART_DEFERRED: &str =
    "A meeting is being recorded or saved. Murmur will restart when it finishes.";

const INVALID_SPEECH: &str =
    "Speech settings invalid — choose an engine in the Transcription menu to repair";

/// Moving off local streaming releases its model (~1.1 GB of Neural Engine
/// memory) instead of keeping it for nothing; choosing it again reloads it.
fn release_streaming_if_left(
    before: Option<&crate::speech::Provider>,
    after: Option<&crate::speech::Provider>,
) {
    use crate::speech::Provider;
    if before == Some(&Provider::LocalStreaming) && after != Some(&Provider::LocalStreaming) {
        crate::local_streaming::Endpoint::shared()
            .service()
            .release();
    }
}

/// Whether the Transcription menu's choices are open.
fn idle_menu(phase: Phase, install: &Option<mpsc::Receiver<InstallEvent>>) -> bool {
    phase == Phase::Idle && install.is_none()
}

fn speech_label(provider: Option<&crate::speech::Provider>) -> &'static str {
    use crate::speech::Provider;
    match provider {
        Some(Provider::Deepgram) => "Transcription: Deepgram",
        Some(Provider::LocalParakeet) => "Transcription: Local Parakeet",
        Some(Provider::LocalWhisper) => "Transcription: Local Whisper",
        Some(Provider::LocalStreaming) => "Transcription: Local streaming",
        Some(Provider::DeepgramThenParakeet) => "Transcription: Deepgram → Parakeet",
        Some(Provider::DeepgramThenWhisper) => "Transcription: Deepgram → Whisper",
        None => "Transcription: invalid settings — choose an engine",
    }
}

/// What Offline-all runs instead of the saved choice.
fn offline_label(settings: Option<&crate::speech::Settings>) -> &'static str {
    // Offline-all keeps streaming, which is local already.
    if settings.is_some_and(|s| s.provider == crate::speech::Provider::LocalStreaming) {
        return "Transcription: Local streaming (Offline-all)";
    }
    match settings.map(crate::speech::Settings::effective_local_engine) {
        Some(crate::speech::LocalEngine::Whisper) => "Transcription: Local Whisper (Offline-all)",
        _ => "Transcription: Local Parakeet (Offline-all)",
    }
}

/// Render only the owned indicator views; no Shell, capture, permissions,
/// keyboard hook, clipboard or other application's window is accessed.
#[cfg(debug_assertions)]
#[doc(hidden)]
pub fn preview_microphone_cleanup(output: &std::path::Path) -> Result<(), String> {
    use crate::capture::MicrophoneState as Mic;
    use objc2_app_kit::NSBitmapImageFileType;
    use objc2_foundation::NSDictionary;
    let mtm = MainThreadMarker::new().ok_or("Preview must run on the main thread")?;
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Prohibited);
    std::fs::create_dir_all(output).map_err(|e| e.to_string())?;
    for (name, state) in [
        ("pending", Mic::Stopping),
        ("stopped", Mic::CleaningUp),
        ("unconfirmed", Mic::Unconfirmed),
        ("cleanup-failed", Mic::CleanupFailed),
    ] {
        let mut pill = Pill::new(mtm)?;
        // Window opacity does not affect caching its own content view. Keep
        // this fixture invisible to the desktop while exercising native paint.
        pill.panel.setAlphaValue(0.0);
        let message =
            indicator::microphone_notice(state, Phase::Idle).ok_or("Missing cleanup notice")?;
        pill.set_text(&indicator::shorten(message));
        for tick in 0..40 {
            pill.render(Look::Notice, tick * 20);
        }
        let view = pill.panel.contentView().ok_or("Missing preview view")?;
        view.layoutSubtreeIfNeeded();
        view.displayIfNeeded();
        let bounds = view.bounds();
        let bitmap = view
            .bitmapImageRepForCachingDisplayInRect(bounds)
            .ok_or("Cannot cache preview")?;
        view.cacheDisplayInRect_toBitmapImageRep(bounds, &bitmap);
        // Empty, correctly typed properties; no arbitrary Objective-C values.
        let data = unsafe {
            bitmap.representationUsingType_properties(
                NSBitmapImageFileType::PNG,
                &NSDictionary::new(),
            )
        }
        .ok_or("Cannot encode preview")?;
        let path = output.join(format!("{name}.png"));
        if !data.writeToFile_atomically(&NSString::from_str(&path.to_string_lossy()), true) {
            return Err("Cannot save preview".into());
        }
        pill.panel.orderOut(None);
        println!("{name}: {message}");
    }
    Ok(())
}
