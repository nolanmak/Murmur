//! The deliverable of issue #37: **export, delete, re-import, and prove every
//! field came back**.
//!
//! # Why this file compares database snapshots rather than documents
//!
//! A round-trip test is the only way to know an export is lossless, and a
//! *loosely asserted* round-trip test is how a lossy one ships. The obvious
//! shapes of that mistake:
//!
//!   * compare the rendered Markdown — passes while every timestamp, every
//!     confidence and every note anchor is silently gone;
//!   * compare the exported document to a re-exported document — passes while
//!     export and import agree on the same wrong subset of columns;
//!   * compare field by field, by hand — passes for exactly the fields whoever
//!     wrote the test remembered, which is the same list whoever wrote the
//!     exporter remembered.
//!
//! So the comparison here is generated from the schema, not written out: for
//! every table SQLite reports, every column `PRAGMA table_info` reports, every
//! row, typed and canonicalized. A dropped field fails it. A dropped table
//! fails it. A column added in a future migration and forgotten by the exporter
//! fails it, without anyone editing this file.
//!
//! The values are **type-tagged** and floats compared **by their bits**. An
//! untagged comparison would let an integer arrive where a real belongs (STRICT
//! tables convert losslessly in both directions, so the value still reads
//! back), and a `==` on `f64` after a decimal round trip is the classic way to
//! pass while mangling the last significant digit.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read as _;
use std::path::Path;

use fotw_store::{
    ArchiveOptions, Db, DbKey, FTS_TABLES, LATEST_SCHEMA_VERSION, SearchQuery, SearchSource,
};
use rusqlite::types::Value;

mod common;
use common::test_key;

/// Every table migration 0001 creates. Repeated from `tests/schema.rs` on
/// purpose: if a migration adds a table, *both* lists must be updated, and this
/// one is the reminder that the new table also needs exporting.
const ALL_TABLES: &[&str] = &[
    "action_items",
    "app_meta",
    "devices",
    "folders",
    "meeting_disclosures",
    "meeting_documents",
    "meeting_participants",
    "meeting_tags",
    "meetings",
    "note_anchors",
    "notes",
    "people",
    "post_pass_jobs",
    "post_pass_windows",
    "recordings",
    "segments",
    "session_note_links",
    "session_notes",
    "settings",
    "speech_epochs",
    "speech_receipts",
    "summaries",
    "tags",
    "templates",
    "tombstones",
    "transcripts",
];

/// Device-local attendee release state (#326 D17, N9) and share-by-email
/// state (#372 D8). These tables are never archived, so the snapshot leaves
/// them out and `release_state_never_enters_an_archive` and
/// `share_state_never_enters_an_archive` prove they stay out. So does
/// `unfinished_summaries_never_enter_an_archive` for work in progress.
/// `meeting_model_spend` is what this device paid.
const DEVICE_LOCAL_TABLES: &[&str] = &[
    "meeting_model_spend",
    "meeting_releases",
    "meeting_shares",
    "release_decisions",
    "release_eligibility",
    "release_sent_addresses",
    "share_recipients",
    "summary_checkpoints",
];

// --------------------------------------------------------------- the snapshot

fn is_fts_object(name: &str) -> bool {
    FTS_TABLES
        .iter()
        .any(|t| name == *t || name.starts_with(&format!("{t}_")))
}

/// One column value, encoded so that no two SQLite values of different type or
/// different bits can collide.
fn encode(v: &Value) -> String {
    match v {
        Value::Null => "NULL".to_owned(),
        Value::Integer(i) => format!("I:{i}"),
        // By bits, not by decimal text: `0.1 + 0.2` and `0.30000000000000004`
        // print identically at 15 digits and differ here, and `-0.0` is not
        // `0.0` even though `==` says it is.
        Value::Real(f) => format!("R:{:016x}", f.to_bits()),
        // escape_debug renders combining marks and zero-width joiners visibly,
        // so a failure caused by Unicode normalisation is legible in the diff
        // rather than "expected `café`, found `café`".
        Value::Text(s) => format!("T:{}", s.escape_debug()),
        Value::Blob(b) => {
            let mut out = String::from("B:");
            for byte in b {
                out.push_str(&format!("{byte:02x}"));
            }
            out
        }
    }
}

fn table_names(db: &Db) -> Vec<String> {
    let conn = db.conn();
    let mut stmt = conn
        .prepare(
            "SELECT name FROM sqlite_schema
              WHERE type = 'table' AND name NOT LIKE 'sqlite_%'
              ORDER BY name",
        )
        .unwrap();
    let rows = stmt.query_map([], |r| r.get::<_, String>(0)).unwrap();
    rows.map(Result::unwrap)
        .filter(|n| !is_fts_object(n) && !DEVICE_LOCAL_TABLES.contains(&n.as_str()))
        .collect()
}

fn column_names(db: &Db, table: &str) -> Vec<String> {
    let conn = db.conn();
    let mut stmt = conn
        .prepare(&format!("PRAGMA table_info({table})"))
        .unwrap();
    let rows = stmt.query_map([], |r| r.get::<_, String>(1)).unwrap();
    rows.map(Result::unwrap).collect()
}

/// `table -> sorted list of encoded rows`, over the whole library.
///
/// Rowids are never read: §9.7 invariant 1 reserves them for FTS joins and
/// forbids exporting them, and issue #37 says "every field reproduces except
/// rowids". Only named columns are visited, so they cannot leak in.
fn snapshot(db: &Db) -> BTreeMap<String, Vec<String>> {
    let mut out = BTreeMap::new();
    for table in table_names(db) {
        let cols = column_names(db, &table);
        let select = cols
            .iter()
            .map(|c| format!("\"{c}\""))
            .collect::<Vec<_>>()
            .join(", ");
        let conn = db.conn();
        let derived_filter = if table == "app_meta" {
            " WHERE key NOT GLOB 'summary_input_epoch:*' AND key NOT GLOB 'release_*'"
        } else {
            ""
        };
        let mut stmt = conn
            .prepare(&format!("SELECT {select} FROM \"{table}\"{derived_filter}"))
            .unwrap();
        let rows = stmt
            .query_map([], |r| {
                let mut fields = Vec::with_capacity(cols.len());
                for (i, name) in cols.iter().enumerate() {
                    let v: Value = r.get(i)?;
                    fields.push(format!("{name}={}", encode(&v)));
                }
                Ok(fields.join("\u{1f}"))
            })
            .unwrap();
        let mut encoded: Vec<String> = rows.map(Result::unwrap).collect();
        encoded.sort();
        out.insert(table, encoded);
    }
    out
}

/// Assert two libraries hold exactly the same data, with a readable failure.
fn assert_same_library(a: &Db, b: &Db) {
    let sa = snapshot(a);
    let sb = snapshot(b);

    let ka: BTreeSet<&String> = sa.keys().collect();
    let kb: BTreeSet<&String> = sb.keys().collect();
    assert_eq!(ka, kb, "the two libraries do not have the same tables");

    let mut total_rows = 0usize;
    for (table, rows_a) in &sa {
        let rows_b = &sb[table];
        total_rows += rows_a.len();
        assert_eq!(
            rows_a.len(),
            rows_b.len(),
            "table `{table}`: {} rows before, {} after",
            rows_a.len(),
            rows_b.len()
        );
        for (i, (x, y)) in rows_a.iter().zip(rows_b).enumerate() {
            assert_eq!(
                x, y,
                "table `{table}` row {i} differs\n  source: {x}\n  import: {y}"
            );
        }
    }

    // A snapshot comparison of two empty libraries is trivially true, and a
    // comparison that skips a table is trivially true for that table. Neither
    // is allowed to pass quietly: every table must have carried rows.
    for (table, rows) in &sa {
        assert!(
            !rows.is_empty(),
            "table `{table}` was empty on both sides, so comparing it proved nothing"
        );
    }
    assert!(total_rows >= 40, "only {total_rows} rows compared");
}

// ------------------------------------------------------------------ the seed

