//! What a meeting gets the moment it finalizes — #67, #68, #76, #88.
//!
//! The jarvis shape: `fotwd serve` stops being a recorder with homework and
//! becomes the thing that hands you a titled, summarised meeting with its
//! action items extracted, seconds after you hit Stop.
//!
//! # Enrichment never fails the meeting
//!
//! Everything here is *derived*. The audio and the transcript are already on
//! disk before this module runs, so every failure inside it is a report, not
//! an error — the same posture as `stt_errors`, and for the same reason: a
//! failure nobody can see is a failure nobody fixes, but a failure that takes
//! the meeting down with it is worse.
//!
//! # Who else reads what this module writes
//!
//! Enrichment now leaves an [`EnrichReceipt`] per meeting, and the GitHub
//! exporter reads it. `persist.rs` marks a meeting `ready` *before* this
//! module runs, and `spawn_github_pusher` polls for exactly that state every
//! sixty seconds — so on 2026-08-25 a transcript reached a repository six
//! seconds before its title existed, under a path the push receipt then
//! pinned forever. The stamp is what the exporter waits on (#76).
//!
//! # What runs with no engine at all
//!
//! The fallback title. Nothing leaves the machine: there is nowhere for it to
//! go — and a transcriptless meeting (recorded with no provider) is left
//! entirely alone, because silence is a normal state, not a fault.
//!
//! # The meetings that predate the receipt
//!
//! The map is the only thing that separates a title this machine minted from a
//! title a person typed, so a library recorded before it existed has thirty-odd
//! meetings the guard reads as renames and will never improve. They are
//! recoverable exactly, without a heuristic: [`adopt_legacy_titles`] recomputes
//! [`fallback_title`] over each meeting's own segments and adopts the title
//! only when the bytes match, which is a proof of authorship rather than a
//! guess at one (#88).
//!
//! # Why the report is persisted and not just printed
//!
//! "No engine", "an engine that will not resolve here" and "an engine that
//! ran and failed" used to be one thing on screen: nothing. `problems` went
//! to `eprintln!`, and the daemon's stderr belongs to a LaunchServices `.app`
//! that discards it — verified against `log show`, which carries framework
//! subsystems and not one application line. So every pass now also writes
//! `meetings.enrich_status`/`enrich_detail`, which the API serves and the
//! dashboard renders where the blank space used to be (#74).
//!
//! The write is best-effort by the same rule as everything else here: a
//! report that could not be stored is one more problem, never an error.

use std::collections::HashMap;
use std::path::Path;

use fotw_secrets::KeyStore;
use fotw_store::Db;
use fotw_summarize::template::{TemplateSet, default_templates_dir};
use serde::{Deserialize, Serialize};

use crate::engine::{
    Engine, EngineResolution, fallback_title, resolve_engine, resolve_engine_detailed,
};
use crate::summarize::{SummarizeRunError, summarize_meeting_on, title_meeting_on};

/// The prefix the title minted at persist time carries. A title starting with
/// it is a placeholder nobody chose, and always replaceable.
///
/// Not the whole of the guard — see [`EnrichReceipt::minted_title`].
/// `fallback_title`'s answer is a sentence lifted from the transcript and
/// carries no prefix at all, so a prefix test alone classifies this machine's
/// own first-utterance title as a human rename and refuses to ever improve it.
pub(crate) const FALLBACK_PREFIX: &str = "Untitled recording";

/// The `settings` key the per-meeting enrichment stamps live under.
///
/// A settings row rather than a column, on [`crate::github`]'s push-receipt
/// precedent: bookkeeping *about* a meeting rather than a property of one, and
/// it needs no migration.
///
/// # What that costs, and the size at which it stops being free (#89)
///
/// One row holds one entry per meeting ever enriched, and every write rewrites
/// the whole row: `receipts::update` parses the current map under the SQLite
/// writer lock, the caller changes its entries (one for a stamp, several for a
/// legacy-title adoption), and the whole map is re-serialised unless the caller
/// skips the write. An entry is a 36-byte UUID plus two millisecond clocks
/// plus a title capped at
/// [`TITLE_BUDGET_BYTES`](fotw_summarize::title::TITLE_BUDGET_BYTES) — call it
/// ~180 bytes of JSON.
///
/// So the write amplification is the whole library per write, and the writes
/// are not rare: [`enrich_meeting_with`] stamps twice per meeting (the started
/// anchor before the LLM calls, the finished one after), and
/// [`crate::github::GithubExporter::auto_push_pending`] parses the map once a
/// minute for as long as the daemon runs.
///
/// At the 33 meetings of the first real library that is ~6 KB — genuinely
/// nothing beside a single LLM call. At 10 000 it is ~1.8 MB parsed and
/// re-serialised twice per enrichment, and parsed again once a minute for as
/// long as the daemon runs, through SQLCipher, which is no longer nothing.
/// [`crate::github`]'s map has exactly the same shape and the same ceiling, so
/// whichever way this goes it goes for both: a `meeting_receipts` table keyed
/// by meeting id, or a column apiece. Both are migrations, and neither is
/// worth one until the library is an order of magnitude larger than any that
/// exists.
pub const RECEIPTS_KEY: &str = "enrich_receipts";

