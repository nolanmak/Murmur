//! The daemon's [`ShareControl`] (#372): draft, dry run, send, history,
//! summary freshness, the mail-account save, and suggestions.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use fotw_store::{Db, ShareIncluded, ShareState};
use fotw_web::share::{
    Draft, DryRun, Failure, HistoryItem, MailAccount, Person, SendBody, Sent, ShareControl,
    Suggestions, SummaryCurrent,
};

use crate::calendar::{AttendeeKind, CalendarLookup, Response};
use crate::release::mail::resolve_gws;
use crate::release::settings::{self, Stored};
use crate::release::{MailConfig, MailRunner, ShareSender};
use crate::share::content;
use crate::share::send::{self, Refusal, SendResult, ShareRequest};
use crate::share::suggest::{self, PeopleLookup};

/// How long a meeting's invitee lookup is reused (D6, D19).
const INVITEE_TTL_MS: i64 = 10 * 60 * 1_000;
/// The most invitees "Add all" may add (D19).
const MAX_INVITEES: usize = 50;

/// Where the calendar comes from: the store and its lookup deadline.
pub type CalendarSource = Arc<dyn Fn() -> (Arc<dyn CalendarLookup>, Duration) + Send + Sync>;

/// A meeting's calendar link and recording window.
type CalendarLink = (Option<String>, Option<String>, i64, Option<i64>);

type InviteeCache = HashMap<String, (Vec<Person>, Option<String>, i64)>;

/// The service.
pub struct ShareService {
    db: Mutex<Db>,
    data_root: PathBuf,
    runner: Arc<dyn MailRunner>,
    people: Arc<dyn PeopleLookup>,
    calendar: CalendarSource,
    sender: Mutex<ShareSender>,
    invitees: Mutex<InviteeCache>,
    clock: Arc<dyn Fn() -> i64 + Send + Sync>,
}

impl std::fmt::Debug for ShareService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ShareService(<redacted>)")
    }
}

impl ShareService {
    /// Everything injected.
    #[must_use]
    pub fn new(
        db: Db,
        data_root: PathBuf,
        runner: Arc<dyn MailRunner>,
        people: Arc<dyn PeopleLookup>,
        calendar: CalendarSource,
        clock: Arc<dyn Fn() -> i64 + Send + Sync>,
    ) -> Self {
        Self {
            db: Mutex::new(db),
            data_root,
            runner,
            people,
            calendar,
            sender: Mutex::new(ShareSender::default()),
            invitees: Mutex::new(HashMap::new()),
            clock,
        }
    }

    fn db(&self) -> Result<std::sync::MutexGuard<'_, Db>, Failure> {
        self.db
            .lock()
            .map_err(|_| Failure::new(500, "store_unavailable"))
    }

    /// The mail account, or `mail_not_configured` (D3).
    fn mail_config(&self) -> Result<MailConfig, Failure> {
        let stored = settings::load(&*self.db()?);
        let s = stored
            .in_force()
            .ok_or_else(|| Failure::new(409, "mail_not_configured"))?;
        if s.gws_profile_dir.trim().is_empty() {
            return Err(Failure::new(409, "mail_not_configured"));
        }
        let config = MailConfig {
            profile_dir: PathBuf::from(s.gws_profile_dir.trim()),
            binary: Some(s.gws_binary.trim())
                .filter(|b| !b.is_empty())
                .map(PathBuf::from),
        };
        if resolve_gws(config.binary.as_deref()).is_none() {
            return Err(Failure::new(409, "mail_not_configured"));
        }
        Ok(config)
    }

    fn sender(&self, config: &MailConfig, fresh: bool) -> Result<String, Failure> {
        let mut cache = self
            .sender
            .lock()
            .map_err(|_| Failure::new(500, "store_unavailable"))?;
        cache
            .check(&*self.runner, config, (self.clock)(), fresh)
            .map_err(|e| Failure::new(502, e.code()))
    }

    /// The matched event's invitees (D19), cached per meeting.
    fn invitees(&self, meeting_id: &str) -> (Vec<Person>, Option<String>) {
        let now = (self.clock)();
        if let Ok(cache) = self.invitees.lock()
            && let Some((list, err, at)) = cache.get(meeting_id)
            && now - at < INVITEE_TTL_MS
        {
            return (list.clone(), err.clone());
        }
        let found = self.lookup_invitees(meeting_id);
        let (list, err) = match found {
            Ok(list) => (list, None),
            Err(code) => (Vec::new(), Some(code.to_owned())),
        };
        if let Ok(mut cache) = self.invitees.lock() {
            cache.insert(meeting_id.to_owned(), (list.clone(), err.clone(), now));
        }
        (list, err)
    }

    fn lookup_invitees(&self, meeting_id: &str) -> Result<Vec<Person>, &'static str> {
        let row: Option<CalendarLink> = {
            let db = self.db().map_err(|_| "calendar_unavailable")?;
            db.conn()
                .query_row(
                    "SELECT calendar_uid, calendar_source, started_at_ms, ended_at_ms
                       FROM meetings WHERE id = ?1",
                    [meeting_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .ok()
        };
        let Some((Some(uid), Some(source), start, end)) = row else {
            return Err("no_calendar_match");
        };
        if uid.is_empty() || source.is_empty() {
            return Err("no_calendar_match");
        }
        let (calendar, timeout) = (self.calendar)();
        let event = crate::calendar::release::lookup_confident(
            calendar,
            &source,
            &uid,
            start,
            end.unwrap_or(start),
            timeout,
        )
        .map_err(|e| match e.code() {
            "calendar_unavailable" => "calendar_unavailable",
            _ => "no_calendar_match",
        })?;
        Ok(invitees_of(&event.attendees))
    }

    fn summary(&self, meeting_id: &str) -> Result<Option<fotw_store::Summary>, Failure> {
        self.db()?
            .meetings()
            .current_summary(meeting_id)
            .map_err(|_| Failure::new(500, "store_unavailable"))
    }
}

