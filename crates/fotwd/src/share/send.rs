//! Validating and sending one Share (#372 D5, D7, D9).
//!
//! The order is the at-most-once argument: validate everything and resolve
//! the sender **before** any row exists; then record `sending`; then write
//! attachments; then call `gws` once through [`crate::release::send_share`];
//! then record the result in one conditional transaction.

use std::path::Path;
#[cfg(unix)]
use std::path::PathBuf;

use fotw_store::{Db, ShareIncluded, ShareOutcome, ShareState};
#[cfg(unix)]
use fotw_store::{NewShare, ShareBegin, ShareRow};

#[cfg(unix)]
use crate::release::MailMessage;
use crate::release::{MailConfig, MailError, MailRunner};
#[cfg(unix)]
use crate::share::content::{self, Attachment, MAX_ATTACHMENT_BYTES, MAX_BODY_BYTES};

/// The directory under the data root that holds attachment temp files.
pub const TEMP_DIR: &str = "share-tmp";
/// The most recipients one Share may have (D5).
pub const MAX_RECIPIENTS: usize = 50;

/// A request to send, as the route received it.
#[derive(Debug, Clone)]
pub struct ShareRequest {
    /// The composer's one-per-opening token (UUIDv4).
    pub client_token: String,
    /// Addresses as typed; validated here.
    pub to: Vec<String>,
    /// The subject as typed.
    pub subject: String,
    /// The body as typed. This is what goes out.
    pub body: String,
    /// Toggles.
    pub include: ShareIncluded,
    /// The summary version the composer loaded.
    pub summary_id: Option<String>,
}

/// Why a request was refused before anything was recorded. Codes only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// The token is missing or not UUID-shaped.
    BadToken,
    /// Recipient `index` is not a plain address.
    InvalidRecipient(usize),
    /// More than [`MAX_RECIPIENTS`] after de-duplication.
    TooManyRecipients,
    /// Nobody to send to.
    NoRecipients,
    /// The body is over [`MAX_BODY_BYTES`].
    BodyTooLarge,
    /// The attachments are over [`MAX_ATTACHMENT_BYTES`].
    AttachmentsTooLarge,
    /// A requested attachment doesn't exist for this meeting.
    AttachmentUnavailable,
    /// The subject is empty after cleaning.
    EmptySubject,
    /// No such meeting.
    NotFound,
    /// The token was already used by another meeting.
    TokenReused,
}

impl Refusal {
    /// The stable code.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::BadToken => "bad_token",
            Self::InvalidRecipient(_) => "invalid_recipient",
            Self::TooManyRecipients => "too_many_recipients",
            Self::NoRecipients => "no_recipients",
            Self::BodyTooLarge => "body_too_large",
            Self::AttachmentsTooLarge => "attachments_too_large",
            Self::AttachmentUnavailable => "attachment_unavailable",
            Self::EmptySubject => "empty_subject",
            Self::NotFound => "not_found",
            Self::TokenReused => "token_reused",
        }
    }
}

/// True for a plain `local@domain` address, already lowercased (D5).
#[must_use]
pub fn plain_address(a: &str) -> bool {
    let Some((local, domain)) = a.split_once('@') else {
        return false;
    };
    let local_ok = !local.is_empty()
        && local.len() <= 64
        && local.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || b"._%+-!#$&'*/=?^{|}~".contains(&b)
        });
    let labels: Vec<&str> = domain.split('.').collect();
    let domain_ok = labels.len() >= 2
        && domain.len() <= 253
        && labels.iter().all(|l| {
            !l.is_empty()
                && !l.starts_with('-')
                && !l.ends_with('-')
                && l.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        });
    local_ok && domain_ok
}

/// Lowercase, trim, validate and de-duplicate, keeping first-seen order.
///
/// # Errors
///
/// The first [`Refusal`] that applies.
pub fn clean_recipients(to: &[String]) -> Result<Vec<String>, Refusal> {
    let mut out: Vec<String> = Vec::new();
    for (i, raw) in to.iter().enumerate() {
        let a = raw.trim().to_lowercase();
        if !plain_address(&a) {
            return Err(Refusal::InvalidRecipient(i));
        }
        if !out.contains(&a) {
            out.push(a);
        }
    }
    if out.is_empty() {
        return Err(Refusal::NoRecipients);
    }
    if out.len() > MAX_RECIPIENTS {
        return Err(Refusal::TooManyRecipients);
    }
    Ok(out)
}