/// What enrichment left behind for one meeting: two clocks and a string, each
/// with exactly one reader.
///
/// Tolerant on the way in — a missing or unparseable row is a library that has
/// never enriched, never an error — the same shape as [`crate::github`]'s
/// receipts and [`crate::engine::SummarizeSettings`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct EnrichReceipt {
    /// When the last pass **began**, epoch milliseconds.
    ///
    /// The GitHub exporter's grace anchor (#76), measured from the start of
    /// enrichment rather than from persist time on purpose: a long meeting
    /// spends a title call plus Call A plus a Call B per chunk in here, and a
    /// window measured from persist can expire mid-run — which re-creates the
    /// export race this stamp exists to close.
    pub started_at_ms: u64,
    /// When the last pass **ended**, epoch milliseconds; `0` while one runs.
    ///
    /// Non-zero is what makes a meeting exportable. It means a pass ran to the
    /// end — with a summary, without one, or with nothing but a fallback title
    /// — never that the pass succeeded.
    pub finished_at_ms: u64,
    /// The title enrichment itself last wrote.
    ///
    /// What makes a machine title replaceable. A later pass may improve a title
    /// this machine minted; a rename typed by a human changes the string, stops
    /// matching, and is never touched again. This is what makes the document
    /// `Rename` action safe: a user title survives enrichment untouched
    /// (REQUIREMENTS.md:75).
    pub minted_title: String,
}

/// Every meeting's enrichment stamp.
///
/// Read once per round by [`crate::github::GithubExporter::auto_push_pending`],
/// beside the push receipts it already reads the same way.
#[must_use]
pub fn read_receipts(db: &Db) -> HashMap<String, EnrichReceipt> {
    db.get_setting(RECEIPTS_KEY)
        .ok()
        .flatten()
        .and_then(|v| serde_json::from_str(&v).ok())
        .unwrap_or_default()
}

/// The name a meeting gets the moment it is persisted, before enrichment has
/// seen it — #67's transcript-less half.
///
/// Dated rather than stamped. `Untitled recording — 1787535722` is what a
/// speechless recording was actually called in the live library, and an epoch
/// second is not something a person reads.
///
/// # Why it says UTC out loud (#89)
///
/// Because that is the only clock this workspace can name correctly. Nothing
/// here can turn an IANA name into an offset: `persist.rs` reads
/// `/etc/localtime` for the *name* only, `okf::ymd_utc` is the whole
/// of the workspace's civil-calendar arithmetic, and `Cargo.lock` has no
/// `chrono`, no `time`, no `jiff` and no tz database of any kind. A wall-clock
/// time silently hours out is worse than one that names the clock it is on, so
/// the suffix is not decoration — it is the honest label on a number that is
/// not local time.
///
/// Rendering the user's real local time is therefore a **dependency decision**,
/// not an oversight and not a small fix: it means taking a tz database into a
/// binary that currently has none, for a placeholder that enrichment usually
/// replaces within seconds. Worth doing when something else in the product
/// needs local civil time; not worth doing for this alone.
///
/// Still [`FALLBACK_PREFIX`]-prefixed, so the replaceability guard is
/// unaffected and a later pass with a transcript still improves it.
#[must_use]
pub fn dated_fallback_title(now_ms: i64) -> String {
    let (y, m, d) = crate::okf::ymd_utc(now_ms);
    let minute_of_day = now_ms.div_euclid(60_000).rem_euclid(1_440);
    format!(
        "{FALLBACK_PREFIX} — {y:04}-{m:02}-{d:02} {:02}:{:02} UTC",
        minute_of_day / 60,
        minute_of_day % 60
    )
}

/// What one enrichment pass did.
#[derive(Debug, Default)]
pub struct EnrichReport {
    /// The title now on the meeting, when this pass set one.
    pub title: Option<String>,
    /// The stored summary's version, when a summary was generated.
    pub summary_version: Option<i64>,
    /// Everything that went wrong, in the order it went wrong.
    pub problems: Vec<String>,
}

/// Meetings whose enrichment pass (title, summary, automatic draft) is
/// running in this process, with when it started (epoch ms). The document
/// panel reads it so a click during the pass waits for the automatic draft
/// instead of starting a second engine call.
static IN_FLIGHT: std::sync::LazyLock<std::sync::Mutex<std::collections::HashMap<String, i64>>> =
    std::sync::LazyLock::new(Default::default);

/// Marks `meeting_id` as being enriched until the guard drops.
pub(crate) struct InFlight(String);

impl Drop for InFlight {
    fn drop(&mut self) {
        if let Ok(mut map) = IN_FLIGHT.lock() {
            map.remove(&self.0);
        }
    }
}

/// Start marking `meeting_id` as being enriched.
pub(crate) fn mark_in_flight(meeting_id: &str) -> InFlight {
    if let Ok(mut map) = IN_FLIGHT.lock() {
        map.insert(meeting_id.to_owned(), fotw_store::now_ms());
    }
    InFlight(meeting_id.to_owned())
}

/// When the running enrichment pass for `meeting_id` started, if one is.
#[must_use]
pub fn enriching_since(meeting_id: &str) -> Option<i64> {
    IN_FLIGHT.lock().ok()?.get(meeting_id).copied()
}

/// Whether any enrichment pass is running in this process.
#[must_use]
pub fn any_in_flight() -> bool {
    IN_FLIGHT.lock().is_ok_and(|map| !map.is_empty())
}