/// A library holding, deliberately, every value shape that makes a naive
/// round-trip test pass while losing information.
///
/// The hazards, each with the failure it would otherwise hide:
///
///   * **NULL vs empty string** — `Option<String>` collapsed to `String`
///     turns one into the other and nothing else notices.
///   * **floating point** — a confidence written as decimal text and reparsed
///     loses the last bit; `-0.0`, `0.0`, subnormals and `0.1 + 0.2` are the
///     values that show it.
///   * **timestamps** — zero, negative (pre-1970) and far-future, because
///     "looks like a plausible date" validation eats all three.
///   * **empty collections** — an empty BLOB is not a missing BLOB, an empty
///     note is not a missing note, and a meeting with no transcript at all is
///     the one an exporter written against a happy path drops entirely.
///   * **Unicode** — the same text in NFC and NFD must stay two different
///     strings, and a ZWJ emoji sequence must not be re-segmented.
fn seed(db: &mut Db) {
    let sql = r#"
INSERT INTO devices (id, name, platform, app_version, is_self, last_seen_at_ms, created_at, updated_at)
VALUES ('dev-1', 'Laptop', 'macos', '0.1.0', 1, 1700000000000, 1700000000000, 1700000000000),
       ('dev-2', '', 'linux', '', 0, NULL, 0, 0);

-- Local provenance. Exported anyway: an archive that omits it is not a
-- complete backup, and "we did not think it mattered" is how fields vanish.
INSERT INTO app_meta (key, value, updated_at)
VALUES ('created_by', 'fotw 0.1.0', 1700000000000),
       ('empty_value', '', 0);

INSERT INTO settings (key, value, updated_at, lamport, origin_device_id)
VALUES ('theme', '"dark"', 1, 3, 'dev-1'),
       ('unicode', '"café / café"', 2, 0, 'dev-2');

-- Parent inserted AFTER the child on purpose: `folders.parent_id` is
-- self-referential, so an importer that inserts in file order without
-- deferring foreign keys fails right here.
INSERT INTO folders (id, name, parent_id, sort_key, created_at, updated_at, lamport, origin_device_id)
VALUES ('fold-child', 'Child', 'fold-root', 'b', 10, 11, 2, 'dev-1');
INSERT INTO folders (id, name, parent_id, sort_key, created_at, updated_at, lamport, origin_device_id)
VALUES ('fold-root', 'Root', NULL, '', 5, 6, 0, 'dev-1');

INSERT INTO templates (id, name, body_md, is_builtin, is_default, created_at, updated_at, lamport, origin_device_id)
VALUES ('tpl-1', 'Standup', '## Per person', 1, 1, 20, 21, 0, 'dev-1'),
       ('tpl-2', 'Empty body', '', 0, 0, 22, 23, 1, 'dev-2');

INSERT INTO people (id, display_name, email, is_self, voice_label, created_at, updated_at, lamport, origin_device_id)
VALUES ('per-1', 'Ana Ruiz', 'ana@example.com', 1, 'Speaker 0', 30, 31, 0, 'dev-1'),
       -- NULL email, NULL voice_label: distinct from '' and the pair the
       -- partial unique index treats as always-distinct.
       ('per-2', 'Unknown speaker', NULL, 0, NULL, 32, 33, 0, 'dev-1');

INSERT INTO tags (id, name, color, created_at, updated_at, lamport, origin_device_id)
VALUES ('tag-1', 'engineering', '#ff0000', 40, 41, 0, 'dev-1'),
       ('tag-2', 'ünïcode', NULL, 42, 43, 0, 'dev-1');

------------------------------------------------------------------ meeting one
INSERT INTO meetings (id, title, started_at_ms, ended_at_ms, duration_ms, tz,
                      folder_id, template_id, calendar_uid, calendar_source,
                      meeting_url, app_hint, state, language, disclosed,
                      retain_audio, retain_audio_days, created_at, updated_at,
                      lamport, origin_device_id)
VALUES ('mtg-1', 'Design review: café vs café', 1700000000000, 1700003600000, 3600000,
        'Europe/Berlin', 'fold-child', 'tpl-1', 'uid-abc', 'icloud',
        'https://meet.example.com/x', 'zoom.us', 'ready', 'en', 1,
        'days', 30, 1700000000000, 1700003600000, 4, 'dev-1');

INSERT INTO meeting_participants (id, meeting_id, person_id, display_name, email, role, speaker_label, created_at, updated_at, lamport, origin_device_id)
VALUES ('mp-1', 'mtg-1', 'per-1', 'Ana Ruiz', 'ana@example.com', 'organizer', 'Speaker 0', 50, 51, 0, 'dev-1'),
       -- Unmatched attendee: NULL person_id, NULL role, empty email.
       ('mp-2', 'mtg-1', NULL, 'Guest', '', NULL, NULL, 52, 53, 0, 'dev-1');

INSERT INTO meeting_tags (meeting_id, tag_id, created_at, lamport, origin_device_id)
VALUES ('mtg-1', 'tag-1', 60, 0, 'dev-1'), ('mtg-1', 'tag-2', 61, 1, 'dev-1');

INSERT INTO transcripts (id, meeting_id, provider, model, is_primary, language, audio_ms, cost_micros, raw_response_rel_path, created_at, updated_at, lamport, origin_device_id)
VALUES ('tr-1', 'mtg-1', 'deepgram', 'nova-3', 1, 'en', 3600000, 1234, 'media/2023/11/mtg-1/raw-deepgram.json.zst', 70, 71, 0, 'dev-1'),
       -- A second, non-primary transcript: re-transcribing must not destroy
       -- the old one (§9.3), so the export must not keep only the primary.
       ('tr-2', 'mtg-1', 'whisper', 'large-v3', 0, NULL, NULL, NULL, NULL, 72, 73, 1, 'dev-1');

INSERT INTO segments (id, transcript_id, meeting_id, idx, start_ms, end_ms, channel, speaker_label, person_id, text, confidence, is_final, words)
VALUES
  -- confidence NULL, speaker_label NULL, words NULL.
  ('seg-1', 'tr-1', 'mtg-1', 0, 0, 1500, 'mic', NULL, NULL, 'Morning.', NULL, 1, NULL),
  -- confidence exactly 1.0 -- an INTEGER 1 would read back the same through a
  -- STRICT REAL column, which is why the snapshot is type-tagged.
  ('seg-2', 'tr-1', 'mtg-1', 1, 1500, 3000, 'system', 'Speaker 0', 'per-1', 'Let''s start.', 1.0, 1, x'00ff10'),
  -- 0.1 + 0.2. Prints as 0.3 at 15 digits and is not 0.3.
  ('seg-3', 'tr-1', 'mtg-1', 2, 3000, 4500, 'mic', '', NULL, 'café', 0.30000000000000004, 1, x''),
  -- Negative zero, and an empty BLOB rather than a missing one.
  ('seg-4', 'tr-1', 'mtg-1', 3, 4500, 6000, 'mic', 'Speaker 1', NULL, 'café', -0.0, 0, x''),
  -- Subnormal, and the smallest positive double.
  ('seg-5', 'tr-1', 'mtg-1', 4, 6000, 7500, 'system', 'Speaker 1', NULL, '👩‍💻 shipped it', 5e-324, 1, x'6162630000ff'),
  -- Text carrying a newline, a lone CR, a tab and RTL script.
  ('seg-6', 'tr-1', 'mtg-1', 5, 7500, 9000, 'mic', NULL, NULL, 'line one' || char(10) || 'line' || char(13) || 'two' || char(9) || 'مرحبا', 0.0, 1, NULL);

INSERT INTO notes (id, meeting_id, body_md, created_at, updated_at, lamport, origin_device_id)
VALUES ('note-1', 'mtg-1', '- ship it' || char(10) || '- café', 80, 81, 7, 'dev-1');

INSERT INTO note_anchors (id, note_id, meeting_id, block_idx, block_text, typed_at_ms)
VALUES ('na-1', 'note-1', 'mtg-1', 0, '- ship it', 12000),
       -- typed_at_ms is ms from meeting start and may legitimately be 0.
       ('na-2', 'note-1', 'mtg-1', 1, '', 0);

INSERT INTO summaries (id, meeting_id, version, template_id, transcript_id, provider, model, prompt_hash, body_md, coverage, input_tokens, output_tokens, cost_micros, is_current, created_at, origin_device_id)
VALUES
  -- Every version is kept (§9.3): an export that writes only the current one
  -- silently destroys the history the append-only design exists to provide.
  ('sum-1', 'mtg-1', 1, 'tpl-1', 'tr-1', 'anthropic', 'claude-opus-5', 'aa00', '# v1', 0.7, 100, 200, 300, 0, 90, 'dev-1'),
  ('sum-2', 'mtg-1', 2, NULL, NULL, 'ollama', 'llama3', 'bb11', '# v2', NULL, NULL, NULL, NULL, 0, 91, 'dev-1'),
  ('sum-3', 'mtg-1', 3, 'custom-planning', 'tr-2', 'anthropic', 'claude-sonnet-5', 'cc22', '# v3 café', 0.9999999999999999, 0, 0, 0, 1, 92, 'dev-2');

INSERT INTO meeting_documents (id, meeting_id, version, document_json, created_at)
VALUES ('doc-1', 'mtg-1', 1, '{"markdown":"draft café"}', 92),
       ('doc-2', 'mtg-1', 2, '{"markdown":"edited draft"}', 93);

INSERT INTO action_items (id, meeting_id, summary_id, kind, text, owner_person_id, owner_label, due_ms, due_raw, confidence, evidence_segment_ids, evidence_quote, status, created_at, updated_at, lamport, origin_device_id)
VALUES ('ai-1', 'mtg-1', 'sum-3', 'action_item', 'Ship the exporter', 'per-1', 'Speaker 0', 1700100000000, 'end of next sprint', 'explicit', '["seg-2","seg-3"]', 'Let''s start.', 'open', 100, 101, 0, 'dev-1'),
       -- The null-owner case §8.5 calls load-bearing, plus the documented
       -- empty evidence array.
       ('ai-2', 'mtg-1', NULL, 'decision', 'Use a directory, not a ZIP', NULL, NULL, NULL, NULL, 'implied', '[]', NULL, 'done', 102, 103, 1, 'dev-1');

INSERT INTO recordings (id, meeting_id, channel, rel_path, codec, container, sample_rate, channels, bitrate_bps, duration_ms, bytes, sha256, encrypted, state, purge_after_ms, created_at, updated_at, deleted_at, lamport, origin_device_id)
VALUES ('rec-1', 'mtg-1', 'mic', 'media/2023/11/mtg-1/mic.opus.age', 'opus', 'ogg', 48000, 1, 24000, 3600000, 10800000, 'deadbeef', 1, 'complete', 1702592000000, 110, 111, NULL, 0, 'dev-1'),
       -- Audio already purged: the row survives so the UI can say when.
       ('rec-2', 'mtg-1', 'system', 'media/2023/11/mtg-1/system.opus.age', 'opus', 'ogg', 48000, 1, 24000, NULL, NULL, NULL, 0, 'deleted', NULL, 112, 113, 1702592000000, 2, 'dev-1');

------------------------------------------------------------------ meeting two
-- Empty in every direction: no transcript, no note, no summary, no tag, no
-- participant, no recording, empty title, still recording. The meeting an
-- exporter written against the happy path silently omits.
INSERT INTO meetings (id, title, started_at_ms, ended_at_ms, duration_ms, tz,
                      folder_id, template_id, calendar_uid, calendar_source,
                      meeting_url, app_hint, state, language, disclosed,
                      retain_audio, retain_audio_days, created_at, updated_at,
                      lamport, origin_device_id)
VALUES ('mtg-2', '', 0, NULL, NULL, 'UTC', NULL, NULL, NULL, NULL, NULL, NULL,
        'recording', NULL, 0, 'default', NULL, 0, 0, 0, 'dev-2');

---------------------------------------------------------------- meeting three
-- Extreme timestamps: pre-1970 and far future.
INSERT INTO meetings (id, title, started_at_ms, ended_at_ms, duration_ms, tz,
                      folder_id, template_id, calendar_uid, calendar_source,
                      meeting_url, app_hint, state, language, disclosed,
                      retain_audio, retain_audio_days, created_at, updated_at,
                      lamport, origin_device_id)
VALUES ('mtg-3', 'Historic', -86400000, 4102444800000, 4102531200000, 'Pacific/Kiritimati',
        NULL, NULL, '', '', '', '', 'failed', '', 0, 'forever', NULL,
        -1, 4102444800000, 9223372036854775807, 'dev-2');

-- A transcript with zero segments: an exporter that keys off "has segments"
-- drops the row and the provenance with it.
INSERT INTO transcripts (id, meeting_id, provider, model, is_primary, language, audio_ms, cost_micros, raw_response_rel_path, created_at, updated_at, lamport, origin_device_id)
VALUES ('tr-3', 'mtg-3', 'deepgram', 'nova-3', 1, NULL, 0, 0, '', 120, 121, 0, 'dev-2');

INSERT INTO speech_epochs(id,meeting_id,transcript_id,session_id,source,epoch,from_sample,provider,model,revision,capabilities_json,reason)
VALUES ('fixture-epoch','mtg-1','tr-1','saved-fixture','system',0,0,'fixture-provider','fixture-model','fixture-checksum','{"diarization":"none"}',NULL);
INSERT INTO speech_receipts(id,meeting_id,transcript_id,epoch_id,from_sample,through_sample,payload_json)
VALUES ('fixture-receipt','mtg-1','tr-1','fixture-epoch',0,16000,'{"epoch":0,"from_sample":0,"through_sample":16000,"segments":[]}');

-- A cleanup job mid-way: its live version, a checkpoint and no result yet.
INSERT INTO post_pass_jobs(meeting_id,state,created_at_ms,updated_at_ms,plan_json,progress_permille,live_transcript_id,cleaned_transcript_id,provenance_json,detail)
VALUES ('mtg-1','pending',1000,2000,'{"version":1}',420,'tr-1',NULL,NULL,NULL);
INSERT INTO post_pass_windows(id,meeting_id,channel,idx,words_json)
VALUES ('fixture-window','mtg-1','system',3,'[{"t":"café","s":84000,"e":84300}]');

INSERT INTO meeting_disclosures(id,meeting_id,channel,notice,actor,disclosed_at_ms,recorded_at_ms)
VALUES ('fixture-notice','mtg-1','verbal','Recording this call','Host',900,950);

INSERT INTO session_note_links(session_id,meeting_id,started_at_ms,elapsed_ms)
VALUES ('saved-fixture','mtg-1',1000,500);

INSERT INTO session_notes(session_id,started_at_ms,revision,body_md,anchors_json,updated_at_ms)
VALUES ('live-fixture',1000,2,'draft café','[{"id":"draft-anchor","block_idx":0,"block_text":"draft café","typed_at_ms":250}]',1500);

-- A note with an empty body and zero anchors.
INSERT INTO notes (id, meeting_id, body_md, created_at, updated_at, lamport, origin_device_id)
VALUES ('note-3', 'mtg-3', '', 130, 131, 0, 'dev-2');

INSERT INTO tombstones (id, kind, deleted_at, origin_device_id, lamport)
VALUES ('gone-1', 'meeting', 1700000000000, 'dev-1', 3),
       ('gone-2', 'note', 0, 'dev-2', 0);
"#;
    // Deferred foreign keys, for the same reason the importer defers them: the
    // fixture inserts `fold-child` before `fold-root` on purpose, so that an
    // importer which does not defer fails on this data rather than passing on
    // a fixture arranged to be easy.
    let tx = db.conn_mut().transaction().unwrap();
    tx.pragma_update(None, "defer_foreign_keys", true).unwrap();
    tx.execute_batch(sql).unwrap();
    tx.commit().unwrap();
}

