//! What a Share email carries (#372 D4): the default subject, the body built
//! from the current summary, and the two optional attachments.
//!
//! Pure apart from reading the library. Rendering reuses Release's renderer
//! (D16) so a transcript attachment looks the same whichever feature sent it.

use fotw_store::Db;

use crate::release::render;
use crate::release::worker::transcript_input;

/// The largest body a Share may send, in bytes (D4).
pub const MAX_BODY_BYTES: usize = 256 * 1024;
/// The most attachment bytes one Share may carry (D4).
pub const MAX_ATTACHMENT_BYTES: usize = 20 * 1024 * 1024;

/// The meeting's facts a composer needs before anyone types.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Basics {
    /// The meeting's title, or `Meeting`.
    pub title: String,
    /// `Notes: <title> (<YYYY-MM-DD>)`.
    pub subject: String,
    /// `<YYYY-MM-DD>-<slug>`, the stem both attachment names share.
    pub stem: String,
}

/// One file to attach.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attachment {
    /// The file name the recipient sees.
    pub name: String,
    /// The UTF-8 text.
    pub text: String,
}

/// Title, default subject and attachment stem for a meeting.
///
/// # Errors
///
/// `meeting_unreadable`.
pub fn basics(db: &mut Db, meeting_id: &str) -> Result<Basics, &'static str> {
    let m = db
        .meetings()
        .get(meeting_id)
        .map_err(|_| "meeting_unreadable")?;
    let title = if m.title.trim().is_empty() {
        "Meeting".to_owned()
    } else {
        m.title
    };
    let date = render::zoned(m.started_at_ms, &m.tz)
        .strftime("%Y-%m-%d")
        .to_string();
    Ok(Basics {
        subject: render::subject(&title, &date),
        stem: format!("{date}-{}", render::slug(&title)),
        title,
    })
}

/// Clean a typed subject: control characters become spaces, at most 150
/// characters, trimmed.
#[must_use]
pub fn clean_subject(subject: &str) -> String {
    let line: String = subject
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, '\u{2028}' | '\u{2029}') {
                ' '
            } else {
                c
            }
        })
        .take(150)
        .collect();
    line.trim().to_owned()
}

/// The body a summary fills in: Markdown kept, inline `[#N]` citations
/// removed (they point at transcript segments the recipient can't resolve).
#[must_use]
pub fn body_from_summary(summary_md: &str) -> String {
    let mut out = String::with_capacity(summary_md.len());
    let mut rest = summary_md;
    while let Some(at) = rest.find("[#") {
        let tail = &rest[at + 2..];
        let digits = tail.bytes().take_while(u8::is_ascii_digit).count();
        if digits > 0 && tail[digits..].starts_with(']') {
            // Drop one space before the citation, so "done [#3]." reads
            // "done." rather than "done .".
            let kept = &rest[..at];
            out.push_str(kept.strip_suffix(' ').unwrap_or(kept));
            rest = &tail[digits + 1..];
        } else {
            out.push_str(&rest[..at + 2]);
            rest = tail;
        }
    }
    out.push_str(rest);
    out
}

/// The whole primary transcript as an attachment, or `None` when the meeting
/// has no segments.
///
/// # Errors
///
/// `meeting_unreadable` or `transcript_unreadable` for a store failure.
pub fn transcript(db: &mut Db, meeting_id: &str) -> Result<Option<Attachment>, &'static str> {
    let title = basics(db, meeting_id)?.title;
    let input = match transcript_input(db, meeting_id, &title) {
        Ok(input) => input,
        // No transcript at all is "nothing to attach", not a failure.
        Err("transcript_unreadable") if !has_transcript(db, meeting_id) => return Ok(None),
        Err(e) => return Err(e),
    };
    if input.segments.is_empty() {
        return Ok(None);
    }
    let (name, text) = render::full_transcript(&input);
    Ok(Some(Attachment { name, text }))
}

fn has_transcript(db: &mut Db, meeting_id: &str) -> bool {
    crate::persist::primary_transcript_id(db, meeting_id).is_some()
}