/// Enrich against an open library and credential store.
pub async fn enrich_meeting_with(
    db: &mut Db,
    store: &dyn KeyStore,
    meeting_id: &str,
) -> EnrichReport {
    let _flight = mark_in_flight(meeting_id);
    let mut report = EnrichReport::default();

    // The started stamp, before anything else: it is the grace anchor the
    // GitHub exporter measures against (#76), and it has to be on disk before
    // the minutes of LLM calls below, not after them.
    let mut receipt = start_receipt(
        db,
        meeting_id,
        u64::try_from(fotw_store::now_ms()).unwrap_or(0),
        &mut report,
    );
    let previous_title = receipt.minted_title.clone();

    // Claim the meeting's status before any engine runs (#335). Passes are
    // not serialised, so an older pass can still be mid-call when this one
    // starts; from here on only the newest claim may record the result, and
    // an older pass's late failure cannot land over a newer pass's summary.
    let pass = match db.meetings().begin_enrich_pass(meeting_id) {
        Ok(pass) => Some(pass),
        Err(e) => {
            report.problems.push(format!("enrich report: {e}"));
            None
        }
    };

    // Capture before reading any source content. A credential lookup can yield
    // to another editor even when no hosted engine is eventually configured.
    let fallback_version = db
        .setting_version(crate::engine::SETTINGS_KEY)
        .and_then(|version| version.with_meeting_inputs(db, meeting_id))
        .map_err(|error| {
            report.problems.push(format!("title inputs: {error}"));
            error
        })
        .ok();

    // No transcript is a normal state — recorded with no provider — and an
    // empty one gets the same treatment.
    let segments = crate::summarize::stored_segments(db, meeting_id).unwrap_or_default();

    // Misheard names → the calendar invite's spelling, before the summary is
    // written, so it and every document built from it use them.
    if !segments.is_empty()
        && let Err(e) = crate::invitees::refresh_corrections(db, meeting_id)
    {
        report.problems.push(format!("invitee names: {e}"));
    }

    // Whether this machine may name the meeting at all. Both halves matter:
    // the prefix catches the placeholder minted at persist time, and the
    // receipt catches a first-utterance title an earlier engineless pass wrote
    // — which carries no prefix and would otherwise be mistaken for a rename.
    let current = db
        .meetings()
        .get(meeting_id)
        .map(|m| m.title)
        .unwrap_or_default();
    let replaceable = current.trim().is_empty()
        || current.starts_with(FALLBACK_PREFIX)
        || current == receipt.minted_title;

    let local_only = crate::engine::SummarizeSettings::read(db).policy
        == Some(fotw_web::SummaryPolicy::LocalOnly);

    // The summary, when there is anything to summarise. Its markdown is
    // versioned and append-only (§8.9); the action items ride inside it,
    // extracted and evidence-validated by the pipeline's Call B.
    //
    // A transcriptless meeting is skipped *without* a report: "no engine" is
    // true of it and useless, and it would park a meeting that has nothing to
    // summarise in the backfill sweeper's queue for good.
    if !segments.is_empty() {
        let (status, detail) = match resolve_engine_detailed(store, db) {
            EngineResolution::NoneConfigured => {
                if local_only {
                    let message = crate::engine::LOCAL_SETUP_REQUIRED.to_owned();
                    report.problems.push(message.clone());
                    ("no_engine", Some(message))
                } else {
                    report.problems.push(NO_ENGINE.to_owned());
                    ("no_engine", None)
                }
            }
            EngineResolution::Unresolvable { configured } => {
                report.problems.push(unresolvable(&configured));
                ("engine_unresolvable", Some(configured))
            }
            // Resolved **once**, and carried down. Both calls below used to go
            // back and resolve for themselves, so one meeting cost three trips
            // through the keystore — and on the Anthropic arm three keychain
            // reads, through the store whose 5-second timeout exists because
            // those can block (#87). The answer cannot sensibly change inside
            // one pass, and where it does — a binary uninstalled between the
            // title call and Call A — the spawn says so by name, which is a
            // better report than the "no engine is configured" a second
            // resolve produced for a machine that plainly has one.
            // Not even the title: on this Mac that is a model load too.
            EngineResolution::Engine(engine)
                if engine.is_local() && crate::summarize::recording_now(db) =>
            {
                deferred(meeting_id)
            }
            EngineResolution::Engine(engine) => {
                // The title **first**, which is what makes #67's "within
                // seconds of finalising" true: it is one small call over the
                // head of the transcript and it answers in seconds, where the
                // summary below is minutes. The comment that used to sit at
                // the bottom of this function reserved the seam for a
                // summary-derived title; a separate call is better, because it
                // lands even when the templates are missing or Call B fails.
                if replaceable {
                    title_from_engine(db, &engine, meeting_id, &mut receipt, &mut report, true)
                        .await;
                }
                let outcome = summarize(db, &engine, meeting_id, &mut report).await;
                if outcome.0 != "deferred"
                    && let Err(error) =
                        crate::documents::prepare_automatic(db, &engine, meeting_id).await
                {
                    report.problems.push(format!("sharing document: {error}"));
                }
                outcome
            }
        };
        // Best-effort, per the module docs: a report that could not be stored
        // is one more problem, never an error.
        //
        // The status is the *summary's*, never the title's. A title call that
        // failed over a summary that landed is `ok` with a problem beside it,
        // for #75's reason: "Summary failed" printed over a summary the user
        // can read is a lie about the thing the column is named for. The title
        // failure is not lost — it is in `problems`, which reaches the report.
        //
        // And only while this is still the newest pass (#335). A pass that
        // lost the claim drops its status rather than overwrite the newer
        // pass's, and says so: the newer pass's result is the one that
        // describes the meeting as it stands.
        if let Some(pass) = &pass {
            match db.meetings().set_enrich_report_if_newest(
                meeting_id,
                pass,
                status,
                detail.as_deref(),
            ) {
                Ok(true) => {}
                Ok(false) => report.problems.push(format!(
                    "enrich report: a newer pass owns this meeting's status, so this \
                     pass's `{status}` was not recorded"
                )),
                Err(e) => report.problems.push(format!("enrich report: {e}")),
            }
        }
    }

    // The local fallback, for everything the engine did not name: no engine at
    // all, an engine that would not resolve here, an engine that ran and
    // answered with something that is not a title.
    if report.title.is_none() {
        if replaceable && !(local_only && !current.is_empty() && current == previous_title) {
            if let (Some(fallback), Some(version)) =
                (fallback_title(&segments), fallback_version.as_ref())
            {
                mint(
                    db,
                    meeting_id,
                    &fallback,
                    version,
                    &mut receipt,
                    &mut report,
                );
            }
        } else {
            report.title = Some(current);
        }
    }

    // The finished stamp, last and on every path — no engine, no transcript, a
    // failing engine alike. It is what tells the GitHub exporter this meeting
    // has stopped changing (#76). The paths that never reach here at all — a
    // keychain or library failure in [`enrich_meeting`] — are exactly what the
    // exporter's grace window is for.
    receipt.finished_at_ms = u64::try_from(fotw_store::now_ms()).unwrap_or(0);
    let minted_title =
        (receipt.minted_title != previous_title).then_some(receipt.minted_title.as_str());
    stamp(db, meeting_id, &receipt, minted_title, &mut report);

    report
}

