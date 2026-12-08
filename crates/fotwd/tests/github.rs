//! The GitHub export target (issue #63): the daemon half.
//!
//! Everything here runs against a scripted `gh` — no network, no real binary,
//! no keychain. The scripted runner answers from a queue and records every
//! invocation, so the tests can assert not just the outcome but exactly what
//! would have been executed: `gh` is the process boundary, and what crosses a
//! process boundary is the contract.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;

use fotw_store::{Db, DbKey, NewMeeting, NewSegment};
use fotw_web::{GithubError, GithubExport, GithubMode, GithubSettings, GithubSyncState};
use fotwd::github::{GhOutput, GhRunner, GithubExporter, SETTINGS_KEY};

// ------------------------------------------------------------------ fixtures

fn library() -> Db {
    // The greppable fixed test key, as every store test uses (§10).
    Db::open_in_memory(&DbKey::from_bytes([0x01; 32])).unwrap()
}

/// A finished meeting that enrichment has also run to completion on.
///
/// What the auto pusher owes, after #76. `ready` alone is no longer enough:
/// `persist.rs` sets that state *before* enrichment runs, so a meeting in it
/// may still be waiting for the title and summary the exported Markdown
/// embeds. Every test whose point is "this meeting gets pushed" goes through
/// here; the ones whose point is the gate itself use [`ready_meeting`] raw.
fn enriched_meeting(db: &mut Db, title: &str, started_at_ms: i64) -> String {
    let id = ready_meeting(db, title, started_at_ms);
    mark_enriched(db, &[&id]);
    id
}

/// Stamp meetings as fully enriched, as `enrich_meeting_with` does when a pass
/// reaches its end.
fn mark_enriched(db: &mut Db, meetings: &[&str]) {
    let now = u64::try_from(fotw_store::now_ms()).unwrap_or(0);
    let entries: Vec<(&str, u64, u64)> = meetings.iter().map(|id| (*id, now, now)).collect();
    stamp_receipts(db, &entries);
}

/// Write the enrichment receipt map as **raw JSON**, on `MANUAL`'s precedent.
///
/// Two modules agree on these three field names and neither owns the type, so
/// a rename has to break something loudly. `tests/enrich.rs` pins the same
/// shape from the writing side; this is the reading side.
fn stamp_receipts(db: &mut Db, entries: &[(&str, u64, u64)]) {
    let body: Vec<String> = entries
        .iter()
        .map(|(id, started, finished)| {
            format!(
                r#""{id}":{{"started_at_ms":{started},"finished_at_ms":{finished},"minted_title":""}}"#
            )
        })
        .collect();
    db.put_setting(
        fotwd::enrich::RECEIPTS_KEY,
        &format!("{{{}}}", body.join(",")),
    )
    .unwrap();
}

/// Push a meeting's `updated_at` into the past, the way a library recorded
/// before any of this existed already is.
fn backdate(db: &Db, meeting: &str, updated_at_ms: i64) {
    db.conn()
        .execute(
            &format!("UPDATE meetings SET updated_at = {updated_at_ms} WHERE id = '{meeting}'"),
            [],
        )
        .unwrap();
}

/// A finished meeting with a primary transcript of one segment.
fn ready_meeting(db: &mut Db, title: &str, started_at_ms: i64) -> String {
    let id = db
        .meetings()
        .create(
            NewMeeting::new("dev-1", "UTC")
                .title(title)
                .started_at_ms(started_at_ms),
        )
        .unwrap();
    let tid = db
        .meetings()
        .create_transcript(&id, "deepgram", "nova-3", true)
        .unwrap();
    db.meetings()
        .append_segments(&tid, &[NewSegment::new(0, 0, 1_500, "hello world")])
        .unwrap();
    db.meetings().set_state(&id, "ready").unwrap();
    id
}

/// Settings written straight into the `settings` table, bypassing the stamping
/// logic, so each test controls exactly what the exporter reads back.
fn store_settings(db: &mut Db, json: &str) {
    db.put_setting(SETTINGS_KEY, json).unwrap();
}

const MANUAL: &str = r#"{"enabled":true,"repo":"octocat/notes","branch":"","path_prefix":"meetings/","mode":"manual"}"#;

/// One recorded invocation: the argv, and what rode in on stdin.
type GhCall = (Vec<String>, Option<Vec<u8>>);

/// A `gh` that answers from a script and remembers what it was asked.
#[derive(Debug, Default)]
struct ScriptedGh {
    script: Mutex<VecDeque<Result<GhOutput, String>>>,
    calls: Mutex<Vec<GhCall>>,
    /// Whether a push was marked as running each time `gh` ran.
    marked_running: Mutex<Vec<bool>>,
}

impl ScriptedGh {
    fn scripted(steps: Vec<Result<GhOutput, String>>) -> Arc<Self> {
        Arc::new(Self {
            script: Mutex::new(steps.into()),
            calls: Mutex::new(Vec::new()),
            marked_running: Mutex::default(),
        })
    }

    fn calls(&self) -> Vec<GhCall> {
        self.calls.lock().unwrap().clone()
    }
}

impl GhRunner for ScriptedGh {
    fn run(&self, args: &[String], stdin: Option<&[u8]>) -> Result<GhOutput, String> {
        self.marked_running
            .lock()
            .unwrap()
            .push(fotwd::quiescence::is_running(
                fotwd::quiescence::Job::GithubPush,
            ));
        self.calls
            .lock()
            .unwrap()
            .push((args.to_vec(), stdin.map(<[u8]>::to_vec)));
        self.script
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| Err("the script ran out of answers".to_owned()))
    }
}

fn ok(stdout: &str) -> Result<GhOutput, String> {
    Ok(GhOutput {
        status: 0,
        stdout: stdout.to_owned(),
        stderr: String::new(),
    })
}

fn http_err(code: u16) -> Result<GhOutput, String> {
    Ok(GhOutput {
        status: 1,
        stdout: String::new(),
        stderr: format!("gh: Something went wrong (HTTP {code})"),
    })
}

const PUT_OK: &str = r#"{"content":{"path":"x"},"commit":{"sha":"abc123def"}}"#;

/// What `gh api repos/{repo}` answers for a private repository: the two fields
/// the preflight reads, beside one it does not.
const PRIVATE_REPO: &str = r#"{"default_branch":"main","private":true,"visibility":"private"}"#;

/// The same answer for a public repository, in the shape GitHub gives it.
const PUBLIC_REPO: &str = r#"{"default_branch":"main","private":false,"visibility":"public"}"#;

/// auth ok → private repo → no existing file → PUT lands.
fn create_script() -> Vec<Result<GhOutput, String>> {
    vec![ok(""), ok(PRIVATE_REPO), http_err(404), ok(PUT_OK)]
}

struct Rig {
    exporter: GithubExporter,
    gh: Arc<ScriptedGh>,
    /// Keeps the temp dir (and the audit log inside it) alive.
    dir: tempfile::TempDir,
    meeting: String,
}

fn rig(settings_json: &str, script: Vec<Result<GhOutput, String>>) -> Rig {
    let mut db = library();
    let meeting = enriched_meeting(&mut db, "Weekly Standup", 1_755_734_400_000); // 2025-08-21 UTC
    store_settings(&mut db, settings_json);
    let gh = ScriptedGh::scripted(script);
    let dir = tempfile::TempDir::new().unwrap();
    let root = dir.path().join("sessions");
    let exporter = GithubExporter::new(db, root, Arc::clone(&gh) as Arc<dyn GhRunner>);
    Rig {
        exporter,
        gh,
        dir,
        meeting,
    }
}

// ---------------------------------------------------------------- settings

#[test]
fn settings_read_back_what_was_stored_and_default_when_absent() {
    let r = rig(MANUAL, Vec::new());
    let s = r.exporter.settings();
    assert!(s.enabled);
    assert_eq!(s.repo, "octocat/notes");
    assert_eq!(s.mode, GithubMode::Manual);

    let mut db = library();
    ready_meeting(&mut db, "x", 1);
    let fresh = GithubExporter::new(
        db,
        tempfile::TempDir::new().unwrap().path().join("sessions"),
        ScriptedGh::scripted(Vec::new()) as Arc<dyn GhRunner>,
    );
    assert_eq!(
        fresh.settings(),
        GithubSettings::default(),
        "a fresh library is disabled, not an error"
    );
}

#[test]
fn switching_auto_on_stamps_the_moment_and_switching_off_clears_it() {
    let r = rig(MANUAL, Vec::new());

    let auto = GithubSettings {
        enabled: true,
        repo: "octocat/notes".to_owned(),
        mode: GithubMode::Auto,
        ..GithubSettings::default()
    };
    let stored = r.exporter.set_settings(auto.clone()).unwrap();
    let stamp = stored
        .auto_since_ms
        .expect("turning auto on stamps the moment");
    assert!(stamp > 0);

    // Saving again while already auto keeps the original stamp: re-saving the
    // form must not quietly move the "push everything after this" line.
    let again = r.exporter.set_settings(auto).unwrap();
    assert_eq!(again.auto_since_ms, Some(stamp));

    let manual = GithubSettings {
        enabled: true,
        repo: "octocat/notes".to_owned(),
        mode: GithubMode::Manual,
        ..GithubSettings::default()
    };
    let stored = r.exporter.set_settings(manual).unwrap();
    assert_eq!(stored.auto_since_ms, None, "leaving auto clears the stamp");
}

// -------------------------------------------------------------------- push

#[test]
fn a_push_in_flight_holds_off_a_restart() {
    let r = rig(MANUAL, create_script());
    r.exporter
        .push(&r.meeting)
        .expect("the scripted push lands");
    let seen = r.gh.marked_running.lock().unwrap();
    assert_eq!(seen.len(), 4, "one mark per gh call");
    assert!(seen.iter().all(|running| *running), "{seen:?}");
}

