//! macOS clipboard adapter. Tests use a uniquely named pasteboard, never general.
use crate::remote_clipboard::*;
use objc2::{MainThreadMarker, rc::Retained};
use objc2_app_kit::NSPasteboard;
use objc2_foundation::{NSArray, NSData, NSString};

const MAX_FORMATS: usize = 32;
const MAX_BYTES: usize = 16 * 1024 * 1024;

pub struct MacClipboard {
    board: Retained<NSPasteboard>,
    _main_thread: MainThreadMarker,
}
impl MacClipboard {
    pub fn new(board: Retained<NSPasteboard>, main_thread: MainThreadMarker) -> Self {
        Self {
            board,
            _main_thread: main_thread,
        }
    }
    fn revision(&self) -> Revision {
        Revision(self.board.changeCount() as u64)
    }
    fn read_formats(&self) -> Result<Vec<Format>, Error> {
        let items = self.board.pasteboardItems();
        if items.as_ref().is_some_and(|items| items.len() > 1) {
            return Err(Error::MultipleItems);
        }
        let Some(item) = items.as_ref().and_then(|items| items.iter().next()) else {
            // Only treat a missing item list as empty when the board confirms it.
            return if self.board.types().is_some_and(|types| types.is_empty()) {
                Ok(Vec::new())
            } else {
                Err(Error::Unavailable)
            };
        };
        let kinds = item.types();
        if kinds.is_empty() || kinds.len() > MAX_FORMATS {
            return Err(Error::Unsupported);
        }
        let names: Vec<_> = kinds.iter().map(|kind| kind.to_string()).collect();
        if names.iter().any(|name| !supported(name)) {
            return Err(Error::Unsupported);
        }
        let mut formats = Vec::new();
        let mut total = 0usize;
        for (kind, name) in kinds.iter().zip(names) {
            let data = item.dataForType(&kind).ok_or(Error::Unavailable)?;
            total = total.saturating_add(data.len());
            if total > MAX_BYTES {
                return Err(Error::Unsupported);
            }
            formats.push(Format {
                name,
                bytes: data.to_vec(),
            });
        }
        Ok(formats)
    }
    fn write(&self, expected: Revision, formats: &[Format]) -> Result<Revision, WriteFailure> {
        // Materialize Rust/Foundation values before the last ownership check.
        let kinds: Vec<_> = formats
            .iter()
            .map(|f| NSString::from_str(&f.name))
            .collect();
        let values: Vec<_> = formats
            .iter()
            .map(|f| NSData::with_bytes(&f.bytes))
            .collect();
        let kinds_array = NSArray::from_retained_slice(&kinds);
        if self.revision() != expected {
            return Err(WriteFailure::OwnershipLost);
        }
        // The native API has no atomic compare-and-swap operation. See remote-design.md.
        // SAFETY: No lazy owner is installed; every declared format is written below.
        let owned = Revision(unsafe { self.board.declareTypes_owner(&kinds_array, None) } as u64);
        for (kind, value) in kinds.iter().zip(values.iter()) {
            if self.revision() != owned {
                return Err(WriteFailure::OwnershipLost);
            }
            if !self.board.setData_forType(Some(value), kind) {
                return if self.revision() == owned {
                    Err(WriteFailure::Owned(owned))
                } else {
                    Err(WriteFailure::OwnershipLost)
                };
            }
        }
        if self.revision() != owned {
            return Err(WriteFailure::OwnershipLost);
        }
        Ok(owned)
    }
}
impl Clipboard for MacClipboard {
    fn snapshot(&mut self) -> Result<Snapshot, Error> {
        let revision = self.revision();
        let formats = self.read_formats();
        if self.revision() != revision {
            return Err(Error::Changed);
        }
        Ok(Snapshot {
            revision,
            formats: formats?,
        })
    }
    fn replace(&mut self, expected: Revision, text: &str) -> Result<Revision, WriteFailure> {
        if text.len() > MAX_BYTES || !crate::remote::valid_text(text) {
            return Err(WriteFailure::Unchanged(Error::InvalidText));
        }
        self.write(
            expected,
            &[Format {
                name: "public.utf8-plain-text".into(),
                bytes: text.as_bytes().to_vec(),
            }],
        )
    }
    fn restore(
        &mut self,
        expected: Revision,
        formats: &[Format],
    ) -> Result<Revision, WriteFailure> {
        if formats.len() > MAX_FORMATS
            || formats.iter().any(|f| !supported(&f.name))
            || formats
                .iter()
                .fold(0usize, |total, f| total.saturating_add(f.bytes.len()))
                > MAX_BYTES
        {
            return Err(WriteFailure::Unchanged(Error::Unsupported));
        }
        self.write(expected, formats)
    }
}
fn supported(kind: &str) -> bool {
    if kind.is_empty() || kind.len() > 256 {
        return false;
    }
    // Reject promise markers without interpreting unrelated custom identifiers.
    !kind
        .to_ascii_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|part| {
            matches!(
                part,
                "promise"
                    | "promises"
                    | "promised"
                    | "filepromise"
                    | "filespromise"
                    | "nsfilespromisepboardtype"
            )
        })
}

#[cfg(test)]
mod tests {
    use super::supported;

    #[test]
    fn opaque_metadata_names_are_allowed_and_promise_markers_are_rejected() {
        assert!(supported("com.example.promisekeeper.metadata"));
        for name in [
            "com.example.filepromise",
            "com.apple.pasteboard.promised-file-url",
            "com.apple.pasteboard.promised-file-content-type",
            "NSFilesPromisePboardType",
        ] {
            assert!(!supported(name));
        }
    }
}