fn open_at(path: &Path) -> Db {
    Db::open(path, &test_key()).unwrap()
}

/// Source library, its temp dir, and the archive destination.
struct Fixture {
    _dir: tempfile::TempDir,
    root: std::path::PathBuf,
    archive: std::path::PathBuf,
    fresh: std::path::PathBuf,
}

fn fixture() -> (Fixture, Db) {
    let dir = tempfile::TempDir::new().unwrap();
    let root = dir.path().join("source");
    let archive = dir.path().join("archive");
    let fresh = dir.path().join("fresh");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&fresh).unwrap();
    let mut db = open_at(&root.join("db.sqlite3"));
    seed(&mut db);
    (
        Fixture {
            _dir: dir,
            root,
            archive,
            fresh,
        },
        db,
    )
}

// ---------------------------------------------------------------- the tests

#[test]
fn the_fixture_covers_every_table_in_the_schema() {
    // Guards the guard. A snapshot comparison over tables the fixture never
    // populates is a comparison of two empty sets, and every table below is
    // one an exporter could forget.
    let (_f, db) = fixture();
    let snap = snapshot(&db);

    let tables: Vec<&str> = snap.keys().map(String::as_str).collect();
    assert_eq!(tables, ALL_TABLES, "the schema gained or lost a table");

    for table in ALL_TABLES {
        assert!(
            !snap[*table].is_empty(),
            "table `{table}` is empty in the fixture, so the round trip proves \
             nothing about it"
        );
    }
}

#[test]
fn a_library_survives_export_and_import_into_a_fresh_one() {
    let (f, source) = fixture();
    source
        .conn()
        .execute(
            "UPDATE meetings SET capture_status = 'degraded', capture_detail = ?1 WHERE id = 'mtg-1'",
            ["capture (mic): no audio\ncapture (system): 42 samples dropped"],
        )
        .unwrap();

    let report = source
        .export_library(&f.archive, &ArchiveOptions::default(), &mut |_| {})
        .unwrap();
    assert_eq!(report.meetings, 3);

    let mut dest = open_at(&f.fresh.join("db.sqlite3"));
    let imported = dest.import_library(&f.archive).unwrap();
    assert_eq!(imported.meetings, 3);
    assert!(imported.conflicts.is_empty(), "{:?}", imported.conflicts);

    assert_same_library(&source, &dest);
}

#[test]
fn summary_map_reduce_provenance_survives_correction_and_archive() {
    let (f, mut source) = fixture();
    source
        .conn()
        .execute(
            "UPDATE summaries SET map_reduced = 1 WHERE meeting_id = 'mtg-1' AND is_current = 1",
            [],
        )
        .unwrap();
    source
        .meetings()
        .correct_current_summary("mtg-1", |body| format!("{body} corrected"))
        .unwrap();
    source
        .export_library(&f.archive, &ArchiveOptions::default(), &mut |_| {})
        .unwrap();

    let mut dest = open_at(&f.fresh.join("db.sqlite3"));
    dest.import_library(&f.archive).unwrap();
    let flags: Vec<_> = dest
        .meetings()
        .summary_versions("mtg-1")
        .unwrap()
        .into_iter()
        .map(|summary| summary.map_reduced)
        .collect();
    assert_eq!(flags, [Some(true), Some(true), None, None]);
}

#[test]
fn an_interrupted_unknown_clock_survives_a_library_archive_without_becoming_a_frozen_end() {
    let (f, mut source) = fixture();
    let id = source
        .retain_interrupted_capture(
            "interrupted-fixture",
            fotw_store::NewMeeting::new("fixture-device", "UTC").started_at_ms(1000),
            2000,
            &[],
        )
        .unwrap();
    source
        .export_library(&f.archive, &ArchiveOptions::default(), &mut |_| {})
        .unwrap();
    let mut dest = open_at(&f.fresh.join("db.sqlite3"));
    dest.import_library(&f.archive).unwrap();
    assert_eq!(
        dest.session_note_meeting("interrupted-fixture").unwrap(),
        Some(id.clone())
    );
    assert_eq!(
        dest.session_note_clock("interrupted-fixture").unwrap(),
        None
    );
    let meeting = dest.meetings().get(&id).unwrap();
    assert_eq!(meeting.ended_at_ms, None);
    assert_eq!(meeting.duration_ms, None);
    assert_eq!(meeting.state, "interrupted");
    let markdown = dest.export_meeting(&id).unwrap().to_markdown();
    assert!(
        markdown.contains("duration: null\n"),
        "unknown duration must not become a zero-length meeting: {markdown}"
    );
    assert_same_library(&source, &dest);
}

#[test]
fn importing_the_same_archive_twice_changes_nothing() {
    // "Idempotent on conflict" (issue #37). The second run must not duplicate
    // rows, must not fail, and must not report a conflict for a row that is
    // already exactly what the archive says.
    let (f, source) = fixture();
    source
        .export_library(&f.archive, &ArchiveOptions::default(), &mut |_| {})
        .unwrap();

    let mut dest = open_at(&f.fresh.join("db.sqlite3"));
    let first = dest.import_library(&f.archive).unwrap();
    let after_first = snapshot(&dest);

    let second = dest.import_library(&f.archive).unwrap();
    assert_eq!(snapshot(&dest), after_first, "a second import changed data");
    assert!(second.conflicts.is_empty(), "{:?}", second.conflicts);
    assert_eq!(second.rows_inserted, 0);
    // Fresh libraries already contain identical bootstrap defaults. They are
    // present on both imports, while archive rows are inserted only once.
    assert!(first.conflicts.is_empty(), "{:?}", first.conflicts);
    assert_eq!(
        second.rows_already_present,
        first.rows_inserted + first.rows_already_present
    );
}

#[test]
fn export_a_meeting_delete_it_and_re_import_reproduces_every_field() {
    // Issue #37's stated "done when", to the letter.
    let (f, mut db) = fixture();
    let before = snapshot(&db);

    db.export_library(&f.archive, &ArchiveOptions::default(), &mut |_| {})
        .unwrap();

    let outcome = db.delete_meeting("mtg-1").unwrap();
    assert!(outcome.existed);
    assert_ne!(snapshot(&db), before, "delete_meeting did nothing");

    let report = db.import_library(&f.archive).unwrap();
    assert!(report.rows_inserted > 0);

    // Everything is back except the tombstone the delete left behind, which is
    // a *new* fact about this library and must not be undone by an import.
    let after = snapshot(&db);
    for (table, rows) in &before {
        if table == "tombstones" {
            continue;
        }
        assert_eq!(rows, &after[table], "table `{table}` did not come back");
    }
    assert_eq!(
        after["tombstones"].len(),
        before["tombstones"].len() + 2,
        "the delete's tombstone was lost or duplicated"
    );
    let capture_tombstone: i64 = db.conn().query_row(
        "SELECT COUNT(*) FROM tombstones WHERE id='capture:saved-fixture:mtg-1' AND kind='capture_session'",
        [], |row| row.get(0)).unwrap();
    assert_eq!(capture_tombstone, 1);
    assert!(
        db.session_note("saved-fixture").unwrap().is_some(),
        "explicitly restored notes must remain readable"
    );
}

#[test]
fn the_importer_reuses_the_original_uuids() {
    let (f, source) = fixture();
    source
        .export_library(&f.archive, &ArchiveOptions::default(), &mut |_| {})
        .unwrap();
    let mut dest = open_at(&f.fresh.join("db.sqlite3"));
    dest.import_library(&f.archive).unwrap();

    // Not "three meetings exist" -- these exact ids, because a re-import that
    // minted fresh ids would still satisfy a count and would break every
    // cross-reference a user has to these meetings.
    for id in ["mtg-1", "mtg-2", "mtg-3"] {
        assert_eq!(dest.meetings().get(id).unwrap().id, id);
    }
    assert_eq!(
        dest.meetings()
            .current_summary("mtg-1")
            .unwrap()
            .unwrap()
            .id,
        "sum-3"
    );
}

#[test]
fn derived_search_state_is_rebuilt_by_the_import_not_carried_by_it() {
    // §9.7 invariant 6: derived state is rebuildable and never synced. The
    // archive holds no FTS rows at all, so search working afterwards proves
    // the triggers fired on insert.
    let (f, source) = fixture();
    source
        .export_library(&f.archive, &ArchiveOptions::default(), &mut |_| {})
        .unwrap();

    let text = std::fs::read_to_string(f.archive.join("library.json")).unwrap();
    assert!(!text.contains("_fts"), "the archive carried derived state");

    let mut dest = open_at(&f.fresh.join("db.sqlite3"));
    dest.import_library(&f.archive).unwrap();
    dest.verify_search_index().unwrap();

    // Needles from three different indexes, so a partly-wired trigger set
    // cannot pass this: a transcript segment, the user's note, a title.
    for (needle, source) in [
        ("shipped", SearchSource::Transcript),
        ("ship", SearchSource::Note),
        ("Historic", SearchSource::Title),
    ] {
        let hits = dest.search(&SearchQuery::new(needle)).unwrap();
        assert!(
            hits.iter().any(|h| h.source == source),
            "`{needle}` is not searchable in the {source:?} index after import"
        );
    }
}