#[test]
fn a_push_commits_the_markdown_and_saves_the_receipt() {
    let r = rig(MANUAL, create_script());

    let receipt = r
        .exporter
        .push(&r.meeting)
        .expect("the scripted push lands");
    assert_eq!(receipt.repo, "octocat/notes");
    assert_eq!(receipt.commit, "abc123def");
    assert!(
        receipt
            .path
            .starts_with("meetings/2025-08-21-weekly-standup-"),
        "the path is prefix + date + slug + id fragment, got {}",
        receipt.path
    );
    assert!(receipt.path.ends_with(".md"));

    let calls = r.gh.calls();
    assert_eq!(calls.len(), 4);
    assert_eq!(calls[0].0, ["auth", "status", "--hostname", "github.com"]);
    assert_eq!(calls[1].0, ["api", "repos/octocat/notes"]);
    assert_eq!(
        calls[2].0,
        [
            "api",
            &format!("repos/octocat/notes/contents/{}", receipt.path),
            "--jq",
            ".sha"
        ]
    );
    assert_eq!(
        calls[3].0,
        [
            "api",
            "-X",
            "PUT",
            &format!("repos/octocat/notes/contents/{}", receipt.path),
            "--input",
            "-"
        ]
    );

    // What actually crosses the wire: base64 of the EXP-01 Markdown document.
    let body: serde_json::Value = serde_json::from_slice(calls[3].1.as_deref().unwrap()).unwrap();
    assert!(
        body["message"]
            .as_str()
            .unwrap_or_default()
            .contains("Weekly Standup"),
        "the commit message names the meeting"
    );
    let content = B64.decode(body["content"].as_str().unwrap()).unwrap();
    let markdown = String::from_utf8(content).unwrap();
    assert!(markdown.contains("Weekly Standup"));
    assert!(markdown.contains("hello world"));
    assert!(body["sha"].is_null(), "a first push creates; no sha");
    assert!(
        body["branch"].is_null(),
        "an empty branch setting means the repo default, not a branch named ''"
    );

    // The receipt survives, so a re-push can find its own file again.
    assert_eq!(r.exporter.receipt_for(&r.meeting).unwrap(), receipt);

    // CON-08: the egress is in the audit log.
    let audit = std::fs::read_to_string(r.dir.path().join("audit.jsonl")).unwrap();
    assert!(audit.contains("transcript_pushed"), "audit: {audit}");
    assert!(audit.contains("octocat/notes"));
    assert!(audit.contains(&r.meeting));
    assert!(
        !audit.contains("hello world"),
        "the audit log records the fact of the push, never the content"
    );
}

/// A scripted `gh` that also remembers which account each call asked to run as.
#[derive(Debug, Default)]
struct AccountGh {
    inner: ScriptedGh,
    accounts: Mutex<Vec<Option<String>>>,
}

impl GhRunner for AccountGh {
    fn run(&self, args: &[String], stdin: Option<&[u8]>) -> Result<GhOutput, String> {
        self.run_as(None, args, stdin)
    }

    fn run_as(
        &self,
        account: Option<&str>,
        args: &[String],
        stdin: Option<&[u8]>,
    ) -> Result<GhOutput, String> {
        self.accounts
            .lock()
            .unwrap()
            .push(account.map(ToOwned::to_owned));
        self.inner.run(args, stdin)
    }
}

#[test]
fn every_gh_call_of_a_push_runs_as_the_repository_owner() {
    // Someone logged in to two gh accounts who switches the active one for
    // other work must not have pushes start failing with repo_not_found.
    let mut db = library();
    let meeting = enriched_meeting(&mut db, "Weekly Standup", 1_755_734_400_000);
    store_settings(&mut db, MANUAL);
    let gh = Arc::new(AccountGh {
        inner: ScriptedGh {
            script: Mutex::new(create_script().into()),
            calls: Mutex::new(Vec::new()),
            marked_running: Mutex::default(),
        },
        accounts: Mutex::new(Vec::new()),
    });
    let dir = tempfile::TempDir::new().unwrap();
    let exporter = GithubExporter::new(
        db,
        dir.path().join("sessions"),
        Arc::clone(&gh) as Arc<dyn GhRunner>,
    );

    exporter.push(&meeting).expect("the scripted push lands");

    let accounts = gh.accounts.lock().unwrap().clone();
    assert!(!accounts.is_empty());
    assert!(
        accounts.iter().all(|a| a.as_deref() == Some("octocat")),
        "every call runs as the owner of octocat/notes: {accounts:?}"
    );
}