#[cfg(unix)]
fn uuid_shaped(t: &str) -> bool {
    let b = t.as_bytes();
    b.len() == 36
        && b.iter().enumerate().all(|(i, &c)| match i {
            8 | 13 | 18 | 23 => c == b'-',
            _ => c.is_ascii_hexdigit(),
        })
}

/// The domain of an address: everything after the last `@`.
#[must_use]
pub fn domain_of(a: &str) -> &str {
    a.rsplit_once('@').map_or("", |(_, d)| d)
}

/// The cleaned recipients, then the indices that are new and external.
pub type Checked = (Vec<String>, Vec<usize>, Vec<usize>);

/// D7's dry run: which cleaned recipients are new (never shared with) and
/// which are outside the sender's domain, by index into the cleaned list.
///
/// # Errors
///
/// A [`Refusal`] for bad recipients, or `NotFound` for a store failure.
pub fn dry_run(db: &Db, to: &[String], sender: &str) -> Result<Checked, Refusal> {
    let cleaned = clean_recipients(to)?;
    let known = db.shared_before(&cleaned).map_err(|_| Refusal::NotFound)?;
    let sender_domain = domain_of(sender).to_lowercase();
    let mut new = Vec::new();
    let mut external = Vec::new();
    for (i, a) in cleaned.iter().enumerate() {
        if !known.contains(a) {
            new.push(i);
        }
        if domain_of(a) != sender_domain {
            external.push(i);
        }
    }
    Ok((cleaned, new, external))
}

/// Everything a validated send needs, assembled before any row exists.
#[cfg(unix)]
#[derive(Debug)]
struct Prepared {
    recipients: Vec<String>,
    subject: String,
    attachments: Vec<Attachment>,
    included: ShareIncluded,
}

#[cfg(unix)]
fn prepare(db: &mut Db, meeting_id: &str, req: &ShareRequest) -> Result<Prepared, Refusal> {
    if !uuid_shaped(&req.client_token) {
        return Err(Refusal::BadToken);
    }
    db.meetings()
        .get(meeting_id)
        .map_err(|_| Refusal::NotFound)?;
    let recipients = clean_recipients(&req.to)?;
    let subject = content::clean_subject(&req.subject);
    if subject.is_empty() {
        return Err(Refusal::EmptySubject);
    }
    if req.body.len() > MAX_BODY_BYTES {
        return Err(Refusal::BodyTooLarge);
    }
    let mut attachments = Vec::new();
    if req.include.transcript {
        let t = content::transcript(db, meeting_id)
            .map_err(|_| Refusal::AttachmentUnavailable)?
            .ok_or(Refusal::AttachmentUnavailable)?;
        attachments.push(t);
    }
    if req.include.notes {
        let n = content::notes(db, meeting_id)
            .map_err(|_| Refusal::AttachmentUnavailable)?
            .ok_or(Refusal::AttachmentUnavailable)?;
        attachments.push(n);
    }
    if attachments.iter().map(|a| a.text.len()).sum::<usize>() > MAX_ATTACHMENT_BYTES {
        return Err(Refusal::AttachmentsTooLarge);
    }
    Ok(Prepared {
        recipients,
        subject,
        included: req.include,
        attachments,
    })
}

/// What a send produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SendResult {
    /// Refused before anything was recorded.
    Refused(Refusal),
    /// The sender check failed before anything was recorded.
    SenderUnavailable(String),
    /// A row exists: this one, or the earlier row a repeated token found.
    Recorded {
        /// The share id.
        share_id: String,
        /// Where it stands.
        state: ShareState,
        /// Why it failed or is unknown.
        error_code: Option<String>,
        /// True when the token had been used already (HTTP 409).
        duplicate: bool,
    },
}