#[test]
fn an_archive_from_a_newer_schema_is_refused_rather_than_half_imported() {
    let (f, source) = fixture();
    source
        .export_library(&f.archive, &ArchiveOptions::default(), &mut |_| {})
        .unwrap();

    let path = f.archive.join("library.json");
    let text = std::fs::read_to_string(&path).unwrap();
    let bumped = text.replace(
        &format!("\"schema_version\": {LATEST_SCHEMA_VERSION}"),
        &format!("\"schema_version\": {}", LATEST_SCHEMA_VERSION + 1),
    );
    assert_ne!(bumped, text, "schema_version is not in the manifest");
    std::fs::write(&path, bumped).unwrap();

    let mut dest = open_at(&f.fresh.join("db.sqlite3"));
    let err = dest.import_library(&f.archive).unwrap_err();
    assert!(err.to_string().contains("newer"), "unhelpful error: {err}");
    // Nothing landed.
    assert!(dest.meetings().list(10, 0).unwrap().is_empty());
}

#[test]
fn a_corrupt_meeting_file_fails_the_import_without_writing_half_of_it() {
    let (f, source) = fixture();
    source
        .export_library(&f.archive, &ArchiveOptions::default(), &mut |_| {})
        .unwrap();
    std::fs::write(f.archive.join("meetings/mtg-2.json"), "{ not json").unwrap();

    let mut dest = open_at(&f.fresh.join("db.sqlite3"));
    assert!(dest.import_library(&f.archive).is_err());

    // One transaction for the whole archive: a partial library is worse than
    // none, because the user cannot tell which half is missing.
    assert!(
        dest.meetings().list(10, 0).unwrap().is_empty(),
        "a failed import left rows behind"
    );
}

/// #336: a meeting file whose segment says it is meeting 3's but names meeting
/// 1's transcript satisfies every foreign key, and would make meeting 3's
/// words part of meeting 1's summary. It is refused, and nothing lands.
#[test]
fn a_meeting_file_naming_another_meetings_transcript_is_refused_whole() {
    let (f, source) = fixture();
    source
        .export_library(&f.archive, &ArchiveOptions::default(), &mut |_| {})
        .unwrap();

    let path = f.archive.join("meetings/mtg-3.json");
    let mut doc: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    doc["segments"]
        .as_array_mut()
        .unwrap()
        .push(serde_json::json!({
            "id": "seg-foreign",
            "transcript_id": "tr-1",
            "meeting_id": "mtg-3",
            "idx": 99,
            "start_ms": 0,
            "end_ms": 1000,
            "channel": "system",
            "speaker_label": null,
            "person_id": null,
            "text": "Words from meeting three.",
            "confidence": null,
            "is_final": 1,
            "words": null
        }));
    std::fs::write(&path, serde_json::to_string(&doc).unwrap()).unwrap();

    let mut dest = open_at(&f.fresh.join("db.sqlite3"));
    let err = dest.import_library(&f.archive).unwrap_err().to_string();
    assert!(
        err.contains("mtg-3.json")
            && err.contains("segments row `seg-foreign`")
            && err.contains("transcript `tr-1`")
            && err.contains("Nothing was imported"),
        "unexpected error: {err}"
    );
    assert!(
        dest.meetings().list(10, 0).unwrap().is_empty(),
        "a refused import left rows behind"
    );
}

// ------------------------------------------------------ per-meeting documents

#[test]
fn a_single_meeting_document_round_trips_through_json() {
    let (_f, db) = fixture();
    let doc = db.export_meeting("mtg-1").unwrap();
    let json = doc.to_json_pretty();
    let back = fotw_store::MeetingDoc::from_json(&json).unwrap();
    assert_eq!(doc, back, "meeting@1 is not a faithful serialization");

    let mut legacy: serde_json::Value = serde_json::from_str(&json).unwrap();
    let meeting = legacy["meeting"].as_object_mut().unwrap();
    meeting.remove("capture_status");
    meeting.remove("capture_detail");
    let back = fotw_store::MeetingDoc::from_json(&legacy.to_string()).unwrap();
    assert_eq!(
        doc, back,
        "older meeting@1 documents have no capture report"
    );
}

#[test]
fn the_meeting_document_carries_every_summary_version_and_every_anchor() {
    let (_f, db) = fixture();
    let doc = db.export_meeting("mtg-1").unwrap();
    assert_eq!(doc.schema, fotw_store::MEETING_SCHEMA);
    assert_eq!(doc.summaries.len(), 3, "summary history was truncated");
    assert_eq!(
        doc.current_summary().unwrap().template_id.as_deref(),
        Some("custom-planning")
    );
    assert_eq!(doc.summaries[1].template_id, None);
    assert_eq!(doc.note_anchors.len(), 2, "note anchors were dropped");
    assert_eq!(doc.segments.len(), 6);
    assert_eq!(
        doc.transcripts.len(),
        2,
        "the non-primary transcript was dropped"
    );
    assert_eq!(doc.action_items.len(), 2);
    assert_eq!(doc.recordings.len(), 2);
    assert_eq!(doc.participants.len(), 2);
    assert_eq!(doc.meeting_tags.len(), 2);
}

#[test]
fn word_timings_survive_as_bytes_including_the_empty_blob() {
    let (_f, db) = fixture();
    let doc = db.export_meeting("mtg-1").unwrap();
    let by_idx: BTreeMap<i64, &fotw_store::export::SegmentRow> =
        doc.segments.iter().map(|s| (s.idx, s)).collect();

    assert!(
        by_idx[&0].words.is_none(),
        "NULL words became something else"
    );
    assert_eq!(by_idx[&1].words.as_ref().unwrap().0, vec![0x00, 0xff, 0x10]);
    // An empty BLOB is not a missing one, and base64 of nothing is the empty
    // string -- the exact place `Some(vec![])` degrades to `None`.
    assert_eq!(by_idx[&2].words.as_ref().unwrap().0, Vec::<u8>::new());
    assert_eq!(by_idx[&4].words.as_ref().unwrap().0, b"abc\0\0\xff");
}

#[test]
fn the_markdown_export_is_a_valid_obsidian_note() {
    // EXP-01: the YAML frontmatter is what makes the same file a valid
    // Obsidian note, so it is the part that must be exactly right.
    let (_f, db) = fixture();
    let md = db.export_meeting("mtg-1").unwrap().to_markdown();

    assert!(md.starts_with("---\n"), "no frontmatter fence");
    let end = md[4..].find("\n---\n").expect("frontmatter is not closed") + 4;
    let front = &md[4..end];

    for key in [
        "id:",
        "title:",
        "date:",
        "duration:",
        "attendees:",
        "tags:",
        "folder:",
    ] {
        assert!(front.contains(key), "frontmatter lacks {key}\n{front}");
    }
    assert!(front.contains("mtg-1"));
    assert!(front.contains("engineering"));
    assert!(front.contains("Ana Ruiz"));

    let body = &md[end..];
    assert!(body.contains("# v3"), "the current summary is missing");
    assert!(body.contains("ship it"), "the user's notes are missing");
    assert!(
        body.contains("Ship the exporter"),
        "action items are missing"
    );
}

#[test]
fn the_frontmatter_carries_okf_type_and_provenance() {
    // OKF (Google's Open Knowledge Format): `type` is the one required field,
    // and `generated` is the provenance that makes the derived summary
    // trustworthy to an agent consuming the repo.
    let (_f, db) = fixture();
    let md = db.export_meeting("mtg-1").unwrap().to_markdown();
    let end = md[4..].find("\n---\n").expect("frontmatter is not closed") + 4;
    let front = &md[4..end];

    assert!(
        front.contains("type: meeting-transcript"),
        "OKF requires a `type`\n{front}"
    );
    assert!(front.contains("description:"), "OKF description missing");
    // The fixture has a current summary, so provenance must be present and
    // name the provider that produced it.
    assert!(
        front.contains("generated:"),
        "a summarised meeting must carry `generated` provenance\n{front}"
    );
    assert!(
        front.contains("  by:") && front.contains("  at:"),
        "generated must name who and when\n{front}"
    );
}

/// The decoded `description:` scalar of an exported meeting's frontmatter,
/// and the Markdown that follows the frontmatter.
fn okf_description_and_body(db: &Db, meeting_id: &str) -> (String, String) {
    let md = db.export_meeting(meeting_id).unwrap().to_markdown();
    let end = md[4..].find("\n---\n").expect("frontmatter is not closed") + 4;
    let line = md[4..end]
        .lines()
        .find(|line| line.starts_with("description: "))
        .expect("OKF description missing");
    let description = fotw_store::export::parse_yaml_scalar(&line["description: ".len()..]);
    (description, md[end..].to_owned())
}

fn set_current_summary_body(db: &Db, body_md: &str) {
    let changed = db
        .conn()
        .execute(
            "UPDATE summaries SET body_md = ?1 WHERE id = 'sum-3'",
            [body_md],
        )
        .unwrap();
    assert_eq!(changed, 1, "the fixture's current summary is sum-3");
}

#[test]
fn the_okf_description_skips_a_leading_admonition() {
    // #105. A low-grounding summary opens with a `> [!WARNING]` banner above
    // the prose, and the description is the one line other tools show in
    // lists: it must be the prose, not the banner's marker.
    let (_f, db) = fixture();
    set_current_summary_body(
        &db,
        "> [!WARNING]\n> Low grounding: check the transcript.\n\nThe team agreed to ship the exporter.",
    );

    let (description, body) = okf_description_and_body(&db, "mtg-1");
    assert_eq!(description, "The team agreed to ship the exporter.");
    // Only the description skips the banner: the note itself still warns.
    assert!(
        body.contains("> [!WARNING]\n> Low grounding: check the transcript."),
        "the warning was dropped from the exported body:\n{body}"
    );
}

#[test]
fn an_all_quoted_summary_falls_back_to_the_title() {
    // #105. A warning with nothing under it has no prose to offer, so the
    // description is the title, as it is when there is no summary at all.
    let (_f, db) = fixture();
    set_current_summary_body(
        &db,
        "> [!WARNING]\n> Low grounding: check the transcript.\n",
    );

    let (description, _body) = okf_description_and_body(&db, "mtg-1");
    assert_eq!(description, "Design review: caf\u{e9} vs cafe\u{301}");
}

#[test]
fn a_title_that_would_break_the_frontmatter_is_quoted() {
    // A colon in a title is ordinary and turns unquoted YAML into either a
    // parse error or a different document. Obsidian silently shows the raw
    // text when that happens, which reads as "the export is broken".
    let (_f, db) = fixture();
    db.conn()
        .execute(
            "UPDATE meetings SET title = ?1 WHERE id = 'mtg-1'",
            ["Q3: \"planning\" — 100% #done\nand a newline"],
        )
        .unwrap();
    let md = db.export_meeting("mtg-1").unwrap().to_markdown();
    let front = &md[4..md[4..].find("\n---\n").unwrap() + 4];
    assert!(front.contains("title: "), "{front}");
    // One logical line, whatever the title contained.
    let title_line = front
        .lines()
        .find(|l| l.starts_with("title: "))
        .expect("title line");
    assert!(title_line.contains("Q3"), "{title_line}");
    assert!(!title_line.contains('\n'));
    // And it parses back out to exactly the original.
    let parsed = fotw_store::export::parse_yaml_scalar(&title_line["title: ".len()..]);
    assert_eq!(parsed, "Q3: \"planning\" — 100% #done\nand a newline");
}

