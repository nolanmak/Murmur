//! X11 key translation for the shared hold policy. All native input passes through.
use crate::space_hotkey::{Command, HoldSpace, Key};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Controls(u8);

impl Controls {
    pub const NONE: Self = Self(0);
    pub const LEFT: Self = Self(1);
    pub const RIGHT: Self = Self(2);
}

#[derive(Clone, Copy)]
pub enum Event {
    Press(Controls),
    ModifiedPress(Controls),
    Release(Controls),
    Chord,
    Escape,
}

#[derive(Default)]
pub struct Shortcut {
    hold: HoldSpace,
    controls: Controls,
    recording: bool,
}

impl Shortcut {
    pub fn controls(&self) -> Controls {
        self.controls
    }

    pub fn event(&mut self, event: Event, now: u64, busy: bool) -> Option<Command> {
        let key = match event {
            Event::Press(side) | Event::ModifiedPress(side) => {
                let first = self.controls == Controls::NONE;
                self.controls.0 |= side.0;
                match (first, matches!(event, Event::ModifiedPress(_))) {
                    (false, true) => Key::Other,
                    (false, false) => return None,
                    (true, modified) if busy || modified => Key::ModifiedDown,
                    (true, _) => Key::Down,
                }
            }
            Event::Release(side) => {
                self.controls.0 &= !side.0;
                if self.controls != Controls::NONE {
                    return None;
                }
                Key::Up
            }
            Event::Chord => Key::Other,
            Event::Escape => Key::Escape,
        };
        let command = self.hold.key(key, now).command;
        match command {
            Some(Command::Finish) if std::mem::take(&mut self.recording) => Some(Command::Finish),
            Some(Command::Cancel) if self.recording => {
                self.recording = false;
                Some(Command::Cancel)
            }
            _ if matches!(event, Event::Escape) && busy => Some(Command::Cancel),
            _ => None,
        }
    }

    pub fn tick(&mut self, now: u64, busy: bool) -> Option<Command> {
        if busy && !self.recording {
            self.hold.suspend();
            return None;
        }
        let command = self.hold.tick(now).command;
        self.recording |= command == Some(Command::Start);
        command
    }

    /// On discontinuity, quarantine the physically held keys until all are up.
    pub fn reset(&mut self, physical: Controls) -> Option<Command> {
        let cancel = self.recording;
        self.disarm(physical);
        cancel.then_some(Command::Cancel)
    }

    /// The controller has already ended the shortcut's recording.
    pub fn disarm(&mut self, physical: Controls) {
        self.recording = false;
        self.controls = physical;
        self.hold = HoldSpace::default();
        if physical != Controls::NONE {
            self.hold.key(Key::ModifiedDown, 0);
        }
    }
}

#[cfg(target_os = "linux")]
#[path = "x11_record.rs"]
mod record;
#[cfg(target_os = "linux")]
pub use record::Adapter;