/// Ask the engine to name the meeting, and store the answer if it is a name.
///
/// Every failure is a `problems` line and nothing more: the caller falls
/// through to [`fallback_title`], so a refused title costs the meeting a good
/// name and never its summary.
async fn title_from_engine(
    db: &mut Db,
    engine: &Engine,
    meeting_id: &str,
    receipt: &mut EnrichReceipt,
    report: &mut EnrichReport,
    only_if_replaceable: bool,
) {
    let stamp = match crate::summary_guard::PolicyStamp::capture(db, engine, meeting_id) {
        Ok(stamp) => stamp,
        Err(error) => {
            report.problems.push(format!("title: {error}"));
            return;
        }
    };
    // Automatic enrichment must not treat a rename during credential
    // resolution as the old placeholder. Explicit retitle keeps its intent.
    if only_if_replaceable {
        let Ok(current) = db.meetings().get(meeting_id).map(|m| m.title) else {
            return;
        };
        if !current.trim().is_empty()
            && !current.starts_with(FALLBACK_PREFIX)
            && current != receipt.minted_title
        {
            return;
        }
    }
    match title_meeting_on(db, engine, meeting_id).await {
        Ok(named) => match db
            .meetings()
            .set_title_if_setting(meeting_id, &named, stamp.version())
        {
            Ok(()) => {
                receipt.minted_title = named.clone();
                report.title = Some(named);
            }
            Err(error) => report.problems.push(format!("title: {error}")),
        },
        Err(e) => report.problems.push(format!("title: {e}")),
    }
}

/// Store a machine-minted title, and remember that this machine minted it.
///
/// The remembering is the point. Without it a first-utterance title is
/// indistinguishable from a rename the user typed, and could never be improved
/// by a later pass — the wrinkle that left every meeting in the live library
/// named after its opening sentence.
fn mint(
    db: &mut Db,
    meeting_id: &str,
    title: &str,
    version: &fotw_store::SettingVersion,
    receipt: &mut EnrichReceipt,
    report: &mut EnrichReport,
) {
    match db
        .meetings()
        .set_title_if_setting(meeting_id, title, version)
    {
        Ok(()) => {
            receipt.minted_title = title.to_owned();
            report.title = Some(title.to_owned());
        }
        Err(e) => report.problems.push(format!("title: {e}")),
    }
}

/// Record a pass starting and carry its current title proof into enrichment.
pub(crate) fn start_receipt(
    db: &mut Db,
    meeting_id: &str,
    started_at_ms: u64,
    report: &mut EnrichReport,
) -> EnrichReceipt {
    let mut receipt = EnrichReceipt {
        started_at_ms,
        ..EnrichReceipt::default()
    };
    let started = crate::receipts::update(db, RECEIPTS_KEY, |all| {
        let current: &mut EnrichReceipt = all.entry(meeting_id.to_owned()).or_default();
        receipt.minted_title.clone_from(&current.minted_title);
        *current = receipt.clone();
        true
    });
    if let Err(e) = started {
        report.problems.push(format!("enrichment stamp: {e}"));
        if let Some(current) = read_receipts(db).remove(meeting_id) {
            receipt.minted_title = current.minted_title;
        }
    }
    receipt
}

