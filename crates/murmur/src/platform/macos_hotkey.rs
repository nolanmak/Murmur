//! The engine shortcut as a Carbon hot key. A hot key is taken from the
//! keyboard before any app sees it, so the chord types nothing, and it needs
//! no permission. The dictation event tap is listen-only and could do neither.
//!
//! The host app has hot keys of its own, registered through `global-hotkey` on
//! the *application* event target, whose handler consumes every hot key it is
//! given. This one is registered on the event *dispatcher* target and passes
//! on every hot key that is not its own, so the two never take each other's.
use crate::engine_hotkey::Chord;
use std::ffi::c_void;
use std::sync::mpsc;

type Ref = *mut c_void;

#[repr(C)]
struct EventType {
    class: u32,
    kind: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default, PartialEq)]
struct HotKeyId {
    signature: u32,
    id: u32,
}

#[link(name = "Carbon", kind = "framework")]
unsafe extern "C" {
    fn GetEventDispatcherTarget() -> Ref;
    fn InstallEventHandler(
        target: Ref,
        handler: extern "C" fn(Ref, Ref, *mut c_void) -> i32,
        count: usize,
        types: *const EventType,
        data: *mut c_void,
        out: *mut Ref,
    ) -> i32;
    fn RemoveEventHandler(handler: Ref) -> i32;
    fn RegisterEventHotKey(
        code: u32,
        modifiers: u32,
        id: HotKeyId,
        target: Ref,
        options: u32,
        out: *mut Ref,
    ) -> i32;
    fn UnregisterEventHotKey(key: Ref) -> i32;
    fn GetEventParameter(
        event: Ref,
        name: u32,
        kind: u32,
        actual_kind: *mut u32,
        size: usize,
        actual_size: *mut usize,
        out: *mut c_void,
    ) -> i32;
}

const KEYBOARD: u32 = u32::from_be_bytes(*b"keyb");
const HOT_KEY_PRESSED: u32 = 5;
const DIRECT_OBJECT: u32 = u32::from_be_bytes(*b"----");
const HOT_KEY_ID: u32 = u32::from_be_bytes(*b"hkid");
const NOT_HANDLED: i32 = -9874;
const ID: HotKeyId = HotKeyId {
    signature: u32::from_be_bytes(*b"mrmr"),
    id: 1,
};
const COMMAND: u32 = 1 << 8;
const SHIFT: u32 = 1 << 9;
const OPTION: u32 = 1 << 11;

/// Sends `()` for each press while it lives.
pub struct HotKey {
    handler: Ref,
    key: Ref,
    // The handler's data. Boxed so its address holds while this value moves.
    _sender: Box<mpsc::Sender<()>>,
}

extern "C" fn pressed(_next: Ref, event: Ref, data: *mut c_void) -> i32 {
    let mut id = HotKeyId::default();
    // `event` is the live event Carbon is delivering, and `id` is the size of
    // the parameter asked for.
    let read = unsafe {
        GetEventParameter(
            event,
            DIRECT_OBJECT,
            HOT_KEY_ID,
            std::ptr::null_mut(),
            size_of::<HotKeyId>(),
            std::ptr::null_mut(),
            (&raw mut id).cast(),
        )
    };
    if read != 0 || id != ID {
        return NOT_HANDLED;
    }
    // `data` is the boxed sender, which outlives the handler.
    let _ = unsafe { &*data.cast::<mpsc::Sender<()>>() }.send(());
    0
}

impl HotKey {
    /// Take `chord` from the keyboard. Fails when another app already has it.
    pub fn register(chord: &Chord, sender: mpsc::Sender<()>) -> Result<Self, String> {
        let mut hotkey = Self::handler(sender)?;
        let modifiers = [
            (chord.option, OPTION),
            (chord.shift, SHIFT),
            (chord.command, COMMAND),
        ]
        .into_iter()
        .filter_map(|(on, mask)| on.then_some(mask))
        .sum();
        let status = unsafe {
            RegisterEventHotKey(
                chord.key_code(),
                modifiers,
                ID,
                GetEventDispatcherTarget(),
                0,
                &mut hotkey.key,
            )
        };
        if status != 0 {
            hotkey.key = std::ptr::null_mut();
            return Err("The engine shortcut is already in use by another app".into());
        }
        Ok(hotkey)
    }

    fn handler(sender: mpsc::Sender<()>) -> Result<Self, String> {
        let sender = Box::new(sender);
        let mut handler = std::ptr::null_mut();
        let status = unsafe {
            InstallEventHandler(
                GetEventDispatcherTarget(),
                pressed,
                1,
                &EventType {
                    class: KEYBOARD,
                    kind: HOT_KEY_PRESSED,
                },
                (&raw const *sender).cast_mut().cast(),
                &mut handler,
            )
        };
        if status != 0 {
            return Err("The engine shortcut could not be set up".into());
        }
        Ok(Self {
            handler,
            key: std::ptr::null_mut(),
            _sender: sender,
        })
    }
}

impl Drop for HotKey {
    fn drop(&mut self) {
        unsafe {
            if !self.key.is_null() {
                UnregisterEventHotKey(self.key);
            }
            RemoveEventHandler(self.handler);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[link(name = "Carbon", kind = "framework")]
    unsafe extern "C" {
        fn CreateEvent(
            allocator: Ref,
            class: u32,
            kind: u32,
            when: f64,
            attributes: u32,
            out: *mut Ref,
        ) -> i32;
        fn SetEventParameter(
            event: Ref,
            name: u32,
            kind: u32,
            size: usize,
            data: *const c_void,
        ) -> i32;
        fn SendEventToEventTarget(event: Ref, target: Ref) -> i32;
        fn ReleaseEvent(event: Ref);
    }

    /// Deliver a synthetic hot-key event in this process. No key is taken
    /// from the keyboard and nothing is posted to the system.
    fn deliver(id: HotKeyId) -> i32 {
        unsafe {
            let mut event = std::ptr::null_mut();
            assert_eq!(
                CreateEvent(
                    std::ptr::null_mut(),
                    KEYBOARD,
                    HOT_KEY_PRESSED,
                    0.0,
                    0,
                    &mut event
                ),
                0
            );
            assert_eq!(
                SetEventParameter(
                    event,
                    DIRECT_OBJECT,
                    HOT_KEY_ID,
                    size_of::<HotKeyId>(),
                    (&raw const id).cast()
                ),
                0
            );
            let status = SendEventToEventTarget(event, GetEventDispatcherTarget());
            ReleaseEvent(event);
            status
        }
    }

    #[test]
    fn only_its_own_hot_key_is_taken_and_only_while_it_lives() {
        let (sender, presses) = mpsc::channel();
        let hotkey = HotKey::handler(sender).unwrap();
        assert_eq!(deliver(ID), 0);
        assert_eq!(presses.try_recv(), Ok(()));
        // The host's own hot keys go on to the host.
        let host = HotKeyId {
            signature: u32::from_be_bytes(*b"htrs"),
            id: 1,
        };
        assert_eq!(deliver(host), NOT_HANDLED);
        assert!(presses.try_recv().is_err());
        drop(hotkey);
        assert_ne!(deliver(ID), 0);
        assert!(presses.try_recv().is_err());
    }
}