/// A fake `gh` that holds a token for `octocat` only, and otherwise reports
/// which token the call it was given ran with.
#[cfg(unix)]
fn fake_gh(dir: &std::path::Path) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt as _;
    let path = dir.join("gh");
    std::fs::write(
        &path,
        "#!/bin/sh\n\
         if [ \"$1 $2\" = \"auth token\" ]; then\n\
           [ \"$6\" = octocat ] && { echo tok-octocat; exit 0; }\n\
           echo \"no account $6\" >&2; exit 1\n\
         fi\n\
         echo \"GH_TOKEN=${GH_TOKEN-unset}\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

#[cfg(unix)]
#[test]
fn the_real_runner_uses_the_owners_token_and_falls_back_to_the_active_account() {
    let dir = tempfile::TempDir::new().unwrap();
    let gh = fake_gh(dir.path());
    let args = vec!["api".to_owned(), "user".to_owned()];

    let pinned = fotwd::github::run_gh_program_for_test(&gh, Some("octocat"), &args).unwrap();
    assert_eq!(pinned.status, 0);
    assert_eq!(pinned.stdout.trim(), "GH_TOKEN=tok-octocat");

    // An owner gh has no login for — an organisation, say — runs as the
    // active account, as every push did before.
    let org = fotwd::github::run_gh_program_for_test(&gh, Some("some-org"), &args).unwrap();
    assert_eq!(org.stdout.trim(), "GH_TOKEN=unset");
    assert!(
        !org.stderr.contains("no account"),
        "the lookup's failure is not the call's"
    );

    let unpinned = fotwd::github::run_gh_program_for_test(&gh, None, &args).unwrap();
    assert_eq!(unpinned.stdout.trim(), "GH_TOKEN=unset");
}

#[test]
fn a_repush_reuses_the_path_and_sends_the_sha() {
    let r = rig(MANUAL, create_script());
    let first = r.exporter.push(&r.meeting).unwrap();

    // Second run: the file exists now, so the probe answers a sha.
    r.gh.script
        .lock()
        .unwrap()
        .extend([ok(""), ok(PRIVATE_REPO), ok("oldsha42\n"), ok(PUT_OK)]);
    let second = r.exporter.push(&r.meeting).unwrap();
    assert_eq!(
        second.path, first.path,
        "a re-push updates the same file rather than scattering copies"
    );

    let calls = r.gh.calls();
    let body: serde_json::Value = serde_json::from_slice(calls[7].1.as_deref().unwrap()).unwrap();
    assert_eq!(
        body["sha"], "oldsha42",
        "an update names the blob it replaces"
    );
}

#[test]
fn a_configured_branch_rides_on_the_probe_and_the_put() {
    let with_branch = r#"{"enabled":true,"repo":"octocat/notes","branch":"transcripts","path_prefix":"meetings/","mode":"manual"}"#;
    let r = rig(with_branch, create_script());
    r.exporter.push(&r.meeting).unwrap();

    let calls = r.gh.calls();
    assert!(
        calls[2].0[1].ends_with("?ref=transcripts"),
        "the probe must look at the branch it will write to, got {:?}",
        calls[2].0
    );
    let body: serde_json::Value = serde_json::from_slice(calls[3].1.as_deref().unwrap()).unwrap();
    assert_eq!(body["branch"], "transcripts");
}

#[test]
fn each_failure_maps_to_its_own_error() {
    // gh not installed: the very first spawn fails.
    let r = rig(MANUAL, vec![Err("No such file or directory".to_owned())]);
    assert_eq!(r.exporter.push(&r.meeting), Err(GithubError::GhMissing));

    // gh present, nobody logged in.
    let r = rig(
        MANUAL,
        vec![Ok(GhOutput {
            status: 1,
            stdout: String::new(),
            stderr: "You are not logged into any GitHub hosts.".to_owned(),
        })],
    );
    assert_eq!(
        r.exporter.push(&r.meeting),
        Err(GithubError::NotAuthenticated)
    );

    // Logged in, repo gone (or private to someone else — GitHub answers 404
    // for both, deliberately, and so do we).
    let r = rig(MANUAL, vec![ok(""), http_err(404)]);
    assert_eq!(r.exporter.push(&r.meeting), Err(GithubError::RepoNotFound));

    // A token whose scopes cannot see the repo.
    let r = rig(MANUAL, vec![ok(""), http_err(403)]);
    assert_eq!(
        r.exporter.push(&r.meeting),
        Err(GithubError::NotAuthenticated)
    );

    // Disabled: nothing is contacted at all.
    let disabled = r#"{"enabled":false,"repo":"octocat/notes","branch":"","path_prefix":"meetings/","mode":"manual"}"#;
    let r = rig(disabled, create_script());
    assert_eq!(r.exporter.push(&r.meeting), Err(GithubError::Disabled));
    assert!(r.gh.calls().is_empty(), "disabled must not spawn a process");

    // A meeting id that names nothing.
    let r = rig(MANUAL, create_script());
    assert_eq!(
        r.exporter.push("01890000-0000-7000-8000-000000000000"),
        Err(GithubError::NoSuchMeeting)
    );
    assert!(r.gh.calls().is_empty(), "no meeting, no process");
}

// ----------------------------------------------------- public repositories

/// [`MANUAL`] plus the user's acknowledgement that the repository may be
/// public, written raw like every settings fixture here.
const MANUAL_PUBLIC_ALLOWED: &str = r#"{"enabled":true,"repo":"octocat/notes","branch":"","path_prefix":"meetings/","mode":"manual","allow_public_repo":true}"#;

/// A push to a public repository publishes the transcript, its summary and the
/// meeting title to anyone, and git history keeps them. Without the user's
/// acknowledgement the preflight refuses before a single file is probed.
#[test]
fn a_public_repository_is_refused_before_anything_is_written() {
    let r = rig(MANUAL, vec![ok(""), ok(PUBLIC_REPO)]);

    let err = r.exporter.push(&r.meeting).expect_err("a public repo");
    assert_eq!(err, GithubError::RepoIsPublic);
    assert_eq!(
        err.to_string(),
        "repo_is_public",
        "the wire code the UI explains"
    );

    let calls = r.gh.calls();
    assert_eq!(calls.len(), 2, "auth and the repo lookup, then nothing");
    assert_eq!(calls[1].0, ["api", "repos/octocat/notes"]);
    assert!(r.exporter.receipt_for(&r.meeting).is_none());
    assert!(
        !r.dir.path().join("audit.jsonl").exists(),
        "nothing left the machine, so there is no egress to record"
    );
}

/// Only an unambiguous "private" lets a push through. An answer with no
/// visibility, a contradictory one, or one that is not JSON reads as public.
#[test]
fn a_repository_not_confirmed_private_is_refused_too() {
    for answer in [
        r#"{"default_branch":"main"}"#,
        r#"{"private":true,"visibility":"public"}"#,
        "not json",
    ] {
        let r = rig(MANUAL, vec![ok(""), ok(answer)]);
        assert_eq!(
            r.exporter.push(&r.meeting),
            Err(GithubError::RepoIsPublic),
            "answer {answer:?}"
        );
        assert_eq!(r.gh.calls().len(), 2, "answer {answer:?}");
    }
}

#[test]
fn a_private_repository_is_pushed_to() {
    let r = rig(MANUAL, create_script());
    let receipt = r
        .exporter
        .push(&r.meeting)
        .expect("a private repo is the ordinary case");
    assert_eq!(receipt.repo, "octocat/notes");
    assert_eq!(r.gh.calls().len(), 4, "auth, repo, probe, PUT");
}

/// Publishing to a public repository stays possible, as a choice the user
/// made rather than one a dropdown made for them.
#[test]
fn a_public_repository_is_pushed_to_once_the_user_acknowledged_it() {
    let r = rig(
        MANUAL_PUBLIC_ALLOWED,
        vec![ok(""), ok(PUBLIC_REPO), http_err(404), ok(PUT_OK)],
    );
    let receipt = r
        .exporter
        .push(&r.meeting)
        .expect("an acknowledged public repo is pushed to");
    assert_eq!(receipt.repo, "octocat/notes");
    assert_eq!(r.gh.calls().len(), 4, "auth, repo, probe, PUT");
}

/// Every row stored before `allow_public_repo` existed lacks the key. It reads
/// as no acknowledgement, so an old library pointed at a public repository is
/// refused rather than grandfathered in.
#[test]
fn a_settings_row_from_before_the_acknowledgement_reads_as_not_given() {
    let r = rig(MANUAL, vec![ok(""), ok(PUBLIC_REPO)]);
    assert!(!r.exporter.settings().allow_public_repo);
    assert_eq!(r.exporter.push(&r.meeting), Err(GithubError::RepoIsPublic));
    assert_eq!(
        r.gh.calls().len(),
        2,
        "auth and the repo lookup, then nothing"
    );
}

/// The acknowledgement the settings form saves is the one the preflight reads:
/// `set_settings` stores it, `settings` reads it back, and a push honours it,
/// in both directions.
#[test]
fn the_acknowledgement_saved_through_set_settings_is_what_a_push_honours() {
    let r = rig(MANUAL, Vec::new());
    let target = |allow_public_repo: bool| GithubSettings {
        enabled: true,
        repo: "octocat/notes".to_owned(),
        allow_public_repo,
        ..GithubSettings::default()
    };

    let stored = r.exporter.set_settings(target(true)).unwrap();
    assert!(stored.allow_public_repo);
    assert!(
        r.exporter.settings().allow_public_repo,
        "the stored row carries the acknowledgement"
    );
    r.gh.script
        .lock()
        .unwrap()
        .extend([ok(""), ok(PUBLIC_REPO), http_err(404), ok(PUT_OK)]);
    r.exporter
        .push(&r.meeting)
        .expect("acknowledged: the public repo is pushed to");

    r.exporter.set_settings(target(false)).unwrap();
    assert!(!r.exporter.settings().allow_public_repo);
    let before = r.gh.calls().len();
    r.gh.script
        .lock()
        .unwrap()
        .extend([ok(""), ok(PUBLIC_REPO)]);
    assert_eq!(r.exporter.push(&r.meeting), Err(GithubError::RepoIsPublic));
    assert_eq!(
        r.gh.calls().len(),
        before + 2,
        "withdrawn: auth and the repo lookup, then nothing"
    );
}

/// A repository can be made public after it was configured, so the question
/// is asked on every write, the bundle's index and log included.
#[test]
fn a_repository_made_public_after_a_push_refuses_the_next_write() {
    let r = rig(MANUAL, create_script());
    r.exporter.push(&r.meeting).expect("private at first");
    let after_push = r.gh.calls().len();

    r.gh.script
        .lock()
        .unwrap()
        .extend([ok(""), ok(PUBLIC_REPO), ok(""), ok(PUBLIC_REPO)]);
    assert_eq!(
        GithubExport::sync_bundle(&r.exporter),
        Err(GithubError::RepoIsPublic)
    );
    assert_eq!(r.exporter.push(&r.meeting), Err(GithubError::RepoIsPublic));
    assert_eq!(
        r.gh.calls().len(),
        after_push + 4,
        "two preflights, and no write after either"
    );
}

/// A public repository is the target's problem, not any one meeting's: the
/// round stops at the first refusal, nothing is parked, and once the
/// repository is private again the backlog drains on the next poll.
#[test]
fn a_public_repository_stops_the_auto_round_without_parking_meetings() {
    let mut db = library();
    let first = ready_meeting(&mut db, "First", 1_755_734_400_000);
    let second = ready_meeting(&mut db, "Second", 1_755_734_500_000);
    mark_enriched(&mut db, &[&first, &second]);
    store_settings(&mut db, AUTO_SINCE_EPOCH);
    let gh = ScriptedGh::scripted(vec![ok(""), ok(PUBLIC_REPO)]);
    let dir = tempfile::TempDir::new().unwrap();
    let exporter = GithubExporter::new(
        db,
        dir.path().join("sessions"),
        Arc::clone(&gh) as Arc<dyn GhRunner>,
    );

    assert_eq!(exporter.auto_push_pending(), 0);
    assert_eq!(
        gh.calls().len(),
        2,
        "one refusal answers for every meeting in the round"
    );

    gh.script.lock().unwrap().extend(create_script());
    gh.script.lock().unwrap().extend(create_script());
    assert_eq!(
        exporter.auto_push_pending(),
        2,
        "meetings {first} and {second} must not be parked by a public repository"
    );
}

// -------------------------------------------------------------------- auto

const AUTO_SINCE_EPOCH: &str = r#"{"enabled":true,"repo":"octocat/notes","branch":"","path_prefix":"meetings/","mode":"auto","auto_since_ms":1}"#;

#[test]
fn auto_push_pushes_a_ready_meeting_exactly_once() {
    let r = rig(AUTO_SINCE_EPOCH, create_script());
    assert_eq!(r.exporter.auto_push_pending(), 1);
    assert_eq!(r.gh.calls().len(), 4);

    // Nothing new: the receipt is the memory.
    assert_eq!(r.exporter.auto_push_pending(), 0);
    assert_eq!(
        r.gh.calls().len(),
        4,
        "an already-pushed meeting stays pushed"
    );
}

// -------------------------------------------- waiting for enrichment (#76)

/// The race #76 exists to close, from the exporter's side.
///
/// `persist.rs` sets `state = "ready"` six seconds before enrichment even
/// opens the keychain, and the pusher polls that state every sixty seconds. It
/// won a real meeting on 2026-08-25: the file landed in the repo under
/// `untitled-recording-1787677095` while the library row was still being
/// titled, and the receipt pinned that path forever.
///
/// Not fixed by re-sequencing `set_state`: that strands a meeting whose
/// enrichment dies before touching the library, delays the retention clocks
/// that key on `ready`, and mutates a state enum the UI and MCP both read.
#[test]
fn a_meeting_whose_enrichment_has_not_finished_is_not_exported_yet() {
    let mut db = library();
    // Ready, and *not* stamped — the six-second window, exactly.
    ready_meeting(
        &mut db,
        "Untitled recording — 2026-08-25 14:05 UTC",
        1_755_734_400_000,
    );
    store_settings(&mut db, AUTO_SINCE_EPOCH);
    let gh = ScriptedGh::scripted(create_script());
    let dir = tempfile::TempDir::new().unwrap();
    let exporter = GithubExporter::new(
        db,
        dir.path().join("sessions"),
        Arc::clone(&gh) as Arc<dyn GhRunner>,
    );

    assert_eq!(exporter.auto_push_pending(), 0);
    assert!(
        gh.calls().is_empty(),
        "a meeting still being enriched must not reach a process at all"
    );
}

/// And the other side of it: once enrichment has finished, the file lands
/// under the title enrichment gave it, which is what #67 asked for.
#[test]
fn an_enriched_meeting_exports_under_the_title_enrichment_gave_it() {
    let r = rig(AUTO_SINCE_EPOCH, create_script());
    assert_eq!(r.exporter.auto_push_pending(), 1);
    let receipt = r.exporter.receipt_for(&r.meeting).expect("it pushed");
    assert!(
        receipt.path.contains("weekly-standup"),
        "the path must carry the real title's slug, not `untitled-recording`: {}",
        receipt.path
    );
}

/// The valve. Enrichment that never finishes — the daemon was killed mid-pass,
/// or the keychain refused before a stamp could be written — must not hold a
/// meeting back forever. The window is measured from the moment enrichment
/// *began*, because a long meeting spends a title call plus a Call B per chunk
/// inside it and a window anchored at persist time expires mid-run.
#[test]
fn an_enrichment_that_never_finished_exports_once_the_grace_expires() {
    let mut db = library();
    let meeting = ready_meeting(&mut db, "Weekly Standup", 1_755_734_400_000);
    let long_ago = u64::try_from(fotw_store::now_ms()).unwrap_or(0) - 3_600_000;
    stamp_receipts(&mut db, &[(&meeting, long_ago, 0)]); // started, never finished
    store_settings(&mut db, AUTO_SINCE_EPOCH);
    let dir = tempfile::TempDir::new().unwrap();
    let exporter = GithubExporter::new(
        db,
        dir.path().join("sessions"),
        ScriptedGh::scripted(create_script()) as Arc<dyn GhRunner>,
    );

    assert_eq!(
        exporter.auto_push_pending(),
        1,
        "an hour past the start of a pass that never ended, the meeting is owed"
    );
}

/// A library recorded before any stamp existed has no receipts at all, and
/// every one of its meetings is long finished. It must export immediately
/// rather than wait out a grace window for a pass that will never run.
#[test]
fn a_library_from_before_the_stamp_existed_still_exports() {
    let mut db = library();
    let meeting = ready_meeting(&mut db, "Weekly Standup", 1_755_734_400_000);
    backdate(&db, &meeting, fotw_store::now_ms() - 86_400_000);
    store_settings(&mut db, AUTO_SINCE_EPOCH);
    let dir = tempfile::TempDir::new().unwrap();
    let exporter = GithubExporter::new(
        db,
        dir.path().join("sessions"),
        ScriptedGh::scripted(create_script()) as Arc<dyn GhRunner>,
    );

    assert_eq!(exporter.auto_push_pending(), 1);
}

/// The gate is on the *worker*, never on the person. A manual push is a human
/// saying "export this now", and it has never had a state check at all.
#[test]
fn a_manual_push_is_never_held_back_by_the_gate() {
    let mut db = library();
    let meeting = ready_meeting(&mut db, "Weekly Standup", 1_755_734_400_000);
    store_settings(&mut db, MANUAL);
    let dir = tempfile::TempDir::new().unwrap();
    let exporter = GithubExporter::new(
        db,
        dir.path().join("sessions"),
        ScriptedGh::scripted(create_script()) as Arc<dyn GhRunner>,
    );

    assert!(
        exporter.push(&meeting).is_ok(),
        "an unenriched meeting is still the user's to export by hand"
    );
}

#[test]
fn auto_push_skips_meetings_from_before_the_stamp() {
    // The stamp is far in the future of the fixture meeting.
    let late = r#"{"enabled":true,"repo":"octocat/notes","branch":"","path_prefix":"meetings/","mode":"auto","auto_since_ms":9999999999999}"#;
    let r = rig(late, create_script());
    assert_eq!(
        r.exporter.auto_push_pending(),
        0,
        "enabling auto must not export the archive"
    );
    assert!(r.gh.calls().is_empty());
}

/// gh missing, nobody logged in, repo unreachable — none of these are the
/// meeting's fault. Fixing the environment must drain the backlog without a
/// daemon restart, which is the promise `SystemGh` re-resolving per call
/// already makes.
#[test]
fn an_environment_failure_is_retried_and_stops_the_round() {
    let mut db = library();
    let first = ready_meeting(&mut db, "First", 1_755_734_400_000);
    let second = ready_meeting(&mut db, "Second", 1_755_734_500_000);
    mark_enriched(&mut db, &[&first, &second]);
    store_settings(&mut db, AUTO_SINCE_EPOCH);
    let gh = ScriptedGh::scripted(vec![Ok(GhOutput {
        status: 1,
        stdout: String::new(),
        stderr: "You are not logged into any GitHub hosts.".to_owned(),
    })]);
    let dir = tempfile::TempDir::new().unwrap();
    let exporter = GithubExporter::new(
        db,
        dir.path().join("sessions"),
        Arc::clone(&gh) as Arc<dyn GhRunner>,
    );

    assert_eq!(exporter.auto_push_pending(), 0);
    assert_eq!(
        gh.calls().len(),
        1,
        "one failed login answers for every meeting — the round must stop, \
         not repeat the same refusal per meeting"
    );

    // The environment is fixed; the next poll owes both meetings.
    gh.script.lock().unwrap().extend(create_script());
    gh.script.lock().unwrap().extend(create_script());
    assert_eq!(
        exporter.auto_push_pending(),
        2,
        "meetings {first} and {second} must not be parked by an environment failure"
    );
}

/// Auto with no stamp would mean "everything, ever". The guard refusing that
/// is the only thing between a hand-edited settings row and a full-archive
/// export.
#[test]
fn auto_mode_with_no_stamp_pushes_nothing() {
    let stampless = r#"{"enabled":true,"repo":"octocat/notes","branch":"","path_prefix":"meetings/","mode":"auto"}"#;
    let r = rig(stampless, create_script());
    assert_eq!(r.exporter.auto_push_pending(), 0);
    assert!(r.gh.calls().is_empty());
}

/// The backoff gates the *worker*, never the person. A retry pressed in the
/// dashboard is a human saying "try again now", and it must actually try rather
/// than wait out a window it cannot see.
#[test]
fn a_manual_retry_ignores_the_backoff_window() {
    let r = rig(
        AUTO_SINCE_EPOCH,
        vec![ok(""), ok(PRIVATE_REPO), http_err(404), http_err(422)],
    );
    assert_eq!(
        r.exporter.auto_push_pending(),
        0,
        "the meeting is now waiting out a backoff"
    );

    r.gh.script.lock().unwrap().extend(create_script());
    let receipt = r
        .exporter
        .push(&r.meeting)
        .expect("a retry by hand does not wait for the window");
    assert_eq!(receipt.repo, "octocat/notes");
    assert_eq!(
        r.exporter.sync_status(&r.meeting).state,
        GithubSyncState::Synced,
        "and the meeting stops reporting a failure it has recovered from"
    );
}

/// A `gh` that answers the create sequence forever, for tests whose point is
/// volume rather than the exact exchange.
#[derive(Debug, Default)]
struct TirelessGh {
    calls: Mutex<usize>,
}

impl TirelessGh {
    /// How many invocations it has answered. A push of a meeting with no
    /// companion files is exactly four, so this counts pushes times four —
    /// which is how a test proves nothing was pushed twice.
    fn count(&self) -> usize {
        *self.calls.lock().unwrap()
    }
}

impl GhRunner for TirelessGh {
    fn run(&self, _args: &[String], _stdin: Option<&[u8]>) -> Result<GhOutput, String> {
        let mut n = self.calls.lock().unwrap();
        *n += 1;
        match (*n - 1) % 4 {
            1 => ok(PRIVATE_REPO),
            2 => http_err(404),
            _ => ok(PUT_OK),
        }
    }
}

// ------------------------------------------- the whole library, and the cap

/// Auto, with the stamp far in the future of every fixture meeting, plus the
/// whole-library switch: what the owner turns on to publish an archive that was
/// recorded before auto was ever enabled.
const AUTO_WHOLE_LIBRARY: &str = r#"{"enabled":true,"repo":"octocat/notes","branch":"","path_prefix":"meetings/","mode":"auto","auto_since_ms":9999999999999,"sync_whole_library":true}"#;

/// The same stamp in the future, and **no** whole-library key at all — the
/// shape of every settings row stored before #112.
const AUTO_STAMP_IN_FUTURE: &str = r#"{"enabled":true,"repo":"octocat/notes","branch":"","path_prefix":"meetings/","mode":"auto","auto_since_ms":9999999999999}"#;

/// `n` finished, enriched meetings, oldest first in start order, and a `gh`
/// that answers the create sequence forever.
fn backfill_rig(
    n: usize,
    settings_json: &str,
) -> (
    GithubExporter,
    Arc<TirelessGh>,
    Vec<String>,
    tempfile::TempDir,
) {
    let mut db = library();
    let ids: Vec<String> = (0..n)
        .map(|i| {
            ready_meeting(
                &mut db,
                &format!("m{i}"),
                1_700_000_000_000 + i64::try_from(i).unwrap_or(0) * 1_000,
            )
        })
        .collect();
    // One write for all of them: the map is a single settings row, and stamping
    // it per meeting would be n read-modify-writes of a growing JSON object.
    mark_enriched(&mut db, &ids.iter().map(String::as_str).collect::<Vec<_>>());
    store_settings(&mut db, settings_json);
    let gh = Arc::new(TirelessGh::default());
    let dir = tempfile::TempDir::new().unwrap();
    let exporter = GithubExporter::new(
        db,
        dir.path().join("sessions"),
        Arc::clone(&gh) as Arc<dyn GhRunner>,
    );
    (exporter, gh, ids, dir)
}

/// A4. The default, and the promise that has to survive this whole issue:
/// without the new switch, auto is still bounded by the stamp, so upgrading
/// never publishes an archive.
#[test]
fn a_settings_row_without_the_whole_library_switch_still_bounds_auto_by_the_stamp() {
    let (exporter, gh, ids, _dir) = backfill_rig(3, AUTO_STAMP_IN_FUTURE);
    assert_eq!(
        exporter.auto_push_pending(),
        0,
        "enabling auto must never export the archive"
    );
    assert_eq!(gh.count(), 0, "and must not reach a process at all");
    for id in &ids {
        assert!(exporter.receipt_for(id).is_none());
    }
}

/// A5. The switch on: every ready meeting is owed, stamp or no stamp.
#[test]
fn the_whole_library_switch_owes_meetings_from_before_the_stamp() {
    let (exporter, gh, ids, _dir) = backfill_rig(3, AUTO_WHOLE_LIBRARY);
    assert_eq!(exporter.auto_push_pending(), 3);
    assert_eq!(gh.count(), 3 * 4, "auth, repo, probe and PUT apiece");
    for id in &ids {
        assert!(
            exporter.receipt_for(id).is_some(),
            "every meeting in the library is owed, not only the ones after the stamp"
        );
    }
}

/// A5, the whole of it: oldest first, ten at a time, the remainder on later
/// rounds, nothing skipped and nothing pushed twice.
///
/// Oldest first because a backfill that took the newest first would leave the
/// oldest meetings for last and, on a library that keeps recording, possibly
/// forever — the same starvation the enrichment backfill avoids.
#[test]
fn a_backfill_takes_the_oldest_first_ten_a_round_and_finishes_on_later_rounds() {
    let (exporter, gh, ids, _dir) = backfill_rig(25, AUTO_WHOLE_LIBRARY);

    assert_eq!(
        exporter.auto_push_pending(),
        10,
        "the round stops at the cap"
    );
    for (i, id) in ids.iter().enumerate() {
        assert_eq!(
            exporter.receipt_for(id).is_some(),
            i < 10,
            "meeting {i} is in the wrong round: the ten oldest go first"
        );
    }

    assert_eq!(exporter.auto_push_pending(), 10);
    assert_eq!(
        exporter.auto_push_pending(),
        5,
        "the remainder, and no more"
    );
    assert_eq!(
        exporter.auto_push_pending(),
        0,
        "a drained backlog owes nothing"
    );

    for (i, id) in ids.iter().enumerate() {
        assert!(
            exporter.receipt_for(id).is_some(),
            "meeting {i} was skipped by the backfill"
        );
    }
    assert_eq!(
        gh.count(),
        25 * 4,
        "twenty-five pushes and not one repeat: a second push of a meeting \
         would be four more calls"
    );
}

/// The cap is the round's, not the backfill's: a busy library that has been in
/// auto mode all along must not send fifty meetings in one minute either.
#[test]
fn the_cap_applies_to_an_ordinary_auto_round_too() {
    let (exporter, _gh, ids, _dir) = backfill_rig(12, AUTO_SINCE_EPOCH);
    assert_eq!(exporter.auto_push_pending(), 10);
    assert_eq!(exporter.auto_push_pending(), 2);
    assert_eq!(exporter.auto_push_pending(), 0);
    for id in &ids {
        assert!(exporter.receipt_for(id).is_some());
    }
}

// --------------------------------------------------- backoff, not a restart

/// A6. The failure that used to need a daemon restart — or the button that no
/// longer exists — becomes eligible again on its own.
#[test]
fn a_failed_push_becomes_eligible_again_after_backoff_with_no_restart() {
    let mut db = library();
    let meeting = enriched_meeting(&mut db, "Weekly Standup", 1_755_734_400_000);
    store_settings(&mut db, AUTO_SINCE_EPOCH);
    // The PUT itself is refused — something about *this* meeting.
    let gh = ScriptedGh::scripted(vec![ok(""), ok(PRIVATE_REPO), http_err(404), http_err(422)]);
    let dir = tempfile::TempDir::new().unwrap();
    // A zero-length first window, so the next round is "after the backoff".
    let exporter = GithubExporter::with_retry_schedule(
        db,
        dir.path().join("sessions"),
        Arc::clone(&gh) as Arc<dyn GhRunner>,
        vec![0],
    );

    assert_eq!(exporter.auto_push_pending(), 0, "the PUT was refused");
    let after_failure = gh.calls().len();
    assert_eq!(after_failure, 4);

    gh.script.lock().unwrap().extend(create_script());
    assert_eq!(
        exporter.auto_push_pending(),
        1,
        "the same exporter, the same process, the next round"
    );
    assert!(exporter.receipt_for(&meeting).is_some());
}

/// The other half of A6, and the reason the window exists at all: between the
/// failure and the retry the worker leaves the meeting alone, so a meeting that
/// keeps failing does not spend a `gh` invocation every sixty seconds.
#[test]
fn a_failed_push_is_left_alone_until_its_backoff_expires() {
    let r = rig(
        AUTO_SINCE_EPOCH,
        vec![ok(""), ok(PRIVATE_REPO), http_err(404), http_err(422)],
    );
    assert_eq!(r.exporter.auto_push_pending(), 0);
    let after_first = r.gh.calls().len();
    assert_eq!(after_first, 4);

    // The default schedule's first window is five minutes, so the next several
    // rounds have nothing to do.
    for _ in 0..3 {
        assert_eq!(r.exporter.auto_push_pending(), 0);
    }
    assert_eq!(
        r.gh.calls().len(),
        after_first,
        "a meeting inside its backoff window must not reach gh at all"
    );
}

// ---------------------------------------------- the state a meeting reports

/// A2, from the daemon's side: one state per meeting, and the facts that state
/// has. This is what the dashboard renders instead of a push button.
#[test]
fn a_meeting_reports_never_then_synced_then_changed_then_failed() {
    let dir = tempfile::TempDir::new().unwrap();
    let path = dir.path().join("library.db");
    let key = DbKey::from_bytes([0x01; 32]);
    let mut writer = Db::open(&path, &key).unwrap();
    let id = enriched_meeting(&mut writer, "Planning", 1_755_734_400_000);
    store_settings(&mut writer, AUTO_SINCE_EPOCH);
    let gh = ScriptedGh::scripted(create_script());
    let exporter = GithubExporter::new(
        Db::open(&path, &key).unwrap(),
        dir.path().join("sessions"),
        Arc::clone(&gh) as Arc<dyn GhRunner>,
    );

    let never = exporter.sync_status(&id);
    assert_eq!(never.state, GithubSyncState::Never);
    assert!(never.pushed_at_ms.is_none());
    assert!(never.error.is_none());

    assert_eq!(exporter.auto_push_pending(), 1);
    let synced = exporter.sync_status(&id);
    assert_eq!(synced.state, GithubSyncState::Synced);
    assert_eq!(synced.repo.as_deref(), Some("octocat/notes"));
    assert!(
        synced.pushed_at_ms.unwrap_or(0) > 0,
        "a synced meeting says when"
    );
    assert!(synced.error.is_none());

    // A7's state, from the reader's side: a new summary version means the copy
    // in the repository is older than the library's.
    writer
        .meetings()
        .insert_summary(
            &id,
            fotw_store::NewSummary::new("dev-1", "test", "model", "hash", "# Summary v1"),
        )
        .unwrap();
    let changed = exporter.sync_status(&id);
    assert_eq!(changed.state, GithubSyncState::Changed);
    assert!(
        changed.pushed_at_ms.unwrap_or(0) > 0,
        "it still says when the older copy landed"
    );

    // And a failed attempt reports itself, with the reason and the retry time.
    gh.script
        .lock()
        .unwrap()
        .extend([ok(""), ok(PRIVATE_REPO), http_err(404), http_err(422)]);
    assert_eq!(exporter.auto_push_pending(), 0);
    let failed = exporter.sync_status(&id);
    assert_eq!(failed.state, GithubSyncState::Failed);
    assert!(
        failed.error.unwrap_or_default().contains("422"),
        "the reason is on screen, not only in the log"
    );
    assert!(
        failed.retry_at_ms.unwrap_or(0) > 0,
        "and when the worker will try again by itself"
    );
}

/// A switched-off target says nothing about a meeting, rather than claiming it
/// has never been synced — the UI draws no section at all for this.
#[test]
fn a_disabled_target_reports_no_state_for_any_meeting() {
    let disabled = r#"{"enabled":false,"repo":"octocat/notes","branch":"","path_prefix":"meetings/","mode":"manual"}"#;
    let r = rig(disabled, Vec::new());
    assert_eq!(
        r.exporter.sync_status(&r.meeting).state,
        GithubSyncState::Off
    );
    assert!(r.gh.calls().is_empty(), "a state is read, never fetched");
}

/// The state is bookkeeping, not a network call: asking must never spawn `gh`,
/// because the dashboard asks once per meeting somebody opens.
#[test]
fn reading_a_sync_state_contacts_nothing() {
    let r = rig(AUTO_SINCE_EPOCH, create_script());
    for _ in 0..5 {
        let _ = r.exporter.sync_status(&r.meeting);
    }
    assert!(r.gh.calls().is_empty());
    // And an id that names nothing is "never synced", not an error: a route
    // that distinguished the two would confirm a guessed id (ING-09).
    assert_eq!(
        r.exporter
            .sync_status("01890000-0000-7000-8000-000000000000")
            .state,
        GithubSyncState::Never
    );
}

// ------------------------------------------------ A8 on the new paths (#112)

/// A8. The private-repository refusal is not something the backfill or the
/// retry can route around: both go through the same preflight, and both write
/// nothing.
#[test]
fn a_public_repository_is_refused_on_a_backfill_and_on_a_retry() {
    // The backfill: the switch is on, the repository answers public.
    let mut db = library();
    let ids: Vec<String> = (0..3)
        .map(|i| ready_meeting(&mut db, &format!("m{i}"), 1_700_000_000_000 + i))
        .collect();
    mark_enriched(&mut db, &ids.iter().map(String::as_str).collect::<Vec<_>>());
    store_settings(&mut db, AUTO_WHOLE_LIBRARY);
    let gh = ScriptedGh::scripted(vec![ok(""), ok(PUBLIC_REPO)]);
    let dir = tempfile::TempDir::new().unwrap();
    let exporter = GithubExporter::new(
        db,
        dir.path().join("sessions"),
        Arc::clone(&gh) as Arc<dyn GhRunner>,
    );

    assert_eq!(exporter.auto_push_pending(), 0);
    assert_eq!(
        gh.calls().len(),
        2,
        "one refusal answers for every meeting in the round"
    );
    for id in &ids {
        assert!(
            exporter.receipt_for(id).is_none(),
            "a whole-library backfill must not publish to a public repository"
        );
    }
    assert!(
        !dir.path().join("audit.jsonl").exists(),
        "nothing left the machine, so there is no egress to record"
    );

    // The retry: a meeting whose push failed, tried again by hand against a
    // repository that has since been made public.
    let r = rig(
        MANUAL,
        vec![ok(""), ok(PRIVATE_REPO), http_err(404), http_err(422)],
    );
    assert!(r.exporter.push(&r.meeting).is_err());
    let before = r.gh.calls().len();
    r.gh.script
        .lock()
        .unwrap()
        .extend([ok(""), ok(PUBLIC_REPO)]);
    assert_eq!(
        r.exporter.push(&r.meeting),
        Err(GithubError::RepoIsPublic),
        "a retry is a push, and a push asks about the repository every time"
    );
    assert_eq!(
        r.gh.calls().len(),
        before + 2,
        "auth and the lookup, no write"
    );
}

/// One `list` page is 200 meetings. A backlog deeper than that must still
/// drain — the busiest imaginable library must not silently strand its oldest
/// owed meeting.
///
/// Sharper since #112 than it was before it: the round takes the ten *oldest*
/// owed meetings, and on a 201-meeting library those are exactly the ones a
/// single page of a newest-first listing cannot see.
#[test]
fn auto_push_reaches_meetings_beyond_the_first_page() {
    let (exporter, gh, ids, _dir) = backfill_rig(201, AUTO_SINCE_EPOCH);
    assert_eq!(exporter.auto_push_pending(), 10);
    assert!(
        exporter.receipt_for(&ids[0]).is_some(),
        "the oldest meeting sits at offset 200 of a newest-first listing, so a \
         pusher that read one page would have stranded it forever"
    );
    assert_eq!(gh.count(), 10 * 4, "ten pushes, four calls apiece");
}

// ------------------------------------- the scope the state has to know (#112)

/// F1. `auto_push_pending` bounds what it owes by three things — `mode`, the
/// stamp, and `sync_whole_library` — and the state a meeting reports used to
/// consult none of them. So a meeting the worker will never touch said exactly
/// what a meeting about to be pushed says, and the dashboard turned that into a
/// promise the daemon does not keep.
///
/// Both cases are live in the library that reported the issue: meetings recorded
/// before the stamp, and every meeting the moment auto is switched off.
#[test]
fn the_state_says_whether_any_automatic_pass_will_sync_the_meeting() {
    let scheduled = |settings: &str| {
        let r = rig(settings, Vec::new());
        let status = r.exporter.sync_status(&r.meeting);
        assert_eq!(status.state, GithubSyncState::Never, "for {settings}");
        assert!(r.gh.calls().is_empty(), "a state is read, never fetched");
        status.scheduled
    };

    assert!(
        scheduled(AUTO_SINCE_EPOCH),
        "auto, and the meeting started after the stamp: the worker owes it"
    );
    assert!(
        scheduled(AUTO_WHOLE_LIBRARY),
        "the whole-library switch owes every meeting, stamp or no stamp"
    );
    assert!(
        !scheduled(MANUAL),
        "manual mode pushes nothing on its own, so nothing is coming for this \
         meeting and the pane must not imply that something is"
    );
    assert!(
        !scheduled(AUTO_STAMP_IN_FUTURE),
        "a meeting recorded before the stamp is never picked up by a pass"
    );
    let stampless = r#"{"enabled":true,"repo":"octocat/notes","branch":"","path_prefix":"meetings/","mode":"auto"}"#;
    assert!(
        !scheduled(stampless),
        "auto with no stamp pushes nothing at all — the guard against \
         `everything, ever` — so no meeting is waiting on a pass"
    );
}

/// ING-09 on the new field. A meeting id that names nothing must stay
/// indistinguishable from a real one, so it answers the scope question the way
/// some real meeting in the same library does: in scope wherever auto owes
/// anything, out of scope where auto owes nothing at all.
#[test]
fn an_id_that_names_nothing_reports_a_scope_a_real_meeting_could_have() {
    let unknown = "01890000-0000-7000-8000-000000000000";

    let r = rig(AUTO_SINCE_EPOCH, Vec::new());
    assert!(
        r.exporter.sync_status(unknown).scheduled,
        "indistinguishable from a meeting recorded a minute ago"
    );

    let r = rig(MANUAL, Vec::new());
    assert!(
        !r.exporter.sync_status(unknown).scheduled,
        "and from every meeting in a library that only pushes by hand"
    );
}

/// F2. `retry_at_ms` is the pane's only authority for "the daemon will try again
/// on its own". In manual mode nobody will: `auto_push_pending` returns before
/// it looks at a single meeting.
#[test]
fn only_a_failure_the_worker_will_retry_carries_a_retry_time() {
    // Auto, in scope: the round failed this meeting and will have another go
    // once the window expires.
    let r = rig(
        AUTO_SINCE_EPOCH,
        vec![ok(""), ok(PRIVATE_REPO), http_err(404), http_err(422)],
    );
    assert_eq!(r.exporter.auto_push_pending(), 0);
    let failed = r.exporter.sync_status(&r.meeting);
    assert_eq!(failed.state, GithubSyncState::Failed);
    assert!(failed.scheduled);
    assert!(
        failed.retry_at_ms.unwrap_or(0) > 0,
        "the worker owes this meeting, so the line may say it will try again"
    );

    // Manual: the same failure, and nothing will ever retry it.
    let r = rig(
        MANUAL,
        vec![ok(""), ok(PRIVATE_REPO), http_err(404), http_err(422)],
    );
    assert!(r.exporter.push(&r.meeting).is_err());
    let failed = r.exporter.sync_status(&r.meeting);
    assert_eq!(failed.state, GithubSyncState::Failed);
    assert!(failed.error.is_some(), "the reason is still reported");
    assert_eq!(
        failed.retry_at_ms, None,
        "manual mode retries nothing on its own, and promising otherwise is \
         the same lie as a button with nothing to do"
    );
}

/// A push by hand that failed used to update nothing at all — `push` never
/// recorded the failure — so the pane went on saying "not synced to GitHub yet",
/// and a second, different failure still showed the first one's reason.
#[test]
fn a_push_by_hand_that_failed_is_reported_with_the_reason_it_failed_for() {
    let r = rig(MANUAL, create_script());
    r.exporter.push(&r.meeting).expect("the first push lands");
    let synced = r.exporter.sync_status(&r.meeting);
    assert_eq!(synced.state, GithubSyncState::Synced);
    let landed_at = synced.pushed_at_ms.expect("a synced meeting says when");

    r.gh.script
        .lock()
        .unwrap()
        .extend([ok(""), ok(PRIVATE_REPO), ok("oldsha42"), http_err(422)]);
    assert!(r.exporter.push(&r.meeting).is_err());
    let failed = r.exporter.sync_status(&r.meeting);
    assert_eq!(failed.state, GithubSyncState::Failed);
    assert!(
        failed.error.unwrap_or_default().contains("422"),
        "the reason the newest attempt gave, rather than silence"
    );
    assert_eq!(
        failed.pushed_at_ms,
        Some(landed_at),
        "a meeting that synced before and failed on a later change must not \
         read as one that was never synced"
    );

    r.gh.script
        .lock()
        .unwrap()
        .extend([ok(""), ok(PRIVATE_REPO), ok("oldsha42"), http_err(500)]);
    assert!(r.exporter.push(&r.meeting).is_err());
    assert!(
        r.exporter
            .sync_status(&r.meeting)
            .error
            .unwrap_or_default()
            .contains("500"),
        "a second, different failure must not keep showing the first one's reason"
    );
}

/// F4. An environment-wide refusal — no gh, no login, the repository gone or
/// public — stops the round and was recorded nowhere the state could see it, so
/// every meeting said "not synced to GitHub yet" forever while `fotwd.log` alone
/// knew why.
#[test]
fn an_environment_wide_refusal_is_reported_on_the_meetings_it_blocks() {
    let mut db = library();
    let synced = ready_meeting(&mut db, "Already there", 1_755_734_400_000);
    let owed = ready_meeting(&mut db, "Still owed", 1_755_734_500_000);
    mark_enriched(&mut db, &[&synced, &owed]);
    store_settings(&mut db, AUTO_SINCE_EPOCH);
    let gh = ScriptedGh::scripted(create_script());
    let dir = tempfile::TempDir::new().unwrap();
    let exporter = GithubExporter::new(
        db,
        dir.path().join("sessions"),
        Arc::clone(&gh) as Arc<dyn GhRunner>,
    );
    exporter
        .push(&synced)
        .expect("one meeting is already in the repository");

    // And now nobody is logged in: the round refuses before it writes anything.
    gh.script.lock().unwrap().push_back(Ok(GhOutput {
        status: 1,
        stdout: String::new(),
        stderr: "You are not logged into any GitHub hosts.".to_owned(),
    }));
    assert_eq!(exporter.auto_push_pending(), 0);

    let blocked = exporter.sync_status(&owed);
    assert_eq!(
        blocked.state,
        GithubSyncState::Never,
        "the meeting is still unpushed; what changed is that we can say why"
    );
    assert_eq!(
        blocked.blocked.as_deref(),
        Some("gh_not_authenticated"),
        "the same stable code the dashboard's error table is keyed by"
    );
    assert!(
        blocked.blocked_at_ms.unwrap_or(0) > 0,
        "and when it was last tried"
    );
    assert_eq!(
        blocked.retry_at_ms, None,
        "no meeting enters a retry window for a failure that is not its own"
    );
    assert_eq!(
        exporter.sync_status(&synced).blocked,
        None,
        "a meeting the worker does not owe is not waiting on anything"
    );

    // Fixed: the first push that lands clears it.
    gh.script.lock().unwrap().extend(create_script());
    assert_eq!(exporter.auto_push_pending(), 1);
    assert_eq!(
        exporter.sync_status(&owed).blocked,
        None,
        "a stall that has been pushed through is over"
    );
}

/// A `gh` that stops inside its first invocation until it is released, so a
/// second push can collide with a first that is genuinely in flight.
struct BlockingGh {
    calls: Mutex<usize>,
    entered: Mutex<Option<std::sync::mpsc::Sender<()>>>,
    release: Mutex<std::sync::mpsc::Receiver<()>>,
}

impl GhRunner for BlockingGh {
    fn run(&self, _args: &[String], _stdin: Option<&[u8]>) -> Result<GhOutput, String> {
        let n = {
            let mut calls = self.calls.lock().unwrap();
            *calls += 1;
            *calls
        };
        if n == 1 {
            if let Some(tx) = self.entered.lock().unwrap().take() {
                let _ = tx.send(());
            }
            let _ = self.release.lock().unwrap().recv();
        }
        match (n - 1) % 4 {
            1 => ok(PRIVATE_REPO),
            2 => http_err(404),
            _ => ok(PUT_OK),
        }
    }
}

/// The in-flight claim exists so the worker and a person cannot commit one
/// meeting twice. Its refusal is not a failure *of the meeting*: the push it
/// collided with is still running, and will land. Parking the meeting for five
/// minutes over it — and showing "this meeting did not sync" while the push that
/// did sync it was in flight — is the opposite of what the claim is for.
#[test]
fn a_push_refused_because_another_is_already_running_parks_nothing() {
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let gh = Arc::new(BlockingGh {
        calls: Mutex::new(0),
        entered: Mutex::new(Some(entered_tx)),
        release: Mutex::new(release_rx),
    });

    let mut db = library();
    let meeting = enriched_meeting(&mut db, "Weekly Standup", 1_755_734_400_000);
    store_settings(&mut db, AUTO_SINCE_EPOCH);
    let dir = tempfile::TempDir::new().unwrap();
    let exporter = Arc::new(GithubExporter::new(
        db,
        dir.path().join("sessions"),
        Arc::clone(&gh) as Arc<dyn GhRunner>,
    ));

    // A push from the dashboard, stopped inside its first gh call.
    let by_hand = {
        let exporter = Arc::clone(&exporter);
        let id = meeting.clone();
        std::thread::spawn(move || exporter.push(&id))
    };
    entered_rx.recv().expect("the push by hand reached gh");

    // The worker's round comes round while that push is still in flight, and is
    // refused by the claim.
    assert_eq!(exporter.auto_push_pending(), 0);
    release_tx.send(()).unwrap();
    by_hand
        .join()
        .unwrap()
        .expect("the push that held the claim lands");

    let status = exporter.sync_status(&meeting);
    assert_eq!(
        status.state,
        GithubSyncState::Synced,
        "the push that landed is the state of this meeting: {status:?}"
    );
    assert!(
        status.error.is_none(),
        "nothing was wrong with this meeting"
    );
}

/// The retry table used to live only in memory, so a daemon restart turned a
/// failed meeting back into "not synced to GitHub yet" with the reason nowhere
/// on screen — the same silence #112 exists to end. It is written beside the
/// push receipts instead, which also means a restart loop cannot walk around the
/// backoff window and hammer GitHub once a minute.
#[test]
fn a_failed_meeting_still_reports_its_reason_after_a_restart() {
    let dir = tempfile::TempDir::new().unwrap();
    let path = dir.path().join("library.db");
    let key = DbKey::from_bytes([0x01; 32]);
    let mut writer = Db::open(&path, &key).unwrap();
    let id = enriched_meeting(&mut writer, "Planning", 1_755_734_400_000);
    store_settings(&mut writer, AUTO_SINCE_EPOCH);
    drop(writer);

    let before = GithubExporter::new(
        Db::open(&path, &key).unwrap(),
        dir.path().join("sessions"),
        ScriptedGh::scripted(vec![ok(""), ok(PRIVATE_REPO), http_err(404), http_err(422)])
            as Arc<dyn GhRunner>,
    );
    assert_eq!(before.auto_push_pending(), 0, "the PUT was refused");
    let failed = before.sync_status(&id);
    assert_eq!(failed.state, GithubSyncState::Failed);
    drop(before);

    // A new daemon over the same library: the same answer, not a shrug.
    let after = GithubExporter::new(
        Db::open(&path, &key).unwrap(),
        dir.path().join("sessions"),
        ScriptedGh::scripted(Vec::new()) as Arc<dyn GhRunner>,
    );
    let restarted = after.sync_status(&id);
    assert_eq!(
        restarted.state,
        GithubSyncState::Failed,
        "a restart is not a recovery"
    );
    assert_eq!(restarted.error, failed.error, "and it still says why");
    assert_eq!(
        restarted.retry_at_ms, failed.retry_at_ms,
        "including the window it is already waiting out"
    );
}

#[test]
fn manual_mode_never_pushes_on_its_own() {
    let r = rig(MANUAL, create_script());
    assert_eq!(r.exporter.auto_push_pending(), 0);
    assert!(r.gh.calls().is_empty());
}

// -------------------------------------------------------------------- repos

/// The settings form's picker: one `gh api` call, only repos this login can
/// push to that are not public, most recently active first — the order GitHub
/// already answers in.
///
/// The filter runs inside gh's own jq, so a scripted gh can only pin the
/// expression. It is the preflight's rule (`private` true, `visibility` not
/// `public`), so the picker never offers a repository a push would refuse.
#[test]
fn the_repo_picker_asks_gh_for_pushable_repos_that_are_not_public() {
    let r = rig(MANUAL, vec![ok(r#"["octocat/notes","work-org/minutes"]"#)]);
    let repos = r.exporter.repos().expect("the scripted listing answers");
    assert_eq!(repos, ["octocat/notes", "work-org/minutes"]);

    let calls = r.gh.calls();
    assert_eq!(calls.len(), 1, "one subprocess, no preflight ceremony");
    assert_eq!(
        calls[0].0,
        [
            "api",
            "user/repos?per_page=100&sort=pushed",
            "--jq",
            r#"[.[] | select(.permissions.push and .private == true and .visibility != "public") | .full_name]"#
        ]
    );
}

#[test]
fn the_repo_picker_maps_failures_like_a_push_does() {
    let r = rig(MANUAL, vec![Err("No such file or directory".to_owned())]);
    assert_eq!(r.exporter.repos(), Err(GithubError::GhMissing));

    let r = rig(MANUAL, vec![http_err(401)]);
    assert_eq!(r.exporter.repos(), Err(GithubError::NotAuthenticated));

    // Garbage stdout is a Failed, never a panic and never an empty success.
    let r = rig(MANUAL, vec![ok("not json")]);
    assert!(matches!(r.exporter.repos(), Err(GithubError::Failed(_))));
}

// -------------------------------------------------------------- OKF bundle

/// The six-call sync sequence: preflight (auth, repo) then create index.md and
/// log.md (each a probe + PUT).
fn sync_script() -> Vec<Result<GhOutput, String>> {
    vec![
        ok(""),
        ok(PRIVATE_REPO),
        http_err(404),
        ok(PUT_OK),
        http_err(404),
        ok(PUT_OK),
    ]
}

#[test]
fn sync_bundle_commits_an_okf_index_and_log() {
    let r = rig(MANUAL, create_script());
    // A push first, so there is a receipt to index.
    r.exporter.push(&r.meeting).unwrap();
    let after_push = r.gh.calls().len();

    r.gh.script.lock().unwrap().extend(sync_script());
    GithubExport::sync_bundle(&r.exporter).expect("the scripted sync lands");

    let calls = r.gh.calls();
    assert_eq!(calls.len(), after_push + 6, "auth+repo, then index and log");

    // index.md — OKF listing with a relative, dated link to the meeting.
    let index_put = &calls[after_push + 3];
    assert_eq!(
        index_put.0,
        [
            "api",
            "-X",
            "PUT",
            "repos/octocat/notes/contents/meetings/index.md",
            "--input",
            "-"
        ]
    );
    let body: serde_json::Value = serde_json::from_slice(index_put.1.as_deref().unwrap()).unwrap();
    let index_md =
        String::from_utf8(B64.decode(body["content"].as_str().unwrap()).unwrap()).unwrap();
    assert!(
        index_md.contains("okf_version"),
        "OKF frontmatter: {index_md}"
    );
    assert!(
        index_md.contains("[Weekly Standup](./2025-08-21-weekly-standup-"),
        "relative dated link missing: {index_md}"
    );

    // log.md — a change-history entry under an ISO date heading.
    let log_put = &calls[after_push + 5];
    assert_eq!(log_put.0[3], "repos/octocat/notes/contents/meetings/log.md");
    let lbody: serde_json::Value = serde_json::from_slice(log_put.1.as_deref().unwrap()).unwrap();
    let log_md =
        String::from_utf8(B64.decode(lbody["content"].as_str().unwrap()).unwrap()).unwrap();
    assert!(log_md.contains("# Change log"));
    assert!(log_md.contains("- Added [Weekly Standup](./2025-08-21-weekly-standup-"));
}

#[test]
fn sync_bundle_with_nothing_pushed_contacts_no_gh() {
    // Enabled, but no receipts yet: there is no bundle to write.
    let r = rig(MANUAL, sync_script());
    GithubExport::sync_bundle(&r.exporter).expect("a no-op is not a failure");
    assert!(
        r.gh.calls().is_empty(),
        "nothing to index, nothing to spawn"
    );
}

#[test]
fn sync_bundle_is_refused_when_export_is_disabled() {
    let disabled = r#"{"enabled":false,"repo":"octocat/notes","branch":"","path_prefix":"meetings/","mode":"manual"}"#;
    let r = rig(disabled, sync_script());
    assert_eq!(
        GithubExport::sync_bundle(&r.exporter),
        Err(GithubError::Disabled)
    );
    assert!(r.gh.calls().is_empty());
}

#[test]
fn companion_files_sync_latest_versions_without_republishing_unchanged_drafts() {
    let dir = tempfile::TempDir::new().unwrap();
    let path = dir.path().join("library.db");
    let key = DbKey::from_bytes([0x01; 32]);
    let mut writer = Db::open(&path, &key).unwrap();
    let id = enriched_meeting(&mut writer, "Planning", 1_755_734_400_000);
    store_settings(&mut writer, AUTO_SINCE_EPOCH);
    writer
        .meetings()
        .insert_summary(
            &id,
            fotw_store::NewSummary::new("dev-1", "test", "model", "hash", "# Summary v1"),
        )
        .unwrap();
    let mut draft = fotw_web::documents::SharingDocument {
        speech_origin_ms: Some(0),
        title: "Brief".into(),
        name_corrections: Vec::new(),
        purpose: "Plan".into(),
        audience: "Team".into(),
        markdown: "# Saved brief v1".into(),
        review_notes: vec!["PRIVATE REVIEW".into()],
        excerpts: vec![],
        source_segments: 1,
        started_at_ms: 1_755_734_400_000,
    };
    writer
        .save_sharing_document(&id, 0, &serde_json::to_string(&draft).unwrap())
        .unwrap();
    let batch = || {
        let mut steps = create_script();
        steps.extend([http_err(404), ok(PUT_OK), http_err(404), ok(PUT_OK)]);
        steps
    };
    let gh = ScriptedGh::scripted(batch());
    let exporter = GithubExporter::new(
        Db::open(&path, &key).unwrap(),
        dir.path().join("sessions"),
        gh.clone(),
    );
    assert_eq!(exporter.auto_push_pending(), 1);
    let calls = gh.calls();
    let puts: Vec<_> = calls
        .iter()
        .filter(|(args, _)| args.iter().any(|a| a == "PUT"))
        .collect();
    assert_eq!(puts.len(), 3);
    assert!(puts[1].0.iter().any(|a| a.ends_with(".summary.md")));
    assert!(puts[2].0.iter().any(|a| a.ends_with(".document.md")));
    let body: serde_json::Value = serde_json::from_slice(puts[2].1.as_ref().unwrap()).unwrap();
    let content =
        String::from_utf8(B64.decode(body["content"].as_str().unwrap()).unwrap()).unwrap();
    assert_eq!(content, "# Saved brief v1");
    assert!(!content.contains("PRIVATE REVIEW"));
    assert_eq!(exporter.auto_push_pending(), 0);
    assert_eq!(gh.calls().len(), calls.len());

    draft.markdown = "# Corrected brief v2".into();
    writer
        .save_sharing_document(&id, 1, &serde_json::to_string(&draft).unwrap())
        .unwrap();
    gh.script.lock().unwrap().extend(batch());
    assert_eq!(exporter.auto_push_pending(), 1, "saved edits synchronize");
    assert_eq!(exporter.auto_push_pending(), 0);

    writer
        .meetings()
        .insert_summary(
            &id,
            fotw_store::NewSummary::new("dev-1", "test", "model", "hash", "# Summary v2"),
        )
        .unwrap();
    gh.script.lock().unwrap().extend(batch());
    assert_eq!(
        exporter.auto_push_pending(),
        1,
        "new summary versions synchronize"
    );
    assert_eq!(exporter.auto_push_pending(), 0);

    // A companion failure must not claim the new version landed. A retry by
    // hand remains possible, and the worker waits out a backoff window instead
    // of hammering GitHub once a minute (#112).
    draft.markdown = "# Corrected brief v3".into();
    writer
        .save_sharing_document(&id, 2, &serde_json::to_string(&draft).unwrap())
        .unwrap();
    let mut failed = create_script();
    failed.push(http_err(500));
    gh.script.lock().unwrap().extend(failed);
    assert_eq!(exporter.auto_push_pending(), 0);
    let failed_count = gh.calls().len();
    assert_eq!(exporter.auto_push_pending(), 0);
    assert_eq!(gh.calls().len(), failed_count);
    gh.script.lock().unwrap().extend(batch());
    exporter.push(&id).unwrap();
    draft.markdown = "# Corrected brief v4".into();
    writer
        .save_sharing_document(&id, 3, &serde_json::to_string(&draft).unwrap())
        .unwrap();
    gh.script.lock().unwrap().extend(batch());
    assert_eq!(
        exporter.auto_push_pending(),
        1,
        "successful retry un-parks future edits"
    );
}

#[test]
fn a_branch_conflict_reprobes_and_retries_without_looping_forever() {
    let mut script = create_script();
    script.pop();
    script.extend([http_err(409), ok("new-blob-sha"), ok(PUT_OK)]);
    let r = rig(MANUAL, script);
    r.exporter.push(&r.meeting).unwrap();
    let calls = r.gh.calls();
    let body: serde_json::Value =
        serde_json::from_slice(calls.last().unwrap().1.as_ref().unwrap()).unwrap();
    assert_eq!(body["sha"], "new-blob-sha");
    let mut script = create_script();
    script.pop();
    script.extend([
        http_err(409),
        ok("new-sha"),
        http_err(409),
        ok("newer-sha"),
        http_err(409),
    ]);
    let r = rig(MANUAL, script);
    assert!(r.exporter.push(&r.meeting).is_err());
    assert_eq!(r.gh.calls().len(), 8, "three bounded PUT attempts");
}

/// R1. Moving every failure record into `push`'s tail left the errors raised
/// *before* the in-flight claim recording nothing at all: no backoff, no stall,
/// and so no state for the pane to show. A meeting whose saved document cannot
/// be read failed silently, once a minute, forever.
#[test]
fn a_failure_before_the_claim_is_recorded_like_any_other() {
    let mut db = library();
    let meeting = enriched_meeting(&mut db, "Unreadable brief", 1_755_734_400_000);
    // A document row the exporter cannot parse: the failure `push` raises for it
    // returns from inside the snapshot block, before the claim.
    db.conn()
        .execute(
            "INSERT INTO meeting_documents (id, meeting_id, version, document_json, created_at) \
             VALUES ('doc-bad', ?1, 1, 'not json at all', 1)",
            [&meeting],
        )
        .unwrap();
    store_settings(&mut db, AUTO_SINCE_EPOCH);
    let gh = ScriptedGh::scripted(create_script());
    let dir = tempfile::TempDir::new().unwrap();
    let exporter = GithubExporter::new(
        db,
        dir.path().join("sessions"),
        Arc::clone(&gh) as Arc<dyn GhRunner>,
    );

    let failed = exporter
        .push(&meeting)
        .expect_err("the brief cannot be read");
    assert!(
        failed.to_string().contains("document could not be read"),
        "the pre-claim error itself: {failed}"
    );
    assert_eq!(
        gh.calls.lock().unwrap().len(),
        0,
        "nothing reached gh, so this is not an environment-wide refusal"
    );

    let state = exporter.sync_status(&meeting);
    assert_eq!(
        state.state,
        GithubSyncState::Failed,
        "a failure the daemon recorded nowhere is a meeting that says it was \
         never synced while nothing is coming"
    );
    assert!(
        state
            .error
            .unwrap_or_default()
            .contains("document could not be read"),
        "and it says why"
    );
    assert!(
        state.retry_at_ms.is_some(),
        "auto covers this meeting, so the worker will try it again"
    );
    assert_eq!(
        state.blocked, None,
        "one meeting's broken brief says nothing about the environment"
    );
}

/// R2. The stall was cleared only by a push that landed, so one meeting failing
/// on its own merits — gh reached, GitHub answered, 422 — left every other
/// meeting still telling the user to fix a login that already works.
#[test]
fn an_environment_wide_refusal_is_forgotten_once_gh_answers_again() {
    let mut db = library();
    let owed = ready_meeting(&mut db, "Still owed", 1_755_734_500_000);
    // A second owed meeting, and the one the assertions read: a meeting that
    // failed on its own merits reports Failed, and the Failed state carries no
    // environment-wide reason at all, so it cannot answer whether the stall was
    // forgotten. This one stays in Never, which does.
    let other = ready_meeting(&mut db, "Also owed", 1_755_734_600_000);
    mark_enriched(&mut db, &[&owed, &other]);
    store_settings(&mut db, AUTO_SINCE_EPOCH);
    let gh = ScriptedGh::scripted(vec![Ok(GhOutput {
        status: 1,
        stdout: String::new(),
        stderr: "You are not logged into any GitHub hosts.".to_owned(),
    })]);
    let dir = tempfile::TempDir::new().unwrap();
    let exporter = GithubExporter::new(
        db,
        dir.path().join("sessions"),
        Arc::clone(&gh) as Arc<dyn GhRunner>,
    );
    assert_eq!(exporter.auto_push_pending(), 0);
    assert_eq!(
        exporter.sync_status(&owed).blocked.as_deref(),
        Some("gh_not_authenticated"),
        "the round could not reach gh at all"
    );

    // Logged in again, and this meeting fails for its own reason.
    gh.script
        .lock()
        .unwrap()
        .extend([ok(""), ok(PRIVATE_REPO), http_err(404), http_err(422)]);
    assert!(exporter.push(&owed).is_err());
    assert!(
        exporter
            .sync_status(&owed)
            .error
            .unwrap_or_default()
            .contains("422"),
        "the meeting that failed reports its own reason"
    );
    assert_eq!(
        exporter.sync_status(&other).blocked,
        None,
        "gh answering at all disproves an environment-wide refusal, so no other \
         meeting should still be telling the user to fix a login that works"
    );
}

/// R2b. The stall was attached only to meetings an automatic pass covers, so a
/// manual library with no gh login — the case where the user is the only one who
/// can push — showed nothing wrong anywhere.
#[test]
fn a_meeting_no_pass_covers_still_says_the_environment_is_broken() {
    let r = rig(
        MANUAL,
        vec![Ok(GhOutput {
            status: 1,
            stdout: String::new(),
            stderr: "You are not logged into any GitHub hosts.".to_owned(),
        })],
    );
    assert!(r.exporter.push(&r.meeting).is_err());
    let state = r.exporter.sync_status(&r.meeting);
    assert!(
        !state.scheduled,
        "manual mode: no automatic pass covers this meeting"
    );
    assert_eq!(
        state.blocked.as_deref(),
        Some("gh_not_authenticated"),
        "the one person who can push it is the one who needs to know gh is broken"
    );
}

/// The repository a Sync now would send to is part of the state, so the line can
/// name it instead of saying "GitHub".
#[test]
fn a_never_synced_meeting_names_the_repository_it_would_go_to() {
    let r = rig(MANUAL, Vec::new());
    let state = r.exporter.sync_status(&r.meeting);
    assert_eq!(state.state, GithubSyncState::Never);
    assert_eq!(state.repo.as_deref(), Some("octocat/notes"));
}

/// A pre-claim failure must *return*, not hang.
///
/// Recording a failure writes the retry table, which takes the same Db lock the
/// snapshot block holds, and `Mutex` is not reentrant: recording inline
/// deadlocked the push against itself, and a deadlocked test hangs the suite
/// rather than failing it — which is exactly how it reached CI. This answers
/// within seconds or fails.
#[test]
fn a_failure_before_the_claim_does_not_deadlock_against_the_library() {
    let mut db = library();
    let meeting = enriched_meeting(&mut db, "Unreadable brief", 1_755_734_400_000);
    db.conn()
        .execute(
            "INSERT INTO meeting_documents (id, meeting_id, version, document_json, created_at) \
             VALUES ('doc-bad', ?1, 1, 'not json at all', 1)",
            [&meeting],
        )
        .unwrap();
    store_settings(&mut db, AUTO_SINCE_EPOCH);
    let dir = tempfile::TempDir::new().unwrap();
    let exporter = GithubExporter::new(
        db,
        dir.path().join("sessions"),
        ScriptedGh::scripted(create_script()) as Arc<dyn GhRunner>,
    );

    let (done, waiting) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let failed = exporter.push(&meeting).is_err();
        // Read on the same thread, because recording the failure is what takes
        // the lock a second time.
        let reported = exporter.sync_status(&meeting).state;
        let _ = done.send((failed, reported));
    });
    let (failed, reported) = waiting
        .recv_timeout(std::time::Duration::from_secs(20))
        .expect("push deadlocked instead of recording the failure");
    assert!(failed, "the brief cannot be read");
    assert_eq!(reported, GithubSyncState::Failed);
}

// ------------------------------------------- colliding file names

/// Two ids minted inside one ~65 s window: UUIDv7s whose first 8 hex digits,
/// the part the file name's id fragment is cut from, are the same.
const EARLIER_ID: &str = "01a2044d-1c00-7000-8000-00000000000a";
const LATER_ID: &str = "01a2044d-9f00-7000-8000-00000000000b";

/// A ready meeting under a fixed id, so a test does not depend on two ids
/// really landing in one window.
fn meeting_with_id(db: &mut Db, id: &str, title: &str, started_at_ms: i64, words: &str) {
    db.conn()
        .execute(
            &format!(
                "INSERT INTO meetings (id, title, started_at_ms, tz, state, created_at, updated_at, origin_device_id) \
                 VALUES ('{id}', '{title}', {started_at_ms}, 'UTC', 'ready', {started_at_ms}, {started_at_ms}, 'dev-1')"
            ),
            [],
        )
        .unwrap();
    let tid = db
        .meetings()
        .create_transcript(id, "deepgram", "nova-3", true)
        .unwrap();
    db.meetings()
        .append_segments(&tid, &[NewSegment::new(0, 0, 1_500, words)])
        .unwrap();
}

/// Two meetings titled "Planning" on 2025-08-21 whose ids share a window:
/// a recording stopped and started again inside one calendar event.
fn colliding_library() -> Db {
    let mut db = library();
    meeting_with_id(
        &mut db,
        EARLIER_ID,
        "Planning",
        1_755_734_400_000,
        "the first meeting",
    );
    meeting_with_id(
        &mut db,
        LATER_ID,
        "Planning",
        1_755_736_200_000,
        "the second meeting",
    );
    db
}

/// What each `PUT` committed: (path, decoded content).
fn committed(gh: &ScriptedGh) -> Vec<(String, String)> {
    gh.calls()
        .into_iter()
        .filter(|(args, _)| args.get(1).map(String::as_str) == Some("-X"))
        .map(|(args, stdin)| {
            let path = args[3]
                .trim_start_matches("repos/octocat/notes/contents/")
                .to_owned();
            let body: serde_json::Value = serde_json::from_slice(&stdin.unwrap()).unwrap();
            let content = B64.decode(body["content"].as_str().unwrap()).unwrap();
            (path, String::from_utf8(content).unwrap())
        })
        .collect()
}

#[test]
fn same_titled_meetings_minted_together_are_pushed_to_two_paths() {
    let short = format!(
        "meetings/{}",
        fotwd::okf::transcript_filename(1_755_734_400_000, "Planning", EARLIER_ID)
    );
    // The local export of the same library: GitHub must name each meeting's
    // file as `export-okf` does.
    let local = tempfile::TempDir::new().unwrap();
    fotwd::okf::export_bundle(&mut colliding_library(), local.path()).unwrap();
    let local_name = |words: &str| {
        std::fs::read_dir(local.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .find(|n| {
                std::fs::read_to_string(local.path().join(n))
                    .unwrap()
                    .contains(words)
            })
            .unwrap_or_default()
    };

    // Either push order gives each meeting the same path.
    for order in [[EARLIER_ID, LATER_ID], [LATER_ID, EARLIER_ID]] {
        let mut db = colliding_library();
        store_settings(&mut db, MANUAL);
        let mut script = create_script();
        script.extend(create_script());
        let gh = ScriptedGh::scripted(script);
        let dir = tempfile::TempDir::new().unwrap();
        let exporter = GithubExporter::new(
            db,
            dir.path().join("sessions"),
            Arc::clone(&gh) as Arc<dyn GhRunner>,
        );
        for id in order {
            exporter.push(id).expect("the scripted push lands");
        }

        let first = exporter.receipt_for(EARLIER_ID).unwrap().path;
        let second = exporter.receipt_for(LATER_ID).unwrap().path;
        assert_ne!(first, second, "two meetings, two files ({order:?})");
        assert_eq!(
            first, short,
            "the earlier-minted meeting keeps the short name"
        );
        assert_eq!(
            second,
            format!("meetings/{}", local_name("the second meeting"))
        );

        let puts = committed(&gh);
        assert_eq!(puts.len(), 2);
        for (path, content) in &puts {
            let words = if *path == first {
                "the first meeting"
            } else {
                "the second meeting"
            };
            assert!(content.contains(words), "{path} carries {words:?}");
        }
    }
}

/// A meeting pushed before this change keeps the path its receipt recorded,
/// even when that is now the other meeting's name, and the other meeting is
/// sent somewhere else rather than over it.
#[test]
fn a_recorded_path_is_kept_and_never_handed_to_another_meeting() {
    let short = format!(
        "meetings/{}",
        fotwd::okf::transcript_filename(1_755_734_400_000, "Planning", EARLIER_ID)
    );
    let mut db = colliding_library();
    store_settings(&mut db, MANUAL);
    db.put_setting(
        fotwd::github::RECEIPTS_KEY,
        &format!(
            r#"{{"{LATER_ID}":{{"repo":"octocat/notes","path":"{short}","commit":"old","pushed_at_ms":1,"title":"Planning","started_at_ms":1755736200000}}}}"#
        ),
    )
    .unwrap();
    let script = vec![
        ok(""),
        ok(PRIVATE_REPO),
        ok("oldsha42\n"),
        ok(PUT_OK),
        ok(""),
        ok(PRIVATE_REPO),
        http_err(404),
        ok(PUT_OK),
    ];
    let gh = ScriptedGh::scripted(script);
    let dir = tempfile::TempDir::new().unwrap();
    let exporter = GithubExporter::new(
        db,
        dir.path().join("sessions"),
        Arc::clone(&gh) as Arc<dyn GhRunner>,
    );

    let repushed = exporter.push(LATER_ID).unwrap();
    assert_eq!(repushed.path, short, "a recorded path is not renamed");
    let minted = exporter.push(EARLIER_ID).unwrap();
    assert_ne!(
        minted.path, short,
        "a path another meeting's receipt holds is not reused"
    );
    let puts = committed(&gh);
    assert_eq!(puts[1].0, minted.path);
    assert!(puts[1].1.contains("the first meeting"));
}