#[cfg(unix)]
fn recorded(row: &ShareRow, duplicate: bool) -> SendResult {
    SendResult::Recorded {
        share_id: row.id.clone(),
        state: row.state,
        error_code: row.error_code.clone(),
        duplicate,
    }
}

/// Map a transport result to a stored outcome (D9): only a spawn failure or
/// a 4xx refusal is certainly unsent; a timeout or anything else may have
/// gone out.
#[must_use]
pub fn outcome_of(result: &Result<Option<String>, MailError>) -> ShareOutcome {
    match result {
        Ok(message_id) => ShareOutcome::Sent {
            message_id: message_id.clone(),
        },
        Err(e @ (MailError::SpawnFailed | MailError::Refused { .. })) => {
            ShareOutcome::Failed { code: e.code() }
        }
        Err(e) => ShareOutcome::Unknown { code: e.code() },
    }
}

/// Send one Share. `sender` resolves the From address and is called only
/// after every check passed (it runs `gws`), so a refused request costs
/// nothing.
#[cfg(unix)]
pub fn send(
    db: &mut Db,
    runner: &dyn MailRunner,
    config: &MailConfig,
    data_root: &Path,
    meeting_id: &str,
    req: &ShareRequest,
    sender: &mut dyn FnMut() -> Result<String, String>,
) -> SendResult {
    // A restart of the process waits for this (quiescence, #448).
    let _running = crate::quiescence::running(crate::quiescence::Job::ShareSend);
    // A repeated token answers with its row before anything else, so a
    // double click never re-validates, re-checks the sender or re-sends.
    if let Ok(Some(row)) = db.share_by_token(&req.client_token) {
        return if row.meeting_id == meeting_id {
            recorded(&row, true)
        } else {
            SendResult::Refused(Refusal::TokenReused)
        };
    }
    let prepared = match prepare(db, meeting_id, req) {
        Ok(p) => p,
        Err(r) => return SendResult::Refused(r),
    };
    let from = match sender() {
        Ok(s) => s,
        Err(code) => return SendResult::SenderUnavailable(code),
    };
    let share_id = match db.begin_share(&NewShare {
        meeting_id,
        client_token: &req.client_token,
        recipients: &prepared.recipients,
        subject: &prepared.subject,
        included: prepared.included,
        summary_id: req.summary_id.as_deref(),
    }) {
        Ok(ShareBegin::Started(id)) => id,
        Ok(ShareBegin::Duplicate(row)) => return recorded(&row, true),
        Err(_) => return SendResult::Refused(Refusal::TokenReused),
    };

    let dir = data_root.join(TEMP_DIR).join(&share_id);
    let paths = match write_attachments(&dir, &prepared.attachments) {
        Ok(p) => p,
        Err(()) => {
            let _ = std::fs::remove_dir_all(&dir);
            let outcome = ShareOutcome::Failed {
                code: "attachment_write_failed".into(),
            };
            let _ = db.finish_share(&share_id, &outcome);
            return finished(&share_id, &outcome);
        }
    };
    let refs: Vec<&Path> = paths.iter().map(PathBuf::as_path).collect();
    let message = MailMessage {
        from: &from,
        to: &prepared.recipients,
        subject: &prepared.subject,
        body: &req.body,
        attachments: &refs,
    };
    let result = crate::release::send_share(runner, config, &message);
    let _ = std::fs::remove_dir_all(&dir);
    let outcome = outcome_of(&result);
    if db.finish_share(&share_id, &outcome).is_err() {
        crate::journal::record(&format!("share    : {share_id} state write failed"));
    }
    crate::journal::record(&format!(
        "share    : meeting {meeting_id} share {share_id} {}",
        match &outcome {
            ShareOutcome::Sent { .. } => "sent".to_owned(),
            ShareOutcome::Failed { code } => format!("failed {code}"),
            ShareOutcome::Unknown { code } => format!("unknown {code}"),
        }
    ));
    finished(&share_id, &outcome)
}

