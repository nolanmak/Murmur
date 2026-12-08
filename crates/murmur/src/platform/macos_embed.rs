//! What differs when the dictation shell runs inside another app's process
//! instead of as its own app (docs/specs/MURMUR_MERGE.md D6, D7).
//!
//! Embedded, the host app owns the tray icon and is the only reader of
//! `muda`'s process-wide menu events. So every menu item dictation creates
//! carries an id starting [`PREFIX`], which the host recognises and forwards
//! down a channel, and dictation reads clicks from that channel only.

use muda::{MenuEvent, MenuId};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::Receiver;

/// What every embedded menu id starts with.
pub const PREFIX: &str = "dictation:";

/// A process is one or the other for its whole life: `mount` sets this before
/// it builds any menu, and the standalone app never does.
static EMBEDDED: AtomicBool = AtomicBool::new(false);
static ANONYMOUS: AtomicU64 = AtomicU64::new(0);

#[doc(hidden)]
pub fn set_embedded(embedded: bool) {
    EMBEDDED.store(embedded, Ordering::Release);
}

pub(crate) fn embedded() -> bool {
    EMBEDDED.load(Ordering::Acquire)
}

/// `name` as an item id in the given mode.
#[must_use]
pub fn id_in(embedded: bool, name: &str) -> String {
    if embedded {
        format!("{PREFIX}{name}")
    } else {
        name.to_owned()
    }
}

/// The id to create the item called `name` with. Handlers keep matching on
/// `name`: [`Clicks::next`] strips the prefix again.
pub(crate) fn id(name: impl AsRef<str>) -> MenuId {
    MenuId::new(id_in(embedded(), name.as_ref()))
}

/// An id for an item nothing ever matches on (a label, a submenu). `muda`
/// would otherwise number it from a counter the host's items share.
pub(crate) fn anonymous() -> MenuId {
    let n = ANONYMOUS.fetch_add(1, Ordering::Relaxed);
    id(format!("_{n}"))
}

/// Where menu clicks come from.
#[doc(hidden)]
pub enum Clicks {
    /// Standalone: `muda`'s process-wide receiver.
    Global,
    /// Embedded: what the host forwards. The global receiver is the host's
    /// and is never read.
    Forwarded(Receiver<MenuId>),
}

impl Clicks {
    /// The next click, as the name the item was created from.
    pub fn next(&self) -> Option<String> {
        match self {
            Self::Global => MenuEvent::receiver()
                .try_recv()
                .ok()
                .map(|event| event.id.0),
            Self::Forwarded(events) => loop {
                // An id without the prefix is not one of ours; the host
                // should not have sent it, and it must not reach a handler.
                match events.try_recv().ok()?.0.strip_prefix(PREFIX) {
                    Some(name) => return Some(name.to_owned()),
                    None => continue,
                }
            },
        }
    }

    /// Drop every click made so far, so none replays later.
    pub fn discard(&self) {
        while self.next().is_some() {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_embedded_ids_are_prefixed() {
        assert_eq!(id_in(false, "start"), "start");
        assert_eq!(id_in(true, "start"), "dictation:start");
        assert_eq!(
            id_in(true, "vocabulary:snippet:sig"),
            "dictation:vocabulary:snippet:sig"
        );
    }

    #[test]
    fn forwarded_clicks_arrive_as_the_name_handlers_match_on() {
        let (send, events) = std::sync::mpsc::channel();
        let clicks = Clicks::Forwarded(events);
        assert_eq!(clicks.next(), None);
        send.send(MenuId::new("dictation:start")).unwrap();
        send.send(MenuId::new("dictation:language:en")).unwrap();
        assert_eq!(clicks.next().as_deref(), Some("start"));
        assert_eq!(clicks.next().as_deref(), Some("language:en"));
        assert_eq!(clicks.next(), None);
    }

    #[test]
    fn an_id_without_the_prefix_never_reaches_a_handler() {
        let (send, events) = std::sync::mpsc::channel();
        let clicks = Clicks::Forwarded(events);
        send.send(MenuId::new("quit")).unwrap();
        send.send(MenuId::new("dictation:stop")).unwrap();
        assert_eq!(clicks.next().as_deref(), Some("stop"));
        assert_eq!(clicks.next(), None);
    }

    #[test]
    fn discarding_empties_the_channel() {
        let (send, events) = std::sync::mpsc::channel();
        let clicks = Clicks::Forwarded(events);
        for name in ["dictation:start", "dictation:stop"] {
            send.send(MenuId::new(name)).unwrap();
        }
        clicks.discard();
        assert_eq!(clicks.next(), None);
    }
}