/// Write one meeting's enrichment receipt.
///
/// Best-effort by the module's own rule: a stamp that could not be stored is
/// one more problem, never an error. The cost of losing one is a meeting the
/// exporter holds back until the grace window opens, which is the behaviour
/// the window exists to provide.
pub(crate) fn stamp(
    db: &mut Db,
    meeting_id: &str,
    receipt: &EnrichReceipt,
    minted_title: Option<&str>,
    report: &mut EnrichReport,
) {
    if let Err(e) = crate::receipts::update(db, RECEIPTS_KEY, |all| {
        let current: &mut EnrichReceipt = all.entry(meeting_id.to_owned()).or_default();
        current.started_at_ms = receipt.started_at_ms;
        current.finished_at_ms = receipt.finished_at_ms;
        if let Some(title) = minted_title {
            current.minted_title = title.to_owned();
        }
        true
    }) {
        report.problems.push(format!("enrichment stamp: {e}"));
    }
}

/// What one backfill pass did — #101.
///
/// It used to be a `usize`, and a `usize` cannot tell the three states apart
/// that matter to somebody asking whether enrichment is working: a pass that
/// ran and found nothing, a pass still working through its selection, and a
/// task that has died. All three read as `0`, and the caller printed nothing
/// for `0`, so all three were the same observation — silence — which is how
/// three wrong conclusions were drawn in a row on 2026-08-25.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BackfillPass {
    /// What the engine resolved to, from
    /// [`EngineResolution::label`] — `none` when there is nothing configured.
    pub engine: String,
    /// Meetings awaiting enrichment when the pass began, across the whole
    /// library rather than this pass's page of it. The depth of the queue.
    pub pending: usize,
    /// How many of them this pass took, capped by `limit`.
    pub attempted: usize,
    /// How many came out of it with a stored summary.
    pub summarised: usize,
    /// How many did not. Each has its own reason in `enrich_status` /
    /// `enrich_detail`, which is where the reason belongs — §10 keeps engine
    /// output out of anything durable this module writes.
    pub failed: usize,
    /// Meetings still awaiting enrichment when the pass ended.
    ///
    /// **Counted again, never subtracted.** `pending - summarised` looks
    /// equivalent and is not: a meeting the engine ran and failed on also
    /// leaves the queue — `needing_summary` excludes `failed` on purpose, so
    /// an hourly sweeper cannot retry a usage limit forever — and so would any
    /// status a future arm introduces. A drift here would be a backlog figure
    /// that never reaches zero, which is the kind of number that gets ignored.
    pub remaining: usize,
}

impl BackfillPass {
    /// The line written when the pass starts work.
    ///
    /// Written *before* the LLM calls, which is the point: a pass takes three
    /// meetings at one to three minutes each, so without this line a working
    /// six-minute pass is six minutes of silence, and silence is the symptom
    /// of the failure it has to be distinguishable from.
    #[must_use]
    pub fn opening_note(&self) -> String {
        format!(
            "backfill : pass starting — engine {}, {} awaiting enrichment, taking {}",
            self.engine, self.pending, self.attempted
        )
    }

    /// What the pass amounted to, in one clause.
    ///
    /// Shared by [`BackfillPass::closing_note`] and the daemon's health
    /// surface so the log and the API cannot come to disagree about what the
    /// same pass did.
    #[must_use]
    pub fn summary(&self) -> String {
        format!(
            "{} attempted, {} summarised, {} not, {} still awaiting",
            self.attempted, self.summarised, self.failed, self.remaining
        )
    }

    /// The line written when the pass is over.
    #[must_use]
    pub fn closing_note(&self) -> String {
        format!("backfill : pass finished — {}", self.summary())
    }
}

/// Enrich up to `limit` meetings that have a transcript and no summary.
///
/// The backfill pass behind #74: a meeting that missed its one enrichment
/// window used to stay unsummarised forever, because `insert_summary` has a
/// single production caller and nothing ever looked back. Thirty-three
/// meetings were in that state on the first real library, and `fotwd summarize
/// <id>` — which existed the whole time — is not something anyone runs
/// thirty-three times.
///
/// Timid on purpose:
///
/// * **Nothing at all without an engine.** Not even a report: re-stamping
///   `no_engine` every hour on every stranded meeting is a write per meeting
///   per hour that tells nobody anything new. It still *counts* the backlog
///   and says so — "no engine, 18 waiting" is the most useful sentence this
///   pass can produce, and it was the one it never said.
/// * **The oldest first, capped**, so one pass cannot fire off a run of CLI
///   invocations on a laptop that is also doing something else.
/// * **Never a `failed` meeting** — that exclusion lives in
///   [`needing_summary`](fotw_store::MeetingRepo::needing_summary), where the
///   reasoning is written down: retrying a usage limit hourly is how a
///   subscription burns in a loop.
///
/// # Why the pass narrates itself rather than returning a script
///
/// The per-meeting lines have to land *as each meeting finishes*, or they are
/// not progress, they are a summary that arrives with the summary. Only this
/// function is inside the loop. The aggregate goes back to the caller as well,
/// for the daemon's health surface. Outside a daemon —
/// [`crate::journal::record`] before `install` — every line here is a no-op,
/// so `fotwd summarize` looks exactly as it always has.
pub async fn backfill_once(db: &mut Db, store: &dyn KeyStore, limit: i64) -> BackfillPass {
    let resolution = resolve_engine_detailed(store, db);
    let mut pass = BackfillPass {
        engine: resolution.label(),
        pending: count_awaiting(db),
        ..BackfillPass::default()
    };

    let candidates = match resolution {
        EngineResolution::NoneConfigured | EngineResolution::Unresolvable { .. } => Vec::new(),
        EngineResolution::Engine(_) => db.meetings().needing_summary(limit).unwrap_or_else(|_| {
            // A query that failed is a library problem, and this is a
            // background pass — the next one tries again.
            crate::journal::record("backfill : ! could not read the queue; retrying next pass");
            Vec::new()
        }),
    };
    pass.attempted = candidates.len();
    crate::journal::record(&pass.opening_note());

    for meeting_id in candidates {
        let started = fotw_store::now_ms();
        crate::journal::record(&format!("backfill : meeting {meeting_id} started"));
        let report = enrich_meeting_with(db, store, &meeting_id).await;

        // The stored status rather than anything the report carries: it is the
        // word the dashboard shows, so a log that disagreed with it would send
        // whoever read it hunting the wrong thing.
        let status = db
            .meetings()
            .get(&meeting_id)
            .ok()
            .and_then(|m| m.enrich_status)
            .unwrap_or_else(|| "unknown".to_owned());
        let secs = (fotw_store::now_ms() - started).max(0) / 1_000;
        if report.summary_version.is_some() {
            pass.summarised += 1;
            crate::journal::record(&format!(
                "backfill : meeting {meeting_id} summarised in {secs}s ({status})"
            ));
        } else {
            pass.failed += 1;
            crate::journal::record(&format!(
                "backfill : meeting {meeting_id} not summarised after {secs}s ({status})"
            ));
        }
        crate::journal::record(&crate::journal::meeting_problems(
            &meeting_id,
            &report.problems,
        ));
    }

    pass.remaining = count_awaiting(db);
    crate::journal::record(&pass.closing_note());
    pass
}

