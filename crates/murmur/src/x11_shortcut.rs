//! Translate an observed X11 Control hold into the shared hold policy.
use crate::space_hotkey::{Command, HoldSpace, Key};

#[derive(Default)]
pub struct Shortcut {
    hold: HoldSpace,
    controls: u8,
    // Remains set during processing so Escape can discard a late result.
    owns_attempt: bool,
}

impl Shortcut {
    pub fn controls(&mut self, pressed: u8, modified: bool, now: u64) -> Option<Command> {
        let previous = std::mem::replace(&mut self.controls, pressed);
        match (previous == 0, pressed == 0) {
            (true, false) => {
                let key = if modified {
                    Key::ModifiedDown
                } else {
                    Key::Down
                };
                self.hold.key(key, now);
                None
            }
            (false, true) => self
                .hold
                .key(Key::Up, now)
                .command
                .filter(|_| self.owns_attempt),
            _ => None,
        }
    }

    pub fn other(&mut self, escape: bool, now: u64) -> Option<Command> {
        let key = if escape { Key::Escape } else { Key::Other };
        let command = self.hold.key(key, now).command;
        if command == Some(Command::Cancel) && std::mem::take(&mut self.owns_attempt) {
            command
        } else {
            None
        }
    }

    pub fn sample(&mut self, physical: u8, now: u64) -> Option<Command> {
        if physical != self.controls {
            return self.invalidate(physical);
        }
        let command = self.hold.tick(now).command;
        if command == Some(Command::Start) {
            self.owns_attempt = true;
        }
        command
    }

    pub fn invalidate(&mut self, physical: u8) -> Option<Command> {
        self.hold = HoldSpace::default();
        self.controls = 0;
        self.controls(physical, true, 0);
        std::mem::take(&mut self.owns_attempt).then_some(Command::Cancel)
    }
}