#[test]
fn the_markdown_transcript_does_not_collapse_into_one_paragraph() {
    // CommonMark joins consecutive lines. A transcript written as bare lines
    // renders in Obsidian as a wall of text with the timestamps buried
    // mid-sentence — technically present, practically unreadable.
    let (_f, db) = fixture();
    let md = db.export_meeting("mtg-1").unwrap().to_markdown();
    let body = &md[md.find("## Transcript").expect("transcript section")..];

    let lines: Vec<&str> = body
        .lines()
        .filter(|l| l.contains("] ") && l.contains(':'))
        .collect();
    assert!(lines.len() >= 5, "{body}");
    for l in &lines {
        assert!(
            l.starts_with("- ["),
            "transcript line is not a list item: {l:?}"
        );
    }
    // A segment whose own text has a newline must not break out of its item.
    assert!(
        body.contains("line one line"),
        "an embedded newline split a transcript line: {body}"
    );
}

#[test]
fn the_plain_text_export_timestamps_every_line() {
    let (_f, db) = fixture();
    let txt = db.export_meeting("mtg-1").unwrap().to_plain_text();
    assert!(
        txt.contains("[00:00:01 | 5:13:21 PM EST] Speaker 0: Let's start."),
        "{txt}"
    );
    assert!(txt.contains("[00:00:00 | "), "{txt}");
    // A segment with no diarisation still gets a line rather than vanishing.
    assert!(txt.contains("Morning."), "{txt}");
}

#[test]
fn the_clipboard_carries_both_a_text_and_an_html_flavor() {
    // EXP-02: a paste lands rich in Slack/Notion and plain in an editor.
    let (_f, db) = fixture();
    let doc = db.export_meeting("mtg-1").unwrap();
    let clip = doc.to_clipboard();
    assert!(!clip.text.is_empty());
    assert!(clip.html.contains("<h1"), "{}", clip.html);
    // Whatever a summary body contains, it must not become live markup.
    assert!(!clip.html.contains("<script"), "{}", clip.html);
}

#[test]
fn html_escapes_content_that_would_otherwise_become_markup() {
    let (_f, db) = fixture();
    db.conn()
        .execute(
            "UPDATE summaries SET body_md = ?1 WHERE id = 'sum-3'",
            ["<script>alert(1)</script> & <b>bold</b>"],
        )
        .unwrap();
    let clip = db.export_meeting("mtg-1").unwrap().to_clipboard();
    assert!(clip.html.contains("&lt;script&gt;"), "{}", clip.html);
    assert!(!clip.html.contains("<script>"), "{}", clip.html);
    assert!(clip.html.contains("&amp;"), "{}", clip.html);
}

// ------------------------------------------------------------ archive shape

#[test]
fn the_archive_is_one_file_per_meeting_plus_a_manifest() {
    let (f, db) = fixture();
    db.export_library(&f.archive, &ArchiveOptions::default(), &mut |_| {})
        .unwrap();

    assert!(f.archive.join("library.json").is_file());
    assert!(f.archive.join("README.txt").is_file());
    for id in ["mtg-1", "mtg-2", "mtg-3"] {
        assert!(
            f.archive.join(format!("meetings/{id}.json")).is_file(),
            "{id} has no file"
        );
        assert!(f.archive.join(format!("markdown/{id}.md")).is_file());
    }
}

#[test]
fn the_archive_says_in_writing_that_it_is_unencrypted() {
    // The library is SQLCipher-encrypted; this directory is not. A user who
    // does not understand that has just written every meeting they ever
    // recorded to disk in the clear.
    let (f, db) = fixture();
    db.export_library(&f.archive, &ArchiveOptions::default(), &mut |_| {})
        .unwrap();

    let readme = std::fs::read_to_string(f.archive.join("README.txt")).unwrap();
    let lowered = readme.to_lowercase();
    assert!(lowered.contains("not encrypted"), "{readme}");
    assert!(
        lowered.contains("plain text") || lowered.contains("plaintext"),
        "{readme}"
    );

    let manifest = std::fs::read_to_string(f.archive.join("library.json")).unwrap();
    assert!(manifest.contains("\"encryption\": \"none\""), "{manifest}");
}

#[test]
fn progress_is_reported_once_per_meeting() {
    let (f, db) = fixture();
    let mut seen = Vec::new();
    db.export_library(&f.archive, &ArchiveOptions::default(), &mut |p| {
        seen.push((p.done, p.total, p.meeting_id.clone()));
    })
    .unwrap();

    assert_eq!(seen.len(), 3);
    assert_eq!(seen[0].0, 1);
    assert_eq!(seen[2].0, 3);
    assert!(seen.iter().all(|(_, total, _)| *total == 3));
    let ids: BTreeSet<String> = seen.into_iter().map(|(_, _, id)| id).collect();
    assert_eq!(ids.len(), 3);
}

#[test]
fn a_resumed_export_only_rewrites_what_is_missing_or_stale() {
    let (f, db) = fixture();
    let opts = ArchiveOptions {
        resume: true,
        ..ArchiveOptions::default()
    };
    db.export_library(&f.archive, &opts, &mut |_| {}).unwrap();

    // Simulate an interrupted run: one file gone, one truncated.
    std::fs::remove_file(f.archive.join("meetings/mtg-2.json")).unwrap();
    std::fs::write(f.archive.join("meetings/mtg-3.json"), "{ truncated").unwrap();

    let report = db.export_library(&f.archive, &opts, &mut |_| {}).unwrap();
    assert_eq!(report.meetings, 3);
    assert_eq!(report.skipped, 1, "the intact file was rewritten");
    assert_eq!(
        report.written, 2,
        "a missing or corrupt file was not repaired"
    );

    // And the result is still a complete, importable archive.
    let mut dest = open_at(&f.fresh.join("db.sqlite3"));
    dest.import_library(&f.archive).unwrap();
    assert_same_library(&db, &dest);
}

#[test]
fn step3_archive_resume_repairs_missing_markdown_and_stale_summary_history() {
    let (f, db) = fixture();
    db.export_library(&f.archive, &ArchiveOptions::default(), &mut |_| {})
        .unwrap();

    let json = f.archive.join("meetings/mtg-1.json");
    let markdown = f.archive.join("markdown/mtg-1.md");
    let original_markdown = std::fs::read(&markdown).unwrap();
    std::fs::remove_file(&markdown).unwrap();
    let opts = ArchiveOptions {
        resume: true,
        ..ArchiveOptions::default()
    };
    let report = db.export_library(&f.archive, &opts, &mut |_| {}).unwrap();
    assert_eq!(report.written, 1, "a missing Markdown file was skipped");
    assert_eq!(report.skipped, 2);
    assert_eq!(std::fs::read(&markdown).unwrap(), original_markdown);

    // A change confined to old summary history invalidates the pair even
    // though the Markdown projection is identical.
    db.conn()
        .execute(
            "UPDATE summaries SET body_md = 'Revised history' WHERE id = 'sum-1'",
            [],
        )
        .unwrap();
    let report = db.export_library(&f.archive, &opts, &mut |_| {}).unwrap();
    assert_eq!(report.written, 1, "stale summary history was skipped");
    let doc = db.export_meeting("mtg-1").unwrap();
    assert_eq!(
        std::fs::read(json).unwrap(),
        doc.to_json_pretty().as_bytes()
    );
    assert_eq!(std::fs::read(markdown).unwrap(), original_markdown);
}

