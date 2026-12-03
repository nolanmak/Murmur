//! Translate listen-only macOS keyboard events into Control hold events.
use crate::space_hotkey::Key;

const FLAGS_CHANGED: u32 = 12;
const KEY_DOWN: u32 = 10;
const ESCAPE: i64 = 53;
const CONTROL: u64 = 1 << 18;
/// Shift, Option, Command and Fn make Control part of a shortcut.
const SHORTCUT: u64 = (1 << 17) | (1 << 19) | (1 << 20) | (1 << 23);

#[derive(Default)]
pub struct ControlKey {
    down: bool,
}

impl ControlKey {
    pub fn held(&self) -> bool {
        self.down
    }

    /// `busy`: Murmur is processing, so a new hold passes through.
    pub fn event(&mut self, kind: u32, code: i64, flags: u64, busy: bool) -> Option<Key> {
        // Control is represented as flagsChanged; use the flag so both left
        // and right Control work on keyboards whose keycodes differ.
        match kind {
            FLAGS_CHANGED if flags & CONTROL != 0 && !self.down => {
                self.down = true;
                Some(if flags & SHORTCUT != 0 || busy {
                    Key::ModifiedDown
                } else {
                    Key::Down
                })
            }
            FLAGS_CHANGED if flags & CONTROL == 0 && self.down => {
                self.down = false;
                Some(Key::Up)
            }
            FLAGS_CHANGED if self.down && flags & SHORTCUT != 0 => Some(Key::Other),
            KEY_DOWN if code == ESCAPE => Some(Key::Escape),
            KEY_DOWN if self.down => Some(Key::Other),
            _ => None,
        }
    }
}