/// How many meetings are waiting for enrichment, or zero if the count failed.
///
/// Zero on failure rather than an error, on this module's standing rule: a
/// number that could not be read is one more thing the report does not know,
/// never a reason to fail a pass whose real work has already been done.
fn count_awaiting(db: &mut Db) -> usize {
    db.meetings()
        .count_needing_summary()
        .ok()
        .and_then(|n| usize::try_from(n).ok())
        .unwrap_or_default()
}

// ------------------------------------------------ the legacy population (#88)

/// The `settings` key the one-shot legacy-title sweep marks itself done under.
///
/// A settings row on the same precedent as [`RECEIPTS_KEY`]: bookkeeping about
/// the library rather than a property of anything in it, and no migration.
pub use fotw_store::LEGACY_SWEEP_KEY;

/// How many meetings one page of the sweep reads.
///
/// Paged rather than `list(10_000, 0)` because the sweep loads each candidate's
/// transcript, and holding a whole library's rows *and* transcripts at once is
/// a spike a background task on somebody's laptop does not need to take.
const SWEEP_PAGE: i64 = 500;

/// The one-shot sweep's own receipt: when it ran and what it saw.
///
/// Tolerant on the way in like every other settings row here — a missing or
/// unparseable marker is a library that has never swept, which costs one extra
/// (idempotent, engine-free) pass and never an error.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct LegacySweep {
    /// When the sweep finished, epoch milliseconds. Non-zero is what makes it
    /// done; the number itself is for whoever reads this row in a bug report.
    finished_at_ms: u64,
    /// Meetings examined.
    scanned: u64,
    /// Meetings adopted.
    adopted: u64,
}

/// What one legacy-title sweep found.
#[derive(Debug, Default)]
pub struct LegacyTitles {
    /// How many meetings it looked at.
    pub scanned: usize,
    /// Meetings still wearing a title [`fallback_title`] would mint for them
    /// today, *and* which this machine is allowed to replace. The candidates
    /// for a re-title, and the number a command must show before it spends.
    pub wearing: Vec<String>,
    /// The subset of `wearing` that had no receipt and now has one.
    pub adopted: Vec<String>,
    /// Everything that went wrong, in the order it went wrong.
    pub problems: Vec<String>,
}