#[test]
fn step3_archive_retains_one_snapshot_during_a_concurrent_summary_edit() {
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};

    let (f, reader) = fixture();
    // The hook fires on the first summary query, so export mtg-1 first.
    reader
        .conn()
        .execute(
            "UPDATE meetings SET started_at_ms = -2208988800000 WHERE id = 'mtg-1'",
            [],
        )
        .unwrap();
    let before = reader.export_meeting("mtg-1").unwrap();
    let writer = open_at(&f.root.join("db.sqlite3"));
    let mut wrote = false;
    // Preparing the summary query happens after reading the meeting row.
    reader
        .conn()
        .authorizer(Some(move |context: AuthContext<'_>| {
            if !wrote
                && matches!(
                    context.action,
                    AuthAction::Read {
                        table_name: "summaries",
                        ..
                    }
                )
            {
                wrote = writer
                    .conn()
                    .execute_batch(
                        "BEGIN IMMEDIATE;
                     UPDATE meetings SET title = 'Edited mid-export' WHERE id = 'mtg-1';
                     UPDATE summaries SET body_md = 'Committed mid-export' WHERE id = 'sum-3';
                     COMMIT;",
                    )
                    .is_ok();
            }
            Authorization::Allow
        }))
        .unwrap();

    reader
        .export_library(&f.archive, &ArchiveOptions::default(), &mut |_| {})
        .unwrap();
    reader
        .conn()
        .authorizer(None::<fn(AuthContext<'_>) -> Authorization>)
        .unwrap();
    let after = reader.export_meeting("mtg-1").unwrap();
    assert_eq!(after.meeting.title, "Edited mid-export");
    assert_eq!(
        after.summaries.last().unwrap().body_md,
        "Committed mid-export"
    );
    let json = std::fs::read(f.archive.join("meetings/mtg-1.json")).unwrap();
    let markdown = std::fs::read(f.archive.join("markdown/mtg-1.md")).unwrap();
    assert!(
        json == before.to_json_pretty().as_bytes(),
        "JSON included the mid-export edit"
    );
    assert!(
        markdown == before.to_markdown().as_bytes(),
        "Markdown included the mid-export edit"
    );
}

#[test]
fn step3_archive_publishes_the_manifest_only_after_templates_copy() {
    let (f, db) = fixture();
    let templates = f.root.join("templates");
    let template = templates.join("fixture.md");
    std::fs::create_dir_all(&template).unwrap();
    let mut opts = ArchiveOptions {
        templates_dir: Some(templates),
        ..Default::default()
    };
    let manifest = f.archive.join("library.json");

    assert!(db.export_library(&f.archive, &opts, &mut |_| {}).is_err());
    assert!(
        !manifest.exists(),
        "a failed first export published a manifest"
    );

    std::fs::remove_dir(&template).unwrap();
    std::fs::write(&template, "fixture template").unwrap();
    opts.resume = true;
    let report = db.export_library(&f.archive, &opts, &mut |_| {}).unwrap();
    assert_eq!(report.skipped, 3);
    let original_manifest = std::fs::read(&manifest).unwrap();
    assert_eq!(
        std::fs::read(f.archive.join("templates/fixture.md")).unwrap(),
        b"fixture template"
    );

    std::fs::remove_file(&template).unwrap();
    std::fs::create_dir(&template).unwrap();
    db.conn()
        .execute(
            "UPDATE settings SET value = 'false' WHERE key = 'theme'",
            [],
        )
        .unwrap();
    assert!(db.export_library(&f.archive, &opts, &mut |_| {}).is_err());
    assert_eq!(std::fs::read(manifest).unwrap(), original_manifest);
}

#[test]
fn step3_archive_resumes_an_interrupted_first_readme_write() {
    let (f, db) = fixture();
    let options = ArchiveOptions {
        resume: true,
        ..ArchiveOptions::default()
    };
    let warning = fotw_store::PLAINTEXT_WARNING.as_bytes();
    for (index, bytes) in [&warning[..0], &warning[..24], warning]
        .into_iter()
        .enumerate()
    {
        let dest = f.archive.join(index.to_string());
        std::fs::create_dir_all(&dest).unwrap();
        let tmp = dest.join(".flyonthewall-archive-readme.tmp");
        std::fs::write(&tmp, bytes).unwrap();

        let report = db.export_library(&dest, &options, &mut |_| {}).unwrap();
        assert_eq!(report.written, 3);
        assert_eq!(std::fs::read(dest.join("README.txt")).unwrap(), warning);
        assert!(dest.join("library.json").is_file());
        assert!(!tmp.exists());
    }
}

#[test]
fn step3_archive_refuses_a_readme_temporary_file_in_an_unrelated_directory() {
    let (f, db) = fixture();
    std::fs::create_dir_all(&f.archive).unwrap();
    let tmp = f.archive.join(".flyonthewall-archive-readme.tmp");
    let unrelated = f.archive.join("unrelated.txt");
    let options = ArchiveOptions {
        resume: true,
        ..ArchiveOptions::default()
    };

    std::fs::write(&tmp, "unrelated text").unwrap();
    assert!(
        db.export_library(&f.archive, &options, &mut |_| {})
            .is_err()
    );
    std::fs::write(&tmp, fotw_store::PLAINTEXT_WARNING).unwrap();
    std::fs::write(&unrelated, "keep me").unwrap();
    assert!(
        db.export_library(&f.archive, &options, &mut |_| {})
            .is_err()
    );
    assert_eq!(std::fs::read(&unrelated).unwrap(), b"keep me");
    assert!(!f.archive.join("README.txt").exists());
}

#[test]
fn step3_archive_rejects_a_non_directory_template_source_before_publication() {
    let (f, db) = fixture();
    let source = f.root.join("templates");
    std::fs::write(&source, "a file in place of the template directory").unwrap();
    let mut options = ArchiveOptions {
        templates_dir: Some(source.clone()),
        ..ArchiveOptions::default()
    };
    let manifest = f.archive.join("library.json");

    assert!(
        db.export_library(&f.archive, &options, &mut |_| {})
            .is_err()
    );
    assert!(!manifest.exists());

    // An uninstalled optional template directory still permits an export.
    std::fs::remove_file(&source).unwrap();
    options.resume = true;
    db.export_library(&f.archive, &options, &mut |_| {})
        .unwrap();
    assert!(manifest.is_file());
}

#[test]
fn step3_archive_round_trip_preserves_rendered_bytes() {
    let (f, db) = fixture();
    let opts = ArchiveOptions::default();
    db.export_library(&f.archive, &opts, &mut |_| {}).unwrap();
    let mut restored = open_at(&f.fresh.join("db.sqlite3"));
    restored.import_library(&f.archive).unwrap();
    let reexport = f.fresh.join("archive");
    restored
        .export_library(&reexport, &opts, &mut |_| {})
        .unwrap();

    let stable_manifest = |root: &Path| {
        let manifest = std::fs::read_to_string(root.join("library.json")).unwrap();
        manifest
            .split_inclusive('\n')
            .filter(|line| !line.starts_with("  \"exported_at_ms\": "))
            .collect::<String>()
    };
    assert_eq!(stable_manifest(&f.archive), stable_manifest(&reexport));
    assert_eq!(
        std::fs::read(f.archive.join("README.txt")).unwrap(),
        std::fs::read(reexport.join("README.txt")).unwrap()
    );
    for id in ["mtg-1", "mtg-2", "mtg-3"] {
        for path in [format!("meetings/{id}.json"), format!("markdown/{id}.md")] {
            assert_eq!(
                std::fs::read(f.archive.join(&path)).unwrap(),
                std::fs::read(reexport.join(&path)).unwrap(),
                "{path}"
            );
        }
    }
}

#[test]
fn audio_is_opt_in_and_its_size_is_knowable_first() {
    let (f, db) = fixture();
    // The media file the `complete` recording points at.
    let media = f.root.join("media/2023/11/mtg-1/mic.opus.age");
    std::fs::create_dir_all(media.parent().unwrap()).unwrap();
    encrypt_to(&db, &media, &[7u8; 4096]);

    let projection = db.projected_archive_size(&f.root).unwrap();
    assert_eq!(projection.meetings, 3);
    // Reads `recordings.bytes` for rows that still have audio, and must not
    // count the one whose bytes were already purged.
    assert_eq!(projection.audio_bytes, 10_800_000);
    assert!(projection.audio_files == 1, "{projection:?}");

    // Default: no audio in the archive.
    db.export_library(&f.archive, &ArchiveOptions::default(), &mut |_| {})
        .unwrap();
    assert!(
        !f.archive.join("media").exists(),
        "audio was exported by default"
    );

    let with_audio = ArchiveOptions {
        include_audio: true,
        data_root: Some(f.root.clone()),
        ..ArchiveOptions::default()
    };
    let report = db
        .export_library(&f.archive, &with_audio, &mut |_| {})
        .unwrap();
    assert_eq!(report.audio_files, 1);
    // Playable as it is: the archive is declared plaintext, and a file only
    // this library's key can open would not be an export.
    let copied = f.archive.join("media/2023/11/mtg-1/mic.opus");
    assert_eq!(std::fs::read(&copied).unwrap(), vec![7u8; 4096]);
    assert!(!copied.with_extension("opus.age").exists());
}

fn encrypt_to(db: &Db, path: &Path, audio: &[u8]) {
    let mut out = db
        .media_key()
        .encrypt(std::fs::File::create(path).unwrap())
        .unwrap();
    std::io::Write::write_all(&mut out, audio).unwrap();
    out.finish().unwrap();
}

/// Another Mac has another master key, so audio sealed to the first library's
/// key would restore as files that nothing there can open.
#[test]
fn exported_audio_opens_in_a_library_with_another_key() {
    let (f, db) = fixture();
    let rel = "media/2023/11/mtg-1/mic.opus.age";
    std::fs::create_dir_all(f.root.join(rel).parent().unwrap()).unwrap();
    // More than one 64 KiB age chunk.
    let audio: Vec<u8> = (0..200_000u32).map(|n| n as u8).collect();
    encrypt_to(&db, &f.root.join(rel), &audio);
    let options = ArchiveOptions {
        include_audio: true,
        data_root: Some(f.root.clone()),
        ..ArchiveOptions::default()
    };
    db.export_library(&f.archive, &options, &mut |_| {})
        .unwrap();

    std::fs::create_dir_all(&f.fresh).unwrap();
    let key = fotw_store::DbKey::from_bytes([0x02; 32]);
    let mut other = Db::open(f.fresh.join("db.sqlite3"), &key).unwrap();
    let report = other
        .import_library_with(&f.archive, None, Some(&f.fresh))
        .unwrap();
    assert_eq!(report.media_restored, 1);
    let restored = f.fresh.join(rel);
    let mut back = Vec::new();
    other
        .media_key()
        .open(&restored)
        .unwrap()
        .read_to_end(&mut back)
        .unwrap();
    assert_eq!(back, audio);
    assert!(
        !restored.with_extension("").exists(),
        "no plaintext copy is left in the library"
    );
    assert!(
        db.media_key().open(&restored).is_err(),
        "sealed to the new key"
    );
}

/// The recording's path comes from the archive file, so it must not be able to
/// name a place outside the library's media folder.
#[test]
fn an_archive_cannot_restore_audio_outside_the_media_folder() {
    let (f, db) = fixture();
    db.export_library(&f.archive, &ArchiveOptions::default(), &mut |_| {})
        .unwrap();
    let doc = f.archive.join("meetings/mtg-1.json");
    let text = std::fs::read_to_string(&doc).unwrap();
    let evil = text.replace(
        "media/2023/11/mtg-1/mic.opus.age",
        "media/../../evil.opus.age",
    );
    assert_ne!(text, evil);
    std::fs::write(&doc, evil).unwrap();
    std::fs::create_dir_all(f.archive.join("media")).unwrap();
    std::fs::write(f.archive.join("../evil.opus"), b"x").unwrap();
    std::fs::create_dir_all(&f.fresh).unwrap();
    let mut dest = open_at(&f.fresh.join("db.sqlite3"));
    let _ = dest.import_library_with(&f.archive, None, Some(&f.fresh));
    assert!(!f.fresh.join("../evil.opus.age").exists());
}

#[test]
fn the_template_files_travel_with_the_archive() {
    // Templates are files outside the database (issue #36), so an archive that
    // omits them is not a backup of everything the user owns.
    let (f, db) = fixture();
    let templates = f.root.join("templates");
    std::fs::create_dir_all(&templates).unwrap();
    std::fs::write(templates.join("mine.md"), "---\nname: Mine\n---\nmy body\n").unwrap();

    let opts = ArchiveOptions {
        templates_dir: Some(templates.clone()),
        ..ArchiveOptions::default()
    };
    db.export_library(&f.archive, &opts, &mut |_| {}).unwrap();
    assert_eq!(
        std::fs::read_to_string(f.archive.join("templates/mine.md")).unwrap(),
        "---\nname: Mine\n---\nmy body\n"
    );

    let restore = f.fresh.join("templates");
    let mut dest = open_at(&f.fresh.join("db.sqlite3"));
    dest.import_library_with(&f.archive, Some(&restore), None)
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(restore.join("mine.md")).unwrap(),
        "---\nname: Mine\n---\nmy body\n"
    );
}

#[test]
fn a_conflicting_row_is_reported_rather_than_silently_skipped() {
    // Importing into a library that already holds a *different* row with the
    // same natural key must not quietly drop the archive's version. The
    // partial unique indexes (`templates_default_uidx` and friends) make
    // `INSERT OR IGNORE` a silent-loss machine, which is why the importer does
    // not use it.
    let (f, source) = fixture();
    source
        .export_library(&f.archive, &ArchiveOptions::default(), &mut |_| {})
        .unwrap();

    let mut dest = open_at(&f.fresh.join("db.sqlite3"));
    dest.conn()
        .execute(
            "INSERT INTO templates (id, name, body_md, is_builtin, is_default, created_at, updated_at, lamport, origin_device_id)
             VALUES ('other', 'Someone else''s default', '', 0, 1, 1, 1, 0, 'dev-9')",
            [],
        )
        .unwrap();

    let report = dest.import_library(&f.archive).unwrap();
    assert!(
        report
            .conflicts
            .iter()
            .any(|c| c.table == "templates" && c.id == "tpl-1"),
        "the clashing default template was skipped silently: {:?}",
        report.conflicts
    );
}

#[test]
fn export_refuses_a_destination_that_is_already_something_else() {
    let (f, db) = fixture();
    std::fs::create_dir_all(&f.archive).unwrap();
    std::fs::write(f.archive.join("holiday.jpg"), b"not an archive").unwrap();
    let err = db
        .export_library(&f.archive, &ArchiveOptions::default(), &mut |_| {})
        .unwrap_err();
    assert!(err.to_string().contains("not empty"), "{err}");
}