/// D19's filter: people with an address, not the user, not declined; rooms,
/// resources and marked groups out; normalised and valid; at most 50.
#[must_use]
pub fn invitees_of(attendees: &[crate::calendar::Attendee]) -> Vec<Person> {
    let mut out: Vec<Person> = Vec::new();
    for a in attendees {
        if a.kind != AttendeeKind::Person || a.is_self || a.response == Response::Declined {
            continue;
        }
        let Some(address) = a
            .address
            .as_deref()
            .and_then(crate::calendar::release::normalize_address)
            .filter(|x| send::plain_address(x))
        else {
            continue;
        };
        if out.iter().any(|p| p.address == address) {
            continue;
        }
        out.push(Person {
            address,
            name: a.display_name.clone().filter(|n| !n.trim().is_empty()),
        });
        if out.len() == MAX_INVITEES {
            break;
        }
    }
    out
}

fn refusal(r: &Refusal) -> Failure {
    let status = if matches!(r, Refusal::NotFound) {
        404
    } else {
        400
    };
    Failure {
        status,
        error: r.code().to_owned(),
        index: match r {
            Refusal::InvalidRecipient(i) => Some(*i),
            _ => None,
        },
    }
}

fn state_name(s: ShareState) -> String {
    match s {
        ShareState::Sending => "sending",
        ShareState::Sent => "sent",
        ShareState::Failed => "failed",
        ShareState::Unknown => "unknown",
    }
    .to_owned()
}

fn request(body: &SendBody) -> ShareRequest {
    ShareRequest {
        client_token: body.client_token.clone(),
        to: body.to.clone(),
        subject: body.subject.clone(),
        body: body.body.clone(),
        include: ShareIncluded {
            summary: body.include.summary,
            transcript: body.include.transcript,
            notes: body.include.notes,
        },
        summary_id: body.summary_id.clone(),
    }
}

impl ShareControl for ShareService {
    fn draft(&self, meeting_id: &str) -> Result<Draft, Failure> {
        let (basics, transcript_available, has_notes) = {
            let mut db = self.db()?;
            let basics =
                content::basics(&mut db, meeting_id).map_err(|_| Failure::new(404, "not_found"))?;
            let transcript = content::transcript(&mut db, meeting_id)
                .ok()
                .flatten()
                .is_some();
            let notes = content::notes(&mut db, meeting_id).ok().flatten().is_some();
            (basics, transcript, notes)
        };
        let summary = self.summary(meeting_id)?;
        let config = self.mail_config()?;
        let sender = self.sender(&config, false)?;
        let (invitees, invitees_error) = self.invitees(meeting_id);
        // D6: warm Google's contact search for this composer, off the
        // request path; its answer is discarded.
        let people = Arc::clone(&self.people);
        let warm = config.clone();
        std::thread::spawn(move || {
            let _ = people.search(&warm, "");
        });
        Ok(Draft {
            sender,
            title: basics.title,
            subject: basics.subject,
            summary_id: summary.as_ref().map(|s| s.id.clone()),
            summary_body: summary
                .as_ref()
                .map(|s| content::body_from_summary(&s.body_md)),
            has_notes,
            transcript_available,
            invitees,
            invitees_error,
        })
    }

    fn dry_run(&self, meeting_id: &str, body: &SendBody) -> Result<DryRun, Failure> {
        self.db()?
            .meetings()
            .get(meeting_id)
            .map_err(|_| Failure::new(404, "not_found"))?;
        let config = self.mail_config()?;
        let sender = self.sender(&config, false)?;
        let db = self.db()?;
        let (to, new, external) = send::dry_run(&db, &body.to, &sender).map_err(|r| refusal(&r))?;
        Ok(DryRun { to, new, external })
    }