/// Adopt the titles an older build minted into the receipt map — #88.
///
/// The thirty-odd meetings in the first real library are named after their
/// opening sentence, and they predate #76's map. With no receipt to match and
/// no [`FALLBACK_PREFIX`] to catch, `enrich_meeting_with`'s guard reads them as
/// human renames and freezes them: correct from what it can see, and wrong.
///
/// # Why byte-equality is a proof and not a guess
///
/// [`fallback_title`] is deterministic — the first utterance of four or more
/// words, cut to the title budget at a word boundary. Recomputing it over a
/// meeting's own stored segments and getting the stored title back *exactly*
/// means that function wrote it; nothing else in this daemon produces that
/// string, and a person renaming a meeting does not reproduce their own
/// transcript's first four-word utterance to the byte. So the classification
/// needs no heuristic, and there is no threshold to tune: it is `==`, on the
/// untrimmed, uncased bytes. A near miss — a full stop added, a different
/// utterance from the same transcript — is a rename and stays one.
///
/// # What it deliberately does not touch
///
/// * **A receipt that names a *different* title.** #76 already owns that
///   answer: a stamp saying "this machine minted X" over a title that is now Y
///   is a record of a rename, and second-guessing it is how the guard would
///   start losing renames.
///
///   A receipt whose `minted_title` is *empty* is not that. It is what every
///   pass over a legacy meeting has been leaving behind since #76 landed — the
///   pass stamped its clocks, found the title unreplaceable, and minted
///   nothing — so it carries no claim about the current title at all, and the
///   byte match is still the only evidence there is. Those are adopted too,
///   which matters more than it sounds: #74's sweeper has been running hourly,
///   and every legacy meeting it reached already has one.
/// * **A meeting still wearing its persist-time title.** It is already
///   replaceable through the prefix arm, so adoption buys nothing — and it is
///   the only way a receiptless *recent* meeting can exist, since a pass in
///   flight stamps before it does anything. Skipping it is what keeps this
///   sweep from handing the GitHub exporter a meeting inside its grace
///   window (#76).
///
/// Nothing here reaches an engine and nothing leaves the machine: it is a
/// transcript read and a string compare, which is why it can run unasked.
pub fn adopt_legacy_titles(db: &mut Db) -> LegacyTitles {
    let mut found = LegacyTitles::default();
    let mut candidates = Vec::new();
    let mut offset = 0i64;

    loop {
        let page = match db.meetings().list(SWEEP_PAGE, offset) {
            Ok(page) => page,
            Err(e) => {
                // A query that failed leaves the sweep unmarked, so the next
                // one starts over: a half-swept library must not read as done.
                found.problems.push(format!("legacy titles: {e}"));
                break;
            }
        };
        let last_page = page.len() < SWEEP_PAGE as usize;
        for meeting in page {
            found.scanned += 1;
            if meeting.title.is_empty() || meeting.title.starts_with(FALLBACK_PREFIX) {
                continue;
            }
            let segments = crate::summarize::stored_segments(db, &meeting.id).unwrap_or_default();
            if fallback_title(&segments).as_deref() != Some(meeting.title.as_str()) {
                continue;
            }
            candidates.push((meeting.id, meeting.title));
        }
        if last_page {
            break;
        }
        offset += SWEEP_PAGE;
    }

    if !candidates.is_empty()
        && let Err(e) = crate::receipts::update(db, RECEIPTS_KEY, |all| {
            for (id, title) in candidates {
                let receipt: &mut EnrichReceipt = all.entry(id.clone()).or_default();
                // Adoption only fills in the title proof. Keep both clocks
                // from the latest receipt, including any pass started during the sweep.
                if receipt.minted_title.is_empty() {
                    receipt.minted_title.clone_from(&title);
                    found.adopted.push(id.clone());
                }
                if receipt.minted_title == title {
                    found.wearing.push(id);
                }
            }
            !found.adopted.is_empty()
        })
    {
        found.problems.push(format!("legacy titles: {e}"));
        found.adopted.clear();
    }
    found
}

/// Run [`adopt_legacy_titles`] when the library has no valid sweep marker.
///
/// Import clears the marker when it adds meeting data. A later sweep can then
/// check imported transcripts for titles minted by older builds.
///
/// A sweep that hit a library error is not marked done: it retries.
pub fn adopt_legacy_titles_once(db: &mut Db) -> Option<LegacyTitles> {
    let swept = db
        .get_setting(LEGACY_SWEEP_KEY)
        .ok()
        .flatten()
        .and_then(|v| serde_json::from_str::<LegacySweep>(&v).ok())
        .is_some_and(|s| s.finished_at_ms > 0);
    if swept {
        return None;
    }

    let mut found = adopt_legacy_titles(db);
    if found.problems.is_empty() {
        let marker = LegacySweep {
            finished_at_ms: u64::try_from(fotw_store::now_ms()).unwrap_or(0),
            scanned: found.scanned as u64,
            adopted: found.adopted.len() as u64,
        };
        match serde_json::to_string(&marker) {
            Ok(json) => {
                if let Err(e) = db.put_setting(LEGACY_SWEEP_KEY, &json) {
                    found.problems.push(format!("legacy sweep marker: {e}"));
                }
            }
            Err(e) => found.problems.push(format!("legacy sweep marker: {e}")),
        }
    }
    Some(found)
}

/// Ask the engine to name each of `ids`, and say what went wrong.
///
/// The half of #88 that costs money: one title call per meeting, and nothing
/// else — not a summary, not a full enrichment pass. It is never reached by a
/// background loop. `fotwd retitle-legacy` counts the meetings and prints the
/// price first, and only `--apply` gets here (#34).
///
/// Every failure is a line and nothing more, by this module's own rule: a
/// meeting whose title call failed keeps the title it had, which is the same
/// place it started.
pub async fn retitle_meetings(db: &mut Db, store: &dyn KeyStore, ids: &[String]) -> Vec<String> {
    let mut problems = Vec::new();
    if ids.is_empty() {
        return problems;
    }
    let Some(engine) = resolve_engine(store, db) else {
        let reason = if crate::engine::SummarizeSettings::read(db).policy
            == Some(fotw_web::SummaryPolicy::LocalOnly)
        {
            crate::engine::LOCAL_SETUP_REQUIRED
        } else {
            NO_ENGINE
        };
        problems.push(reason.to_owned());
        return problems;
    };
    for meeting_id in ids {
        let segments = crate::summarize::stored_segments(db, meeting_id).unwrap_or_default();
        if segments.is_empty() {
            continue;
        }
        let mut receipt = EnrichReceipt::default();
        let mut report = EnrichReport::default();
        title_from_engine(db, &engine, meeting_id, &mut receipt, &mut report, false).await;
        if report.title.is_some()
            && let Err(e) = crate::receipts::update(db, RECEIPTS_KEY, |all| {
                let current: &mut EnrichReceipt = all.entry(meeting_id.clone()).or_default();
                // Retitling has no enrichment attempt clocks of its own.
                current.minted_title = receipt.minted_title;
                true
            })
        {
            report.problems.push(format!("enrichment stamp: {e}"));
        }
        problems.extend(
            report
                .problems
                .into_iter()
                .map(|p| format!("{meeting_id}: {p}")),
        );
    }
    problems
}