/// The meeting's note as an attachment, or `None` when there is no note
/// worth sending (revision 0, or only whitespace). The body goes verbatim.
///
/// # Errors
///
/// `notes_unreadable` for a store failure.
pub fn notes(db: &mut Db, meeting_id: &str) -> Result<Option<Attachment>, &'static str> {
    let stem = basics(db, meeting_id)?.stem;
    let note = db
        .note_document(meeting_id)
        .map_err(|_| "notes_unreadable")?;
    if note.revision == 0 || note.body_md.trim().is_empty() {
        return Ok(None);
    }
    Ok(Some(Attachment {
        name: format!("{stem}-notes.md"),
        text: note.body_md,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use fotw_store::{DbKey, NewMeeting, NewSegment};

    fn library(title: &str, segments: &[&str]) -> (Db, String) {
        let mut db = Db::open_in_memory(&DbKey::from_bytes([5; 32])).unwrap();
        let id = db
            .meetings()
            .create(
                NewMeeting::new("dev", "America/Los_Angeles")
                    .title(title)
                    .started_at_ms(1_795_633_181_712),
            )
            .unwrap();
        if !segments.is_empty() {
            let tid = db
                .meetings()
                .create_transcript(&id, "deepgram", "nova-3", true)
                .unwrap();
            let segs: Vec<NewSegment> = segments
                .iter()
                .enumerate()
                .map(|(i, t)| {
                    let at = i64::try_from(i).unwrap() * 2_000;
                    NewSegment::new(i64::try_from(i).unwrap(), at, at + 1_500, *t)
                })
                .collect();
            db.meetings().append_segments(&tid, &segs).unwrap();
        }
        (db, id)
    }

    #[test]
    fn the_default_subject_names_the_meeting_and_its_local_date() {
        let (mut db, id) = library("Roadmap sync", &[]);
        let b = basics(&mut db, &id).unwrap();
        assert_eq!(b.title, "Roadmap sync");
        assert_eq!(b.subject, "Notes: Roadmap sync (2026-11-25)");
        assert_eq!(b.stem, "2026-11-25-roadmap-sync");
    }

    #[test]
    fn an_untitled_meeting_is_called_meeting() {
        let (mut db, id) = library("   ", &[]);
        let b = basics(&mut db, &id).unwrap();
        assert_eq!(b.title, "Meeting");
        assert_eq!(b.stem, "2026-11-25-meeting");
    }

    #[test]
    fn a_typed_subject_is_one_line_and_capped() {
        assert_eq!(clean_subject("  a\nb\tc  "), "a b c");
        assert_eq!(clean_subject(&"x".repeat(400)).chars().count(), 150);
    }

    #[test]
    fn citations_are_stripped_and_markdown_kept() {
        let md = "## Summary\n\n- Ship it [#3].\n- Owner: Ana [#12]\n\nSee [#x] and [#] as text.";
        assert_eq!(
            body_from_summary(md),
            "## Summary\n\n- Ship it.\n- Owner: Ana\n\nSee [#x] and [#] as text."
        );
    }

    #[test]
    fn the_transcript_attachment_is_every_segment_with_no_omission_markers() {
        let (mut db, id) = library("Roadmap sync", &["Hello there.", "Let's ship.", "Agreed."]);
        let a = transcript(&mut db, &id).unwrap().unwrap();
        assert_eq!(a.name, "2026-11-25-roadmap-sync.md");
        assert!(a.text.starts_with("# Notes: Roadmap sync\n"));
        for line in ["Hello there.", "Let's ship.", "Agreed."] {
            assert!(a.text.contains(line), "{line} missing");
        }
        assert!(!a.text.contains("omitted"), "{}", a.text);
    }

    #[test]
    fn the_transcript_matches_releases_renderer_for_the_same_segments() {
        let (mut db, id) = library("Roadmap sync", &["One.", "Two."]);
        let input = transcript_input(&mut db, &id, "Roadmap sync").unwrap();
        let (name, text) = render::full_transcript(&input);
        let a = transcript(&mut db, &id).unwrap().unwrap();
        assert_eq!((a.name, a.text), (name, text));
    }

    #[test]
    fn no_segments_means_no_transcript_attachment() {
        let (mut db, id) = library("Empty", &[]);
        assert_eq!(transcript(&mut db, &id).unwrap(), None);
    }

    #[test]
    fn notes_attach_only_when_there_is_something_written() {
        let (mut db, id) = library("Roadmap sync", &[]);
        assert_eq!(notes(&mut db, &id).unwrap(), None, "revision 0");
        db.save_note_document(&id, 0, "   \n", &[]).unwrap();
        assert_eq!(notes(&mut db, &id).unwrap(), None, "whitespace only");
        db.save_note_document(&id, 1, "- follow up with Ana", &[])
            .unwrap();
        let n = notes(&mut db, &id).unwrap().unwrap();
        assert_eq!(n.name, "2026-11-25-roadmap-sync-notes.md");
        assert_eq!(n.text, "- follow up with Ana");
    }
}
