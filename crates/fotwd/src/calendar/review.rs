//! Local calendar and speaker review for a saved capture.

use fotw_store::Db;
use fotw_web::calendar::{EventChoice, MeetingReview, ReviewAction};

use super::{CaptureReview, review_key, untitled_call};

pub(super) fn meeting_review(
    db: &mut Db,
    id: &str,
    action: Option<ReviewAction>,
) -> Result<Option<MeetingReview>, String> {
    let key = review_key(id);
    if db.meetings().get(id).is_err() {
        return Ok(None);
    }
    let decode =
        |json: &str| serde_json::from_str::<CaptureReview>(json).map_err(|e| e.to_string());
    let action = match action {
        Some(ReviewAction::Split) => {
            super::split::confirm(db, id)?;
            None
        }
        action => action,
    };
    let review = if let Some(action) = action {
        db.update_setting(&key, |db, current| {
            let Some(current) = current else {
                return Ok((None, None));
            };
            let mut review = decode(&current)?;
            let (current_title, started_at_ms): (String, i64) = db
                .conn()
                .query_row(
                    "SELECT title, started_at_ms FROM meetings WHERE id = ?1",
                    [id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .map_err(|e| e.to_string())?;
            match action {
                ReviewAction::Split => unreachable!(),
                ReviewAction::Link { event } => {
                    let target = event
                        .map(|index| {
                            review
                                .links
                                .get(index)
                                .ok_or_else(|| "Unknown event.".to_owned())
                        })
                        .transpose()?;
                    if event != review.selected {
                        let old_title = review
                            .selected
                            .and_then(|index| review.links.get(index))
                            .map_or_else(
                                || untitled_call(started_at_ms),
                                |link| link.title.clone(),
                            );
                        let title = if current_title == old_title {
                            target.map_or_else(
                                || untitled_call(started_at_ms),
                                |link| link.title.clone(),
                            )
                        } else {
                            current_title
                        };
                        db.conn()
                            .execute(
                                "UPDATE meetings SET calendar_uid = ?2, calendar_source = ?3,
                             title = ?4, updated_at = ?5, lamport = lamport + 1 WHERE id = ?1",
                                rusqlite::params![
                                    id,
                                    target.map(|link| &link.uid),
                                    target.map(|link| &link.source),
                                    title,
                                    fotw_store::now_ms()
                                ],
                            )
                            .map_err(|e| e.to_string())?;
                        crate::invitees::replace_names(
                            db,
                            id,
                            target.map_or(&[], |link| link.invitees.as_slice()),
                        )?;
                        review.selected = event;
                    }
                }
                ReviewAction::Label { speaker, name } => {
                    let transcript = db
                        .primary_transcript_id(id)
                        .map_err(|e| e.to_string())?
                        .ok_or_else(|| "Transcript unavailable.".to_owned())?;
                    let segments = crate::summarize::load_segments(db, id, &transcript)
                        .map_err(|e| e.to_string())?;
                    if !segments.iter().any(|s| {
                        s.source == fotw_stt::Source::System
                            && s.speaker.as_deref() == Some(&speaker)
                    }) {
                        return Err("Unknown speaker.".into());
                    }
                    if name.trim().is_empty() {
                        review.speaker_labels.remove(&speaker);
                    } else {
                        let name = crate::invitees::clean_name(&name)
                            .ok_or_else(|| "Enter a valid speaker name.".to_owned())?;
                        review.speaker_labels.insert(speaker, name);
                    }
                }
            }
            let json = serde_json::to_string(&review).map_err(|e| e.to_string())?;
            Ok((Some(json), Some(review)))
        })?
    } else {
        db.get_setting(&key)
            .map_err(|e| e.to_string())?
            .as_deref()
            .map(decode)
            .transpose()?
    };
    Ok(review.map(|review| MeetingReview {
        speaker_candidates: review
            .selected
            .and_then(|index| review.links.get(index))
            .map_or_else(Vec::new, |link| link.invitees.clone()),
        events: review
            .links
            .into_iter()
            .zip(review.starts_ms)
            .map(|(link, start_ms)| EventChoice {
                title: link.title,
                start_ms,
            })
            .collect(),
        selected: review.selected,
        split_ms: review.split_ms,
        split_meetings: review.split_meetings,
        suggested_title: review
            .selected
            .is_none()
            .then(|| {
                crate::summarize::stored_segments(db, id)
                    .ok()
                    .and_then(|segments| crate::engine::fallback_title(&segments))
            })
            .flatten(),
        speaker_labels: review.speaker_labels,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changing_the_link_updates_attendees_and_preserves_a_user_title() {
        let mut db = Db::open_in_memory(&fotw_store::DbKey::from_bytes([9; 32])).unwrap();
        let meeting = fotw_store::NewMeeting::new("test", "UTC").title("My notes");
        let start = meeting.started_at_ms;
        let id = db.meetings().create(meeting).unwrap();
        let review = CaptureReview {
            links: vec![
                super::super::CalendarLink {
                    title: "First event".into(),
                    uid: "first".into(),
                    source: "test".into(),
                    invitees: vec!["Rafiya".into()],
                },
                super::super::CalendarLink {
                    title: "Second event".into(),
                    uid: "second".into(),
                    source: "test".into(),
                    invitees: vec!["Kit".into()],
                },
            ],
            starts_ms: vec![start, start],
            selected: Some(0),
            ..Default::default()
        };
        db.put_setting(&review_key(&id), &serde_json::to_string(&review).unwrap())
            .unwrap();
        let changed = meeting_review(&mut db, &id, Some(ReviewAction::Link { event: Some(1) }))
            .unwrap()
            .unwrap();
        assert_eq!(changed.selected, Some(1));
        assert_eq!(changed.speaker_candidates, ["Kit"]);
        assert_eq!(crate::invitees::read(&db, &id).names, ["Kit"]);
        assert_eq!(db.meetings().get(&id).unwrap().title, "My notes");
        let linked: String = db
            .conn()
            .query_row(
                "SELECT calendar_uid FROM meetings WHERE id = ?1",
                [&id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(linked, "second");
        let cleared = meeting_review(&mut db, &id, Some(ReviewAction::Link { event: None }))
            .unwrap()
            .unwrap();
        assert!(cleared.speaker_candidates.is_empty());
        assert!(crate::invitees::read(&db, &id).names.is_empty());
    }

    #[test]
    fn confirming_a_split_creates_two_calendar_linked_meetings_once() {
        let mut db = Db::open_in_memory(&fotw_store::DbKey::from_bytes([8; 32])).unwrap();
        let mut meeting = fotw_store::NewMeeting::new("test", "UTC");
        meeting.started_at_ms = 1_800_000_000_000;
        meeting.state = "ready".into();
        let start = meeting.started_at_ms;
        let id = db.meetings().create(meeting).unwrap();
        db.meetings().finish(&id, start + 3_600_000).unwrap();
        let review = CaptureReview {
            links: ["Planning", "Review"]
                .into_iter()
                .map(|title| super::super::CalendarLink {
                    title: title.into(),
                    uid: title.into(),
                    source: "test".into(),
                    invitees: Vec::new(),
                })
                .collect(),
            starts_ms: vec![start, start + 1_800_000],
            selected: Some(0),
            split_ms: Some(start + 1_800_000),
            split_events: Some([0, 1]),
            ..Default::default()
        };
        db.put_setting(&review_key(&id), &serde_json::to_string(&review).unwrap())
            .unwrap();
        let result = meeting_review(&mut db, &id, Some(ReviewAction::Split))
            .unwrap()
            .unwrap();
        let [first, second] = result.split_meetings.unwrap();
        assert_eq!(db.meetings().get(&first).unwrap().title, "Planning");
        assert_eq!(db.meetings().get(&second).unwrap().title, "Review");
        assert_eq!(
            db.meetings().get(&second).unwrap().started_at_ms,
            start + 1_800_000
        );
        let retry = meeting_review(&mut db, &id, Some(ReviewAction::Split))
            .unwrap()
            .unwrap();
        assert_eq!(retry.split_meetings, Some([first, second]));
        assert_eq!(db.meetings().list(10, 0).unwrap().len(), 3);
    }
}