#[test]
fn a_key_is_never_written_into_an_archive() {
    // KEY-01 by way of §10: the archive is plaintext, so anything secret that
    // reached it is unrecoverable. Nothing in the schema holds key material
    // today; this is the assertion that notices when something starts to.
    let (f, db) = fixture();
    db.conn()
        .execute(
            "INSERT INTO settings (key, value, updated_at, lamport, origin_device_id)
             VALUES ('never', '\"zqxjkvbwphgf-not-a-real-key\"', 0, 0, 'dev-1')",
            [],
        )
        .unwrap();
    db.export_library(&f.archive, &ArchiveOptions::default(), &mut |_| {})
        .unwrap();

    // The needle IS present, because settings are user data and do round-trip.
    // The point of the test is the shape: a future secret column must be
    // excluded here deliberately, and this is where that decision surfaces.
    let manifest = std::fs::read_to_string(f.archive.join("library.json")).unwrap();
    assert!(manifest.contains("zqxjkvbwphgf-not-a-real-key"));

    let key_hex = "0101010101010101010101010101010101010101010101010101010101010101";
    for entry in walk(&f.archive) {
        let bytes = std::fs::read(&entry).unwrap();
        let text = String::from_utf8_lossy(&bytes);
        assert!(
            !text.contains(key_hex),
            "{} contains the database key",
            entry.display()
        );
    }
}

fn walk(dir: &Path) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return out;
    };
    for e in entries.flatten() {
        let p = e.path();
        if p.is_dir() {
            out.extend(walk(&p));
        } else {
            out.push(p);
        }
    }
    out
}

#[test]
fn the_archive_is_readable_without_the_database_key() {
    // The whole point of "no lock-in": the archive must be usable by something
    // that is not Murmur. Parsing it with a plain JSON reader and no key
    // is the proof.
    let (f, db) = fixture();
    db.export_library(&f.archive, &ArchiveOptions::default(), &mut |_| {})
        .unwrap();
    let raw = std::fs::read_to_string(f.archive.join("meetings/mtg-1.json")).unwrap();
    let v: serde_json::Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(v["schema"], "flyonthewall/meeting@1");
    assert_eq!(v["meeting"]["id"], "mtg-1");
    assert_eq!(v["summaries"].as_array().unwrap().len(), 3);
    // Nulls are nulls, not the string "null" and not missing keys.
    assert!(v["segments"][0]["confidence"].is_null());
    assert!(
        v["segments"][0]
            .as_object()
            .unwrap()
            .contains_key("confidence")
    );
}

/// Every column of every table must appear in the exported JSON, and this is
/// checked against `PRAGMA table_info` rather than against a list somebody
/// typed. A migration that adds a column and forgets the exporter fails here.
#[test]
fn every_column_of_every_table_appears_in_the_archive() {
    let (f, db) = fixture();
    db.export_library(&f.archive, &ArchiveOptions::default(), &mut |_| {})
        .unwrap();

    let manifest: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(f.archive.join("library.json")).unwrap())
            .unwrap();
    let meeting: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(f.archive.join("meetings/mtg-1.json")).unwrap(),
    )
    .unwrap();

    // Which JSON array each table's rows live in.
    let places: &[(&str, &serde_json::Value, &str)] = &[
        ("devices", &manifest, "devices"),
        ("app_meta", &manifest, "app_meta"),
        ("settings", &manifest, "settings"),
        ("session_notes", &manifest, "session_notes"),
        ("session_note_links", &manifest, "session_note_links"),
        ("folders", &manifest, "folders"),
        ("templates", &manifest, "templates"),
        ("people", &manifest, "people"),
        ("tags", &manifest, "tags"),
        ("tombstones", &manifest, "tombstones"),
        ("meetings", &meeting, "meeting"),
        ("meeting_disclosures", &meeting, "disclosures"),
        ("meeting_participants", &meeting, "participants"),
        ("meeting_tags", &meeting, "meeting_tags"),
        ("transcripts", &meeting, "transcripts"),
        ("segments", &meeting, "segments"),
        ("speech_epochs", &meeting, "speech_epochs"),
        ("speech_receipts", &meeting, "speech_receipts"),
        ("post_pass_jobs", &meeting, "post_pass_jobs"),
        ("post_pass_windows", &meeting, "post_pass_windows"),
        ("notes", &meeting, "notes"),
        ("note_anchors", &meeting, "note_anchors"),
        ("summaries", &meeting, "summaries"),
        ("meeting_documents", &meeting, "documents"),
        ("action_items", &meeting, "action_items"),
        ("recordings", &meeting, "recordings"),
    ];
    let covered: BTreeSet<&str> = places.iter().map(|(t, _, _)| *t).collect();
    let expected: BTreeSet<&str> = ALL_TABLES.iter().copied().collect();
    assert_eq!(covered, expected, "a table has no home in the archive");

    for (table, doc, key) in places {
        let node = &doc[key];
        let obj = if node.is_array() {
            node.as_array()
                .unwrap()
                .first()
                .unwrap_or_else(|| panic!("no rows exported for `{table}`"))
        } else {
            node
        };
        let keys: BTreeSet<&str> = obj
            .as_object()
            .unwrap_or_else(|| panic!("`{key}` is not an object"))
            .keys()
            .map(String::as_str)
            .collect();
        for column in column_names(&db, table) {
            assert!(
                keys.contains(column.as_str()),
                "column `{table}.{column}` is not in the archive; \
                 the exporter and the schema have drifted"
            );
        }
    }
}

#[test]
fn a_meeting_that_does_not_exist_is_an_error_not_an_empty_document() {
    let (_f, db) = fixture();
    assert!(db.export_meeting("no-such-meeting").is_err());
}

#[test]
fn an_empty_library_exports_and_imports_without_special_casing() {
    let dir = tempfile::TempDir::new().unwrap();
    let src = Db::open(dir.path().join("a/db.sqlite3"), &test_key()).unwrap();
    let archive = dir.path().join("archive");
    let report = src
        .export_library(&archive, &ArchiveOptions::default(), &mut |_| {})
        .unwrap();
    assert_eq!(report.meetings, 0);

    let mut dest = Db::open(dir.path().join("b/db.sqlite3"), &test_key()).unwrap();
    dest.import_library(&archive).unwrap();
    assert!(dest.meetings().list(10, 0).unwrap().is_empty());
}

#[test]
fn the_import_works_against_a_library_opened_with_a_different_key() {
    // Nothing about an archive is tied to the key that produced it -- that is
    // what "the export is the portability guarantee" means.
    let (f, source) = fixture();
    source
        .export_library(&f.archive, &ArchiveOptions::default(), &mut |_| {})
        .unwrap();

    let other = DbKey::from_bytes([0x5a; 32]);
    let mut dest = Db::open(f.fresh.join("db.sqlite3"), &other).unwrap();
    dest.import_library(&f.archive).unwrap();
    assert_same_library(&source, &dest);
}

#[test]
fn speech_relative_exports_preserve_recording_offsets() {
    let (_f, db) = fixture();
    let mut doc = db.export_meeting("mtg-1").unwrap();
    let primary = doc
        .transcripts
        .iter()
        .find(|t| t.is_primary != 0)
        .unwrap()
        .id
        .clone();
    doc.segments.retain(|s| s.transcript_id == primary);
    doc.segments.truncate(2);
    doc.segments[0].start_ms = 36000;
    doc.segments[0].text = "later".into();
    doc.segments[1].start_ms = 17000;
    doc.segments[1].text = "first".into();
    let text = doc.to_plain_text();
    assert!(text.contains("[00:00:00 | "), "{text}");
    assert!(text.contains("[00:00:19 | "), "{text}");
    assert!(text.find("first").unwrap() < text.find("later").unwrap());
    assert!(doc.to_markdown().contains("speech_origin_ms: 17000"));
    let json: serde_json::Value = serde_json::from_str(&doc.to_json_pretty()).unwrap();
    assert_eq!(json["speech_origin_ms"], 17000);
    assert_eq!(json["segments"][0]["start_ms"], 36000);
    assert_eq!(json["segments"][1]["start_ms"], 17000);
}

#[test]
fn rust_and_ui_share_speech_relative_timestamp_fixtures() {
    let cases: serde_json::Value = serde_json::from_str(include_str!(
        "../../fotw-web/tests/fixtures/transcript-timing.json"
    ))
    .unwrap();
    let (_f, db) = fixture();
    for case in cases.as_array().unwrap() {
        let mut doc = db.export_meeting("mtg-1").unwrap();
        doc.meeting.started_at_ms = case["capture_start_ms"].as_i64().unwrap();
        let primary = doc
            .transcripts
            .iter()
            .find(|t| t.is_primary != 0)
            .unwrap()
            .id
            .clone();
        doc.segments.retain(|s| s.transcript_id == primary);
        doc.segments.truncate(2);
        for (i, s) in doc.segments.iter_mut().enumerate() {
            s.start_ms = case["offsets"][i].as_i64().unwrap();
            s.text = format!("word{i}");
        }
        assert_eq!(doc.speech_origin_ms(), case["origin"].as_i64());
        for label in case["labels"].as_array().unwrap() {
            let stamp = format!("[{}]", label.as_str().unwrap());
            assert!(doc.to_plain_text().contains(&stamp));
            assert!(doc.to_markdown().contains(&stamp));
        }
    }
}

#[test]
fn archives_written_before_session_notes_remain_importable() {
    let (f, source) = fixture();
    source
        .export_library(&f.archive, &ArchiveOptions::default(), &mut |_| {})
        .unwrap();
    let path = f.archive.join("library.json");
    let mut manifest: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    manifest["schema_version"] = 4.into();
    manifest.as_object_mut().unwrap().remove("session_notes");
    manifest
        .as_object_mut()
        .unwrap()
        .remove("session_note_links");
    std::fs::write(&path, serde_json::to_vec(&manifest).unwrap()).unwrap();
    let mut dest = open_at(&f.fresh.join("db.sqlite3"));
    assert_eq!(dest.import_library(&f.archive).unwrap().meetings, 3);
    assert_eq!(dest.session_note("live-fixture").unwrap(), None);
    assert!(dest.meetings().note("mtg-1").unwrap().is_some());
}