/// Refuse Share on Windows before resolving the sender or writing attachments.
#[cfg(windows)]
pub fn send(
    _: &mut Db,
    _: &dyn MailRunner,
    _: &MailConfig,
    _: &Path,
    _: &str,
    _: &ShareRequest,
    _: &mut dyn FnMut() -> Result<String, String>,
) -> SendResult {
    SendResult::SenderUnavailable("share_email_unsupported_on_windows".into())
}

#[cfg(unix)]
fn finished(share_id: &str, outcome: &ShareOutcome) -> SendResult {
    let (state, error_code) = match outcome {
        ShareOutcome::Sent { .. } => (ShareState::Sent, None),
        ShareOutcome::Failed { code } => (ShareState::Failed, Some(code.clone())),
        ShareOutcome::Unknown { code } => (ShareState::Unknown, Some(code.clone())),
    };
    SendResult::Recorded {
        share_id: share_id.to_owned(),
        state,
        error_code,
        duplicate: false,
    }
}

#[cfg(unix)]
fn write_attachments(dir: &Path, attachments: &[Attachment]) -> Result<Vec<PathBuf>, ()> {
    use std::io::Write;
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .map_err(|_| ())?;
    let mut out = Vec::new();
    for a in attachments {
        let path = dir.join(&a.name);
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .map_err(|_| ())?;
        f.write_all(a.text.as_bytes()).map_err(|_| ())?;
        out.push(path);
    }
    Ok(out)
}