    fn send(&self, meeting_id: &str, body: &SendBody) -> Result<(Sent, bool), Failure> {
        let config = self.mail_config()?;
        let req = request(body);
        let mut db = self.db()?;
        let mut resolve = || self.sender(&config, true).map_err(|f| f.error);
        match send::send(
            &mut db,
            &*self.runner,
            &config,
            &self.data_root,
            meeting_id,
            &req,
            &mut resolve,
        ) {
            SendResult::Refused(r) => Err(refusal(&r)),
            SendResult::SenderUnavailable(code) => Err(Failure::new(502, code)),
            SendResult::Recorded {
                share_id,
                state,
                error_code,
                duplicate,
            } => Ok((
                Sent {
                    share_id,
                    state: state_name(state),
                    error_code,
                },
                duplicate,
            )),
        }
    }

    fn history(&self, meeting_id: &str) -> Result<Vec<HistoryItem>, Failure> {
        let rows = self
            .db()?
            .meeting_shares(meeting_id)
            .map_err(|_| Failure::new(500, "store_unavailable"))?;
        Ok(rows
            .into_iter()
            .map(|r| HistoryItem {
                id: r.id,
                created_ms: r.created_ms,
                state: state_name(r.state),
                subject: r.subject,
                recipients: r.recipients,
                error_code: r.error_code,
            })
            .collect())
    }

    fn summary_current(&self, meeting_id: &str) -> Result<SummaryCurrent, Failure> {
        let s = self.summary(meeting_id)?;
        Ok(SummaryCurrent {
            summary_id: s.as_ref().map(|s| s.id.clone()),
            version: s.map(|s| s.version),
        })
    }

    fn set_mail_account(&self, account: &MailAccount) -> Result<(), Failure> {
        let db = self.db()?;
        let mut current = match settings::load(&db) {
            Stored::Damaged => return Err(Failure::new(409, "settings_unreadable")),
            Stored::Missing => fotw_web::release::ReleaseSettings::default(),
            Stored::Valid(s) => s,
        };
        if current.enabled {
            return Err(Failure::new(409, "release_enabled_use_release_settings"));
        }
        current.gws_profile_dir = account.gws_profile_dir.trim().to_owned();
        current.gws_binary = account.gws_binary.trim().to_owned();
        settings::write(&db, &current, (self.clock)())
            .map_err(|_| Failure::new(500, "store_unavailable"))
    }

    fn suggest(&self, meeting_id: &str, query: &str) -> Suggestions {
        let shared = self
            .db()
            .ok()
            .and_then(|db| db.recent_share_recipients(query.trim(), 20).ok())
            .unwrap_or_default();
        let (invitees, _) = self.invitees(meeting_id);
        let google = if suggest::asks_google(query) {
            match self.mail_config() {
                Ok(config) => self.people.search(&config, query.trim()),
                Err(_) => Err("contacts_unavailable"),
            }
        } else {
            Ok(Vec::new())
        };
        suggest::suggestions(query, &shared, &invitees, google)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::calendar::Attendee;

    fn attendee(addr: Option<&str>, kind: AttendeeKind, response: Response, me: bool) -> Attendee {
        Attendee {
            address: addr.map(Into::into),
            display_name: Some("Someone".into()),
            response,
            kind,
            is_self: me,
            is_organizer: false,
        }
    }

    #[test]
    fn invitees_are_people_with_addresses_who_are_not_me_and_did_not_decline() {
        let list = invitees_of(&[
            attendee(
                Some("Ana@Ship.ai"),
                AttendeeKind::Person,
                Response::Accepted,
                false,
            ),
            attendee(
                Some("me@ship.ai"),
                AttendeeKind::Person,
                Response::Accepted,
                true,
            ),
            attendee(
                Some("no@ship.ai"),
                AttendeeKind::Person,
                Response::Declined,
                false,
            ),
            attendee(
                Some("room@ship.ai"),
                AttendeeKind::Resource,
                Response::Accepted,
                false,
            ),
            attendee(
                Some("team@ship.ai"),
                AttendeeKind::Group,
                Response::Accepted,
                false,
            ),
            attendee(None, AttendeeKind::Person, Response::Accepted, false),
            attendee(
                Some("maybe@gmail.com"),
                AttendeeKind::Person,
                Response::Tentative,
                false,
            ),
            attendee(
                Some("ana@ship.ai"),
                AttendeeKind::Person,
                Response::Accepted,
                false,
            ),
        ]);
        let got: Vec<_> = list.iter().map(|p| p.address.as_str()).collect();
        assert_eq!(got, ["ana@ship.ai", "maybe@gmail.com"]);
    }

    #[test]
    fn add_all_stops_at_fifty() {
        let many: Vec<Attendee> = (0..60)
            .map(|i| {
                attendee(
                    Some(&format!("p{i}@ship.ai")),
                    AttendeeKind::Person,
                    Response::Accepted,
                    false,
                )
            })
            .collect();
        assert_eq!(invitees_of(&many).len(), MAX_INVITEES);
    }
}