/// Run the pipeline and say how it went, in the two codes a run can produce.
///
/// A run that succeeded *with* warnings is `ok`, not `failed`: the summary is
/// there and renders, the warning already rides inside its markdown as an
/// admonition (#75), and calling it a failure would print "Summary failed"
/// over a summary the user can read — as well as excluding it from the
/// backfill sweeper, which is right, but for the wrong reason.
async fn summarize(
    db: &mut Db,
    engine: &Engine,
    meeting_id: &str,
    report: &mut EnrichReport,
) -> (&'static str, Option<String>) {
    let mut fail = |problem: String| {
        report.problems.push(problem.clone());
        ("failed", Some(problem))
    };

    let set = match TemplateSet::load_or_builtin(default_templates_dir()) {
        Ok(set) => set,
        Err(e) => return fail(format!("templates: {e}")),
    };
    let template = match crate::summarize::SelectedTemplate::for_title(db, meeting_id, &set) {
        Ok(Some(template)) => template,
        Ok(None) => {
            return fail("no templates installed — run `fotwd templates install`".to_owned());
        }
        Err(e) => return fail(format!("summarize: {e}")),
    };

    match summarize_meeting_on(db, engine, meeting_id, template).await {
        Ok(outcome) => {
            report.summary_version = Some(outcome.version);
            // A summary that stored fine but lost its structured half is a
            // problem the user should hear about, and this report is the only
            // channel the daemon path has (#75).
            report.problems.extend(outcome.warnings);
            ("ok", None)
        }
        // Unreachable from here since #87 — the engine arrives resolved, so
        // this call has nothing left to fail to resolve. Kept because the arm
        // is a *classification*, not a code path: `no_engine` and `failed` are
        // the two states #74 split apart, and anything that put a resolve back
        // inside the run would otherwise report a missing engine as a broken
        // one without a single test noticing.
        Err(SummarizeRunError::NoKey) => {
            report.problems.push(NO_ENGINE.to_owned());
            ("no_engine", None)
        }
        Err(SummarizeRunError::Deferred) => deferred(meeting_id),
        // It got further than last time, so the next pass will too.
        Err(e @ SummarizeRunError::OutOfTime { resumes: true }) => {
            crate::journal::record(&format!("enrich   : meeting {meeting_id} deferred — {e}"));
            ("deferred", Some(OUT_OF_TIME.to_owned()))
        }
        // The user steered the summary in an agent session while this pass
        // ran (#372 D11). Their version stands; the meeting has a summary, so
        // nothing failed.
        Err(SummarizeRunError::Store(fotw_store::StoreError::SupersededByAgent)) => {
            crate::journal::record(&format!(
                "enrich   : meeting {meeting_id} superseded by agent summary"
            ));
            ("ok", None)
        }
        Err(e) => fail(format!("summarize: {e}")),
    }
}

/// Why a deferred summary is waiting, when it is not for a recording.
const OUT_OF_TIME: &str =
    "It is long, so it is made in several sittings and continues within an hour.";

/// An on-device summary gave way to a recording. Not a problem to report: it is
/// waiting its turn, and the hourly pass has it in its queue.
fn deferred(meeting_id: &str) -> (&'static str, Option<String>) {
    crate::journal::record(&format!(
        "enrich   : meeting {meeting_id} deferred — a recording is in flight"
    ));
    ("deferred", None)
}

/// What "no engine" says.
///
/// Worded for both places it lands. It reaches the dashboard through
/// `enrich_status`, and it reaches `fotwd record`'s stderr as a `problems`
/// line — so copy that says only "see Settings" is advice about a window a
/// CLI user never opened. Both remedies, always.
const NO_ENGINE: &str = "no summarization engine is configured, so this meeting got a title but no summary — \
     turn one on in the dashboard's Settings, or run \
     `fotwd engine claude-cli --i-acknowledge-egress`";

/// What "configured, but not here" says. Names the binary: a report that will
/// not say which path failed cannot be acted on.
fn unresolvable(configured: &str) -> String {
    format!(
        "the summarization engine `{configured}` is not where this daemon can see it, so this \
         meeting got a title but no summary — set a full path in the dashboard's Settings, or \
         run `fotwd engine claude-cli --i-acknowledge-egress --binary <path>`"
    )
}

/// [`enrich_meeting_with`] against the daemon's real library and keychain.
///
/// `root` is the sessions directory, exactly as the recorder holds it.
pub async fn enrich_meeting(root: &Path, meeting_id: &str) -> EnrichReport {
    let mut report = EnrichReport::default();
    let store = match crate::secrets::keystore() {
        Ok(s) => s,
        Err(e) => {
            report.problems.push(format!("keychain: {e}"));
            return report;
        }
    };
    match crate::open_library(root) {
        Ok(mut db) => enrich_meeting_with(&mut db, store, meeting_id).await,
        Err(e) => {
            report.problems.push(format!("library: {e}"));
            report
        }
    }
}