/// The daemon's startup sweep (D9): `sending` rows become `unknown` and every
/// leftover attachment directory is removed. Daemon only.
pub fn startup_sweep(db: &mut Db, data_root: &Path) {
    if let Ok(n) = db.sweep_sending_shares()
        && n > 0
    {
        crate::journal::record(&format!(
            "share    : {n} interrupted send(s) marked unknown"
        ));
    }
    let _ = std::fs::remove_dir_all(data_root.join(TEMP_DIR));
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(windows)]
    use crate::release::MailMessage;
    use crate::release::SendPermit;
    #[cfg(windows)]
    use fotw_store::NewShare;
    use fotw_store::{DbKey, NewMeeting, NewSegment};
    use std::path::PathBuf;
    #[cfg(unix)]
    use std::sync::Mutex;

    /// From, To, subject, body, and each file's name, text and mode.
    #[cfg(unix)]
    type Captured = (
        String,
        Vec<String>,
        String,
        String,
        Vec<(String, String, u32)>,
    );

    #[cfg(unix)]
    #[derive(Default)]
    struct FakeGws {
        /// Whether a Share send was marked as running each time `gws` ran.
        marked_running: Mutex<Vec<bool>>,
        sent: Mutex<Vec<Captured>>,
        answer: Mutex<Option<Result<Option<String>, MailError>>>,
    }

    #[cfg(unix)]
    impl MailRunner for FakeGws {
        fn send(
            &self,
            _permit: SendPermit,
            _config: &MailConfig,
            m: &MailMessage<'_>,
        ) -> Result<Option<String>, MailError> {
            use std::os::unix::fs::PermissionsExt;
            self.marked_running
                .lock()
                .unwrap()
                .push(crate::quiescence::is_running(
                    crate::quiescence::Job::ShareSend,
                ));
            let files = m
                .attachments
                .iter()
                .map(|p| {
                    let mode = std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
                    (
                        p.file_name().unwrap().to_string_lossy().into_owned(),
                        std::fs::read_to_string(p).unwrap(),
                        mode,
                    )
                })
                .collect();
            self.sent.lock().unwrap().push((
                m.from.to_owned(),
                m.to.to_vec(),
                m.subject.to_owned(),
                m.body.to_owned(),
                files,
            ));
            self.answer
                .lock()
                .unwrap()
                .take()
                .unwrap_or(Ok(Some("msg-1".into())))
        }

        fn profile_address(&self, _config: &MailConfig) -> Result<String, MailError> {
            Ok("me@shipsystems.ai".into())
        }
    }

    const TOKEN: &str = "6f1c2a7e-3b9d-4c1e-8f2a-1d2e3f4a5b6c";

    fn setup(name: &str) -> (Db, String, PathBuf) {
        let root = std::env::temp_dir().join(format!("fotw-share-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let mut db = Db::open_in_memory(&DbKey::from_bytes([13; 32])).unwrap();
        let id = db
            .meetings()
            .create(
                NewMeeting::new("dev", "UTC")
                    .title("Roadmap sync")
                    .started_at_ms(1_795_633_181_712),
            )
            .unwrap();
        let tid = db
            .meetings()
            .create_transcript(&id, "deepgram", "nova-3", true)
            .unwrap();
        db.meetings()
            .append_segments(&tid, &[NewSegment::new(0, 0, 1_500, "Ship it Friday.")])
            .unwrap();
        (db, id, root)
    }

    fn request(to: &[&str], include: (bool, bool, bool)) -> ShareRequest {
        ShareRequest {
            client_token: TOKEN.into(),
            to: to.iter().map(|a| (*a).to_owned()).collect(),
            subject: "Notes: Roadmap sync (2026-11-25)".into(),
            body: "Summary text".into(),
            include: ShareIncluded {
                summary: include.0,
                transcript: include.1,
                notes: include.2,
            },
            summary_id: None,
        }
    }

    #[cfg(unix)]
    fn go(
        db: &mut Db,
        gws: &FakeGws,
        root: &Path,
        id: &str,
        req: &ShareRequest,
        sender_calls: &mut u32,
    ) -> SendResult {
        send(db, gws, &MailConfig::default(), root, id, req, &mut || {
            *sender_calls += 1;
            Ok("me@shipsystems.ai".into())
        })
    }

    #[cfg(unix)]
    #[test]
    fn a_send_in_flight_holds_off_a_restart() {
        let (mut db, id, root) = setup("quiescence");
        let gws = FakeGws::default();
        let mut calls = 0;
        go(
            &mut db,
            &gws,
            &root,
            &id,
            &request(&["ana@example.com"], (true, false, false)),
            &mut calls,
        );
        assert_eq!(*gws.marked_running.lock().unwrap(), [true]);
    }

    #[cfg(unix)]
    #[test]
    fn a_send_reaches_gws_once_and_records_sent() {
        let (mut db, id, root) = setup("happy");
        let gws = FakeGws::default();
        let mut calls = 0;
        let r = go(
            &mut db,
            &gws,
            &root,
            &id,
            &request(
                &[" Ana@Example.com ", "ana@example.com", "bo@example.org"],
                (true, true, false),
            ),
            &mut calls,
        );
        let SendResult::Recorded {
            state, duplicate, ..
        } = r
        else {
            panic!("{r:?}")
        };
        assert_eq!((state, duplicate), (ShareState::Sent, false));
        let sent = gws.sent.lock().unwrap();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].0, "me@shipsystems.ai");
        assert_eq!(
            sent[0].1,
            ["ana@example.com", "bo@example.org"],
            "lowercased, de-duplicated"
        );
        assert_eq!(sent[0].3, "Summary text");
        assert_eq!(sent[0].4.len(), 1);
        assert_eq!(sent[0].4[0].0, "2026-11-25-roadmap-sync.md");
        assert!(sent[0].4[0].1.contains("Ship it Friday."));
        assert_eq!(sent[0].4[0].2, 0o600);
        assert!(!root.join(TEMP_DIR).join("x").exists());
        assert_eq!(
            std::fs::read_dir(root.join(TEMP_DIR))
                .map(|d| d.count())
                .unwrap_or(0),
            0,
            "attachments removed after the send"
        );
        assert_eq!(
            db.shared_before(&["bo@example.org".into()]).unwrap().len(),
            1
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_double_click_sends_once() {
        let (mut db, id, root) = setup("double");
        let gws = FakeGws::default();
        let mut calls = 0;
        let req = request(&["ana@example.com"], (true, false, false));
        go(&mut db, &gws, &root, &id, &req, &mut calls);
        let again = go(&mut db, &gws, &root, &id, &req, &mut calls);
        assert!(
            matches!(
                again,
                SendResult::Recorded {
                    duplicate: true,
                    state: ShareState::Sent,
                    ..
                }
            ),
            "{again:?}"
        );
        assert_eq!(gws.sent.lock().unwrap().len(), 1);
        assert_eq!(calls, 1, "the sender check is not re-run for a repeat");
    }

    #[cfg(unix)]
    #[test]
    fn refusals_write_nothing_and_never_run_gws() {
        let (mut db, id, root) = setup("refuse");
        let gws = FakeGws::default();
        let mut calls = 0;
        let mut cases = vec![
            (
                request(&["Ana <ana@example.com>"], (true, false, false)),
                Refusal::InvalidRecipient(0),
            ),
            (
                request(&["ok@example.com", "a,b@example.com"], (true, false, false)),
                Refusal::InvalidRecipient(1),
            ),
            (
                request(&["a b@example.com"], (true, false, false)),
                Refusal::InvalidRecipient(0),
            ),
            (
                request(&["a@localhost"], (true, false, false)),
                Refusal::InvalidRecipient(0),
            ),
            (
                request(&["a@exa\"mple.com"], (true, false, false)),
                Refusal::InvalidRecipient(0),
            ),
            (request(&[], (true, false, false)), Refusal::NoRecipients),
            (
                request(&["ana@example.com"], (true, false, true)),
                Refusal::AttachmentUnavailable,
            ),
        ];
        let many: Vec<String> = (0..51).map(|i| format!("p{i}@example.com")).collect();
        let mut too_many = request(&[], (true, false, false));
        too_many.to = many;
        cases.push((too_many, Refusal::TooManyRecipients));
        let mut big = request(&["ana@example.com"], (true, false, false));
        big.body = "x".repeat(MAX_BODY_BYTES + 1);
        cases.push((big, Refusal::BodyTooLarge));
        let mut bad_token = request(&["ana@example.com"], (true, false, false));
        bad_token.client_token = "x".into();
        cases.push((bad_token, Refusal::BadToken));
        let mut blank_subject = request(&["ana@example.com"], (true, false, false));
        blank_subject.subject = " \n ".into();
        cases.push((blank_subject, Refusal::EmptySubject));
        for (req, want) in cases {
            assert_eq!(
                go(&mut db, &gws, &root, &id, &req, &mut calls),
                SendResult::Refused(want)
            );
        }
        assert!(gws.sent.lock().unwrap().is_empty());
        assert!(db.meeting_shares(&id).unwrap().is_empty());
        assert_eq!(calls, 0, "no gws profile call for a refused request");
    }

    #[cfg(unix)]
    #[test]
    fn transport_errors_map_to_failed_or_unknown() {
        for (err, state) in [
            (MailError::SpawnFailed, ShareState::Failed),
            (MailError::Refused { http_status: 400 }, ShareState::Failed),
            (MailError::Timeout, ShareState::Unknown),
            (
                MailError::Other {
                    code: "exit_signal",
                },
                ShareState::Unknown,
            ),
        ] {
            let (mut db, id, root) = setup("errors");
            let gws = FakeGws::default();
            let code = err.code();
            *gws.answer.lock().unwrap() = Some(Err(err));
            let mut calls = 0;
            let r = go(
                &mut db,
                &gws,
                &root,
                &id,
                &request(&["ana@example.com"], (true, false, false)),
                &mut calls,
            );
            assert_eq!(
                r,
                SendResult::Recorded {
                    share_id: db.meeting_shares(&id).unwrap()[0].id.clone(),
                    state,
                    error_code: Some(code),
                    duplicate: false
                }
            );
            assert!(
                db.shared_before(&["ana@example.com".into()])
                    .unwrap()
                    .is_empty()
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn two_attachments_go_as_two_files() {
        let (mut db, id, root) = setup("two");
        db.save_note_document(&id, 0, "- call Ana", &[]).unwrap();
        let gws = FakeGws::default();
        let mut calls = 0;
        go(
            &mut db,
            &gws,
            &root,
            &id,
            &request(&["ana@example.com"], (true, true, true)),
            &mut calls,
        );
        let names: Vec<String> = gws.sent.lock().unwrap()[0]
            .4
            .iter()
            .map(|f| f.0.clone())
            .collect();
        assert_eq!(
            names,
            [
                "2026-11-25-roadmap-sync.md",
                "2026-11-25-roadmap-sync-notes.md"
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_dry_run_flags_new_and_external_recipients_and_writes_nothing() {
        let (mut db, id, root) = setup("dry");
        let gws = FakeGws::default();
        let mut calls = 0;
        go(
            &mut db,
            &gws,
            &root,
            &id,
            &request(&["known@shipsystems.ai"], (true, false, false)),
            &mut calls,
        );
        let (cleaned, new, external) = dry_run(
            &db,
            &[
                "known@shipsystems.ai".into(),
                "New@ShipSystems.ai".into(),
                "guest@gmail.com".into(),
            ],
            "Me@ShipSystems.ai",
        )
        .unwrap();
        assert_eq!(cleaned[1], "new@shipsystems.ai");
        assert_eq!(new, [1, 2]);
        assert_eq!(external, [2]);
        assert_eq!(
            db.meeting_shares(&id).unwrap().len(),
            1,
            "dry run recorded nothing"
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_refuses_share_before_sender_lookup_or_attachment_writes()
    -> Result<(), Box<dyn std::error::Error>> {
        struct UnexpectedMail;
        impl MailRunner for UnexpectedMail {
            fn send(
                &self,
                _: SendPermit,
                _: &MailConfig,
                _: &MailMessage<'_>,
            ) -> Result<Option<String>, MailError> {
                panic!("Share must never invoke the mail runner on Windows");
            }

            fn profile_address(&self, _: &MailConfig) -> Result<String, MailError> {
                panic!("Share must never check the mail profile on Windows");
            }
        }

        let root = tempfile::tempdir()?;
        let mut db = Db::open_in_memory(&DbKey::from_bytes([13; 32]))?;
        let id = db.meetings().create(NewMeeting::new("dev", "UTC"))?;
        let config = MailConfig::default();
        for transcript in [false, true] {
            let req = request(&["recipient@example.com"], (true, transcript, false));
            assert_eq!(
                send(
                    &mut db,
                    &UnexpectedMail,
                    &config,
                    root.path(),
                    &id,
                    &req,
                    &mut || {
                        panic!("Share must never resolve the sender on Windows");
                    }
                ),
                SendResult::SenderUnavailable("share_email_unsupported_on_windows".into())
            );
        }
        assert!(db.meeting_shares(&id)?.is_empty());
        assert!(!root.path().join(TEMP_DIR).exists());
        Ok(())
    }

    #[test]
    fn the_sweep_marks_interrupted_sends_unknown_and_clears_temp_files() {
        let (mut db, id, root) = setup("sweep");
        db.begin_share(&NewShare {
            meeting_id: &id,
            client_token: TOKEN,
            recipients: &["ana@example.com".into()],
            subject: "s",
            included: ShareIncluded {
                summary: true,
                transcript: false,
                notes: false,
            },
            summary_id: None,
        })
        .unwrap();
        std::fs::create_dir_all(root.join(TEMP_DIR).join("orphan")).unwrap();
        startup_sweep(&mut db, &root);
        assert_eq!(
            db.meeting_shares(&id).unwrap()[0].state,
            ShareState::Unknown
        );
        assert!(!root.join(TEMP_DIR).exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_sender_failure_records_nothing() {
        let (mut db, id, root) = setup("sender");
        let gws = FakeGws::default();
        let r = send(
            &mut db,
            &gws,
            &MailConfig::default(),
            &root,
            &id,
            &request(&["ana@example.com"], (true, false, false)),
            &mut || Err("gws_unavailable:exit_auth".into()),
        );
        assert_eq!(
            r,
            SendResult::SenderUnavailable("gws_unavailable:exit_auth".into())
        );
        assert!(db.meeting_shares(&id).unwrap().is_empty());
        assert!(gws.sent.lock().unwrap().is_empty());
    }
}