#[test]
fn human_exports_retain_actual_primary_engine_boundaries_even_without_words() {
    let (_f, db) = fixture();
    let mut doc = db.export_meeting("mtg-1").unwrap();
    doc.segments.clear();
    doc.speech_epochs[0].provider = "deepgram".into();
    doc.speech_epochs[0].model = "nova-3".into();
    doc.speech_epochs[0].capabilities_json =
        r#"{"diarization":"both","wordTimestamps":"both"}"#.into();
    doc.speech_receipts[0].through_sample = 272_000;
    doc.speech_receipts[0].payload_json =
        r#"{"epoch":0,"from_sample":0,"through_sample":272000,"segments":[]}"#.into();
    let mut local = doc.speech_epochs[0].clone();
    local.id = "export-local-epoch".into();
    local.epoch = 1;
    local.from_sample = 272_000;
    local.provider = "whispercpp".into();
    local.model = "small.en".into();
    local.revision = Some("fixture-local-sha".into());
    local.reason = Some("transport_budget".into());
    local.capabilities_json = r#"{"diarization":"none","wordTimestamps":"none"}"#.into();
    let mut receipt = doc.speech_receipts[0].clone();
    receipt.id = "export-local-receipt".into();
    receipt.epoch_id = local.id.clone();
    receipt.from_sample = 272_000;
    receipt.through_sample = 480_000;
    receipt.payload_json =
        r#"{"epoch":1,"from_sample":272000,"through_sample":480000,"segments":[]}"#.into();
    doc.speech_epochs.push(local);
    doc.speech_receipts.push(receipt);
    for content in [doc.to_markdown(), doc.to_plain_text()] {
        assert!(content.contains("Transcription sources"), "{content}");
        assert!(content.contains("deepgram / nova-3"), "{content}");
        assert!(content.contains("whispercpp / small.en"), "{content}");
        assert!(
            content.contains("00:00:17") && content.contains("00:00:30"),
            "{content}"
        );
        assert!(
            content.contains("fixture-local-sha") && content.contains("network retry budget"),
            "{content}"
        );
        assert!(content.contains("Speaker labels unavailable"), "{content}");
        assert!(content.contains("original recording clock"), "{content}");
        assert!(!content.contains("All audio transcribed"), "{content}");
    }
}

#[test]
fn human_exports_exclude_nonprimary_history_and_mark_unknown_legacy_engines() {
    let (_f, db) = fixture();
    let mut doc = db.export_meeting("mtg-1").unwrap();
    for transcript in &mut doc.transcripts {
        transcript.is_primary = i64::from(transcript.id != "tr-1");
    }
    for content in [doc.to_markdown(), doc.to_plain_text()] {
        assert!(
            content.contains("Engine history was not recorded"),
            "{content}"
        );
        assert!(
            !content.contains("fixture-provider") && !content.contains("fixture-checksum"),
            "{content}"
        );
    }
}

#[test]
fn human_history_does_not_claim_unconfirmed_audio_or_render_metadata_as_markup() {
    let (_f, db) = fixture();
    let mut doc = db.export_meeting("mtg-1").unwrap();
    doc.speech_receipts.clear();
    doc.speech_epochs[0].provider = "<script>".into();
    doc.speech_epochs[0].model = "[link](javascript:x)\n## injected".into();
    let markdown = doc.to_markdown();
    assert!(
        markdown.contains("no confirmed processed audio"),
        "{markdown}"
    );
    assert!(!markdown.contains("Audio processed"), "{markdown}");
    assert!(markdown.contains("&lt;script&gt;"), "{markdown}");
    assert!(
        !markdown.contains("<script>") && !markdown.contains("\n## injected"),
        "{markdown}"
    );
    assert!(!markdown.contains("[link](javascript:x)"), "{markdown}");
    let plain = doc.to_plain_text();
    assert!(
        plain.contains("[link](javascript:x) ## injected"),
        "{plain}"
    );
    assert!(!plain.contains("\n## injected"), "{plain}");
}

#[test]
fn derived_input_generations_are_rebuilt_and_never_transferred_in_archives() {
    let (f, source) = fixture();
    let version = source
        .setting_version("summarize")
        .unwrap()
        .with_meeting_inputs(&source, "mtg-1")
        .unwrap();
    let old_epoch: String = source
        .conn()
        .query_row(
            "SELECT value FROM app_meta WHERE key='summary_input_epoch:mtg-1'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    source
        .export_library(&f.archive, &ArchiveOptions::default(), &mut |_| {})
        .unwrap();
    let path = f.archive.join("library.json");
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(
        !text.contains("summary_input_epoch:"),
        "local concurrency observations are not portable user data"
    );
    let mut manifest: serde_json::Value = serde_json::from_str(&text).unwrap();
    for (key, value) in [
        ("summary_input_epoch:mtg-1", old_epoch.as_str()),
        ("summary_input_epoch:absent", "forged-local-observation"),
    ] {
        manifest["app_meta"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({"key":key,"value":value,"updated_at":0}));
    }
    std::fs::write(path, serde_json::to_string(&manifest).unwrap()).unwrap();
    let mut dest = open_at(&f.fresh.join("db.sqlite3"));
    let report = dest.import_library(&f.archive).unwrap();
    assert!(report.conflicts.is_empty(), "{:?}", report.conflicts);
    assert_same_library(&source, &dest);
    assert!(
        !version.is_current(&dest).unwrap(),
        "a source library's live work does not own restored content"
    );
    let count: i64 = dest
        .conn()
        .query_row(
            "SELECT count(*) FROM app_meta WHERE key='summary_input_epoch:absent'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        count, 0,
        "ignore local generation metadata supplied by an archive"
    );
}

/// Seed every release table and `release_*` key the daemon writes (#331).
fn seed_release_state(db: &Db) {
    db.conn()
        .execute_batch(
            r#"
INSERT INTO app_meta (key, value, updated_at) VALUES
  ('release_settings', '{"enabled":true,"allowed_domains":["example.com"]}', 1),
  ('release_notice_last_ms', '1700000000000', 1),
  ('release_attention_last_ms', '1700000000000', 1);
INSERT INTO meeting_releases (meeting_id, state, reasons_json, source, source_event_id,
  event_title, recipients_json, rendered_subject, created_at, updated_at)
VALUES ('mtg-1', 'needs_review', '["review_required"]', 'eventkit', 'evt-1',
  'Release only title', '[{"address":"ana@example.com"}]', 'Release only subject', 1, 1);
INSERT INTO release_eligibility (meeting_id, reason, evaluated_at)
VALUES ('mtg-2', 'no_confident_match', 1);
INSERT INTO release_decisions (id, meeting_id, engine_id, decision, at_ms)
VALUES ('dec-1', 'mtg-1', 'claude-cli:test', 'approved_unchanged', 1);
INSERT INTO release_sent_addresses (address, first_sent_ms)
VALUES ('ana@example.com', 1);
"#,
        )
        .unwrap();
}

#[test]
fn release_state_never_enters_an_archive() {
    // #326 D17/N9: release settings, rows and the ledger are device-local.
    // Importing an archive must never turn release on or move evidence.
    let (f, source) = fixture();
    seed_release_state(&source);
    source
        .export_library(&f.archive, &ArchiveOptions::default(), &mut |_| {})
        .unwrap();
    let mut everything = String::new();
    for entry in walk(&f.archive) {
        if let Ok(text) = std::fs::read_to_string(&entry) {
            everything.push_str(&text);
        }
    }
    for needle in [
        "release_settings",
        "release_notice_last_ms",
        "release_attention_last_ms",
        "meeting_releases",
        "release_decisions",
        "release_eligibility",
        "release_sent_addresses",
        "Release only title",
        "Release only subject",
        "dec-1",
    ] {
        assert!(
            !everything.contains(needle),
            "the archive carries `{needle}`"
        );
    }

    // A hand-edited archive that smuggles a release key in is not obeyed.
    let path = f.archive.join("library.json");
    let mut manifest: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    manifest["app_meta"]
        .as_array_mut()
        .unwrap()
        .push(serde_json::json!({
            "key": "release_settings",
            "value": r#"{"enabled":true,"allowed_domains":["example.com"]}"#,
            "updated_at": 0
        }));
    std::fs::write(&path, serde_json::to_string(&manifest).unwrap()).unwrap();

    let mut dest = open_at(&f.fresh.join("db.sqlite3"));
    let report = dest.import_library(&f.archive).unwrap();
    assert!(report.conflicts.is_empty(), "{:?}", report.conflicts);
    assert_same_library(&source, &dest);
    let count = |sql: &str| -> i64 { dest.conn().query_row(sql, [], |r| r.get(0)).unwrap() };
    assert_eq!(
        count("SELECT count(*) FROM app_meta WHERE key GLOB 'release_*'"),
        0
    );
    for table in DEVICE_LOCAL_TABLES {
        assert_eq!(
            count(&format!("SELECT count(*) FROM {table}")),
            0,
            "{table}"
        );
    }
}

/// Parts of a summary that was never finished are not a summary, and they hold
/// what was said in the meeting.
#[test]
fn unfinished_summaries_never_enter_an_archive() {
    let (f, mut source) = fixture();
    source
        .put_summary_checkpoint("mtg-1", "p:unfinished-key", "unfinished words")
        .unwrap();
    source
        .export_library(&f.archive, &ArchiveOptions::default(), &mut |_| {})
        .unwrap();
    for entry in walk(&f.archive) {
        if let Ok(text) = std::fs::read_to_string(&entry) {
            assert!(!text.contains("unfinished"), "{}", entry.display());
            assert!(!text.contains("summary_checkpoints"), "{}", entry.display());
        }
    }
}

#[test]
fn deleting_a_meeting_keeps_its_release_decisions() {
    // D19: the unlock evidence survives meeting deletion; the row does not.
    let (_f, mut db) = fixture();
    seed_release_state(&db);
    db.delete_meeting("mtg-1").unwrap();
    let count = |sql: &str| -> i64 { db.conn().query_row(sql, [], |r| r.get(0)).unwrap() };
    assert_eq!(count("SELECT count(*) FROM meeting_releases"), 0);
    assert_eq!(count("SELECT count(*) FROM release_decisions"), 1);
    assert_eq!(count("SELECT count(*) FROM release_sent_addresses"), 1);
    assert!(
        db.conn()
            .execute("UPDATE release_decisions SET decision='dropped'", [])
            .is_err(),
        "decisions are append-only"
    );
}

#[test]
fn disclosure_ledger_records_notice_and_rejects_edits() {
    let db = Db::open_in_memory(&DbKey::from_bytes([7; 32])).unwrap();
    db.conn().execute(
        "INSERT INTO meeting_disclosures (id, meeting_id, channel, notice, actor, disclosed_at_ms, recorded_at_ms)
         VALUES ('entry', 'missing', 'chat', 'Recording is on', 'Host', 1, 2)",
        [],
    ).unwrap_err();
    let mut db = db;
    let id = db
        .meetings()
        .create(fotw_store::NewMeeting::new("test", "UTC"))
        .unwrap();
    db.record_disclosure(&id, "chat", "Recording is on", "Host", 1)
        .unwrap();
    let doc = db.export_meeting(&id).unwrap();
    assert_eq!(doc.meeting.disclosed, 1);
    assert_eq!(doc.disclosures[0].notice, "Recording is on");
    assert_eq!(doc.disclosures[0].actor, "Host");
    assert_eq!(doc.disclosures[0].disclosed_at_ms, 1);
    assert!(
        db.conn()
            .execute("UPDATE meeting_disclosures SET notice = 'changed'", [])
            .is_err()
    );
    assert!(
        db.conn()
            .execute("DELETE FROM meeting_disclosures", [])
            .is_err()
    );
    db.delete_meeting(&id).unwrap();
}
