//! Export: the typed documents that make "no lock-in" true (EXP-01, issue #37).
//!
//! Three renderings of one meeting, and one of them is a contract:
//!
//! * **Markdown with YAML frontmatter** — for a human, and specifically for
//!   Obsidian, where the frontmatter is the only reason the file is a *note*
//!   rather than a wall of text.
//! * **Plain text** — the transcript as `[00:12:34 | 11:41:09 AM EDT] Alice: …`.
//! * **JSON, `flyonthewall/meeting@1`** — everything. Every segment, every word
//!   timing, every note anchor, every summary version, all provenance.
//!
//! # `meeting@1` is a public contract
//!
//! Other people's tools will read it. Within `@1` the rules are:
//!
//! * **Additive changes only.** A new field must be `#[serde(default)]` so an
//!   older archive still parses, and must never change the meaning of an
//!   existing one.
//! * **Unknown fields are ignored, not rejected**, so a document written by a
//!   newer build still opens here. What guards against genuinely losing data
//!   that way is [`crate::archive`]'s refusal to import a manifest whose
//!   `schema_version` exceeds this build's.
//! * **JSON keys are exactly the SQLite column names.** Not a stylistic
//!   choice: it is what lets `every_column_of_every_table_appears_in_the_archive`
//!   compare the document against `PRAGMA table_info` with no rename table in
//!   between, so a column added by a future migration and forgotten here fails
//!   CI instead of vanishing from every export.
//!
//! # The security tradeoff, stated plainly
//!
//! The library is SQLCipher-encrypted (§9.1). **Everything this module writes is
//! plaintext.** That is inherent — an export another tool cannot read is not an
//! export — but it means a bulk archive is an unencrypted copy of every meeting
//! the user has ever recorded, sitting in an ordinary directory with ordinary
//! permissions, outside the reach of `delete_meeting`'s byte-scrubbing (§9.6).
//! Every caller-facing surface says so: [`crate::archive`] writes a `README.txt`
//! into the archive root, the manifest carries `"encryption": "none"`, and the
//! CLI requires the user to acknowledge it before writing one.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use rusqlite::types::{FromSql, FromSqlError, FromSqlResult, ToSqlOutput, ValueRef};
use rusqlite::{Row, ToSql, params_from_iter};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::db::Db;
use crate::error::{Result, StoreError};

/// The versioned document kind for a single meeting.
pub const MEETING_SCHEMA: &str = "flyonthewall/meeting@1";

/// Binary column data, carried as base64 in JSON.
///
/// A newtype rather than `Option<String>` on the struct, so that
/// [`SegmentRow::words`] stays a *blob* all the way to the SQL binding and the
/// generated insert needs no special case. It also keeps the JSON key equal to
/// the column name, which the schema-coverage lint depends on.
///
/// `Some(Blob(vec![]))` and `None` are different values and stay different: an
/// empty BLOB is a segment whose word timings are known to be empty, and NULL
/// is a segment whose word timings were never captured.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Blob(pub Vec<u8>);

impl Serialize for Blob {
    fn serialize<S: Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        s.serialize_str(&B64.encode(&self.0))
    }
}

impl<'de> Deserialize<'de> for Blob {
    fn deserialize<D: Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        B64.decode(s.as_bytes())
            .map(Blob)
            .map_err(serde::de::Error::custom)
    }
}

impl ToSql for Blob {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        Ok(ToSqlOutput::Borrowed(ValueRef::Blob(&self.0)))
    }
}

impl FromSql for Blob {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        match value {
            ValueRef::Blob(b) => Ok(Self(b.to_vec())),
            ValueRef::Null => Err(FromSqlError::InvalidType),
            _ => Err(FromSqlError::InvalidType),
        }
    }
}

/// Declare a row type once, and derive from it the column list, the reader and
/// the writer.
///
/// The three drifting apart is the failure this macro exists to prevent: a
/// hand-written `SELECT` that gained a column its `INSERT` did not is exactly
/// how a "lossless" exporter loses a field, and it is invisible at review
/// because both statements look complete on their own.
macro_rules! row_type {
    (
        $(#[$meta:meta])*
        $name:ident, $table:literal,
        pk = [$($pk:literal),* $(,)?],
        exclusive = [$($flag:literal),* $(,)?],
        { $( $(#[$fmeta:meta])* $field:ident : $ty:ty ),* $(,)? }
    ) => {
        $(#[$meta])*
        #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
        pub struct $name {
            $(
                // The column name IS the documentation: the JSON key, the
                // struct field and the SQLite column are the same string by
                // construction, which is the property the schema-coverage
                // lint in `tests/roundtrip.rs` checks.
                #[doc = concat!("`", $table, ".", stringify!($field), "`.")]
                $(#[$fmeta])*
                pub $field: $ty,
            )*
        }

        impl $name {
            /// The table these rows live in.
            pub const TABLE: &'static str = $table;
            /// Column names, in declaration order. Also the JSON key order.
            pub const COLUMNS: &'static [&'static str] = &[ $( stringify!($field) ),* ];
            /// The primary key, which is what "already imported" is judged on.
            pub const PK: &'static [&'static str] = &[ $( $pk ),* ];
            /// Columns governed by a partial unique index that only one row in
            /// the whole library (or the whole meeting) may set.
            pub const EXCLUSIVE: &'static [&'static str] = &[ $( $flag ),* ];

            fn select_list() -> String {
                Self::COLUMNS
                    .iter()
                    .map(|c| format!("\"{c}\""))
                    .collect::<Vec<_>>()
                    .join(", ")
            }

            fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
                let mut i = 0usize;
                $(
                    let $field: $ty = row.get(i)?;
                    #[allow(unused_assignments)]
                    { i += 1; }
                )*
                Ok(Self { $( $field ),* })
            }

            /// `INSERT INTO <table> (...) VALUES (?1, ?2, ...)`.
            fn insert_sql() -> String {
                let placeholders = (1..=Self::COLUMNS.len())
                    .map(|n| format!("?{n}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                format!(
                    "INSERT INTO \"{}\" ({}) VALUES ({placeholders})",
                    Self::TABLE,
                    Self::select_list()
                )
            }

            fn to_sql_values(&self) -> Vec<&dyn ToSql> {
                vec![ $( &self.$field as &dyn ToSql ),* ]
            }
        }
    };
}

row_type!(
    /// A row of `devices`.
    DeviceRow, "devices",
    pk = ["id"], exclusive = ["is_self"], {
        id: String,
        name: String,
        platform: String,
        app_version: String,
        is_self: i64,
        last_seen_at_ms: Option<i64>,
        created_at: i64,
        updated_at: i64,
    }
);

row_type!(
    /// A row of `app_meta`. Local provenance (§9.7), exported anyway: an
    /// archive that drops it is not a complete backup, and deciding on the
    /// user's behalf which of their rows are interesting is how fields go
    /// missing.
    AppMetaRow, "app_meta",
    pk = ["key"], exclusive = [], {
        key: String,
        value: String,
        updated_at: i64,
    }
);

row_type!(
    /// A row of `settings`.
    SettingRow, "settings",
    pk = ["key"], exclusive = [], {
        key: String,
        value: String,
        updated_at: i64,
        lamport: i64,
        origin_device_id: String,
    }
);

row_type!(
    /// An encrypted in-progress note draft, included in explicit library archives.
    SessionNoteRow, "session_notes",
    pk = ["session_id"], exclusive = [], {
        session_id: String,
        started_at_ms: i64,
        revision: i64,
        body_md: String,
        anchors_json: String,
        updated_at_ms: i64,
    }
);

row_type!(
    /// Durable session alias with an observed or final recording clock.
    SessionNoteLinkRow, "session_note_links",
    pk = ["session_id"], exclusive = ["meeting_id"], {
        session_id: String,
        meeting_id: String,
        started_at_ms: i64,
        elapsed_ms: i64,
        #[serde(default = "final_clock_default")]
        clock_is_final: i64,
    }
);

fn final_clock_default() -> i64 {
    1
}

row_type!(
    /// Immutable source/provider provenance for a durable speech transcript.
    SpeechEpochRow, "speech_epochs",
    pk = ["id"], exclusive = [], {
        id: String,
        meeting_id: String,
        transcript_id: String,
        session_id: String,
        source: String,
        epoch: i64,
        from_sample: i64,
        provider: String,
        model: String,
        revision: Option<String>,
        capabilities_json: String,
        reason: Option<String>,
    }
);

row_type!(
    /// Original immutable inference payload; projected text can be corrected.
    SpeechReceiptRow, "speech_receipts",
    pk = ["id"], exclusive = [], {
        id: String,
        meeting_id: String,
        transcript_id: String,
        epoch_id: String,
        from_sample: i64,
        through_sample: i64,
        payload_json: String,
    }
);

row_type!(
    /// A post-meeting cleanup job (#246): its plan, progress, which transcript
    /// was live and which one it produced, and the engines' provenance.
    PostPassJobRow, "post_pass_jobs",
    pk = ["meeting_id"], exclusive = [], {
        meeting_id: String,
        state: String,
        created_at_ms: i64,
        updated_at_ms: i64,
        plan_json: String,
        progress_permille: i64,
        live_transcript_id: Option<String>,
        cleaned_transcript_id: Option<String>,
        provenance_json: Option<String>,
        detail: Option<String>,
    }
);

row_type!(
    /// One checkpointed window of a pending cleanup job (#246).
    PostPassWindowRow, "post_pass_windows",
    pk = ["id"], exclusive = [], {
        id: String,
        meeting_id: String,
        channel: String,
        idx: i64,
        words_json: String,
    }
);

row_type!(
    /// A row of `folders`.
    FolderRow, "folders",
    pk = ["id"], exclusive = [], {
        id: String,
        name: String,
        parent_id: Option<String>,
        sort_key: String,
        created_at: i64,
        updated_at: i64,
        lamport: i64,
        origin_device_id: String,
    }
);

row_type!(
    /// A row of `templates`. The database side of a template; the *files*
    /// (issue #36) travel separately in the archive's `templates/` directory.
    TemplateRow, "templates",
    pk = ["id"], exclusive = ["is_default"], {
        id: String,
        name: String,
        body_md: String,
        is_builtin: i64,
        is_default: i64,
        created_at: i64,
        updated_at: i64,
        lamport: i64,
        origin_device_id: String,
    }
);

row_type!(
    /// A row of `people`.
    PersonRow, "people",
    pk = ["id"], exclusive = [], {
        id: String,
        display_name: String,
        email: Option<String>,
        is_self: i64,
        voice_label: Option<String>,
        created_at: i64,
        updated_at: i64,
        lamport: i64,
        origin_device_id: String,
    }
);

row_type!(
    /// A row of `tags`.
    TagRow, "tags",
    pk = ["id"], exclusive = [], {
        id: String,
        name: String,
        color: Option<String>,
        created_at: i64,
        updated_at: i64,
        lamport: i64,
        origin_device_id: String,
    }
);

row_type!(
    /// A row of `tombstones`. Identity only, never content (§9.6).
    TombstoneRow, "tombstones",
    pk = ["id"], exclusive = [], {
        id: String,
        kind: String,
        deleted_at: i64,
        origin_device_id: String,
        lamport: i64,
    }
);

row_type!(
    /// A row of `meetings`.
    MeetingRow, "meetings",
    pk = ["id"], exclusive = [], {
        id: String,
        title: String,
        started_at_ms: i64,
        ended_at_ms: Option<i64>,
        duration_ms: Option<i64>,
        tz: String,
        folder_id: Option<String>,
        template_id: Option<String>,
        calendar_uid: Option<String>,
        calendar_source: Option<String>,
        meeting_url: Option<String>,
        app_hint: Option<String>,
        state: String,
        language: Option<String>,
        disclosed: i64,
        retain_audio: String,
        retain_audio_days: Option<i64>,
        created_at: i64,
        updated_at: i64,
        lamport: i64,
        origin_device_id: String,
        /// What the last enrichment pass found (#74). Added by migration 0003,
        /// so `#[serde(default)]`: an archive written before it must still
        /// import, per the additive rule in the module docs.
        ///
        /// This is *device-local* state — which binary the daemon on that
        /// machine could resolve — and it rides the archive anyway, because
        /// the column-coverage guard makes `meeting@1` mean "every column of
        /// `meetings`" with no exceptions anyone has to remember. The
        /// consequence, stated rather than discovered later: an import carries
        /// the exporting machine's diagnosis, and the first enrichment pass on
        /// the importing machine replaces it with the truth there.
        #[serde(default)]
        enrich_status: Option<String>,
        /// The reason behind `enrich_status`. Same additive rule, and the same
        /// untrusted-text caveat as the column it mirrors: for `failed` it is
        /// an engine's own stderr.
        #[serde(default)]
        enrich_detail: Option<String>,
        /// Final capture health. Older meeting@1 documents have no report.
        #[serde(default)]
        capture_status: Option<String>,
        /// Per-leg capture degradation and shutdown warnings.
        #[serde(default)]
        capture_detail: Option<String>,
        #[serde(default)]
        delete_after_ms: Option<i64>,
    }
);

row_type!(
    /// A row of `meeting_disclosures`.
    DisclosureRow, "meeting_disclosures",
    pk = ["id"], exclusive = [], {
        id: String,
        meeting_id: String,
        channel: String,
        notice: String,
        actor: String,
        disclosed_at_ms: i64,
        recorded_at_ms: i64,
    }
);

row_type!(
    /// A row of `meeting_participants`.
    ParticipantRow, "meeting_participants",
    pk = ["id"], exclusive = [], {
        id: String,
        meeting_id: String,
        person_id: Option<String>,
        display_name: String,
        email: Option<String>,
        role: Option<String>,
        speaker_label: Option<String>,
        created_at: i64,
        updated_at: i64,
        lamport: i64,
        origin_device_id: String,
    }
);

row_type!(
    /// A row of `meeting_tags`.
    MeetingTagRow, "meeting_tags",
    pk = ["meeting_id", "tag_id"], exclusive = [], {
        meeting_id: String,
        tag_id: String,
        created_at: i64,
        lamport: i64,
        origin_device_id: String,
    }
);

row_type!(
    /// A row of `transcripts`. Every transcript, not only the primary: §9.3
    /// keeps them all so re-transcribing does not destroy the old one, and an
    /// export that kept only the primary would undo that.
    TranscriptRow, "transcripts",
    pk = ["id"], exclusive = ["is_primary"], {
        id: String,
        meeting_id: String,
        provider: String,
        model: String,
        is_primary: i64,
        language: Option<String>,
        audio_ms: Option<i64>,
        cost_micros: Option<i64>,
        raw_response_rel_path: Option<String>,
        created_at: i64,
        updated_at: i64,
        lamport: i64,
        origin_device_id: String,
    }
);

row_type!(
    /// A row of `segments`, word timings included.
    SegmentRow, "segments",
    pk = ["id"], exclusive = [], {
        id: String,
        transcript_id: String,
        meeting_id: String,
        idx: i64,
        start_ms: i64,
        end_ms: i64,
        channel: String,
        speaker_label: Option<String>,
        person_id: Option<String>,
        text: String,
        confidence: Option<f64>,
        is_final: i64,
        /// zstd'd JSON word timings, base64 in the document.
        words: Option<Blob>,
    }
);

row_type!(
    /// A row of `notes`.
    NoteRow, "notes",
    pk = ["id"], exclusive = [], {
        id: String,
        meeting_id: String,
        body_md: String,
        created_at: i64,
        updated_at: i64,
        lamport: i64,
        origin_device_id: String,
    }
);

row_type!(
    /// A row of `note_anchors` — the alignment between a note block and the
    /// moment it was typed. Without these the augmentation feature degrades to
    /// plain summarisation, so they are load-bearing rather than incidental.
    NoteAnchorRow, "note_anchors",
    pk = ["id"], exclusive = [], {
        id: String,
        note_id: String,
        meeting_id: String,
        block_idx: i64,
        block_text: String,
        typed_at_ms: i64,
    }
);

row_type!(
    /// A row of `summaries`. Every version.
    SummaryRow, "summaries",
    pk = ["id"], exclusive = ["is_current"], {
        id: String,
        meeting_id: String,
        version: i64,
        /// The template identifier recorded when the summary was generated.
        #[serde(default)]
        template_id: Option<String>,
        transcript_id: Option<String>,
        provider: String,
        model: String,
        prompt_hash: String,
        #[serde(default)]
        map_reduced: Option<bool>,
        body_md: String,
        coverage: Option<f64>,
        input_tokens: Option<i64>,
        output_tokens: Option<i64>,
        cost_micros: Option<i64>,
        /// Which segments each line cites, as stored.
        #[serde(default)]
        sources: Option<String>,
        is_current: i64,
        created_at: i64,
        origin_device_id: String,
    }
);

row_type!(
    /// A version of a purpose-aware sharing draft.
    DocumentRow, "meeting_documents",
    pk = ["id"], exclusive = [], {
        id: String,
        meeting_id: String,
        version: i64,
        document_json: String,
        created_at: i64,
    }
);

row_type!(
    /// A row of `action_items`.
    ActionItemRow, "action_items",
    pk = ["id"], exclusive = [], {
        id: String,
        meeting_id: String,
        summary_id: Option<String>,
        kind: String,
        text: String,
        owner_person_id: Option<String>,
        owner_label: Option<String>,
        due_ms: Option<i64>,
        due_raw: Option<String>,
        confidence: String,
        evidence_segment_ids: String,
        evidence_quote: Option<String>,
        status: String,
        created_at: i64,
        updated_at: i64,
        lamport: i64,
        origin_device_id: String,
    }
);

row_type!(
    /// A row of `recordings` — the audio *metadata*. The bytes themselves are
    /// opt-in and travel under the archive's `media/` directory.
    RecordingRow, "recordings",
    pk = ["id"], exclusive = [], {
        id: String,
        meeting_id: String,
        channel: String,
        rel_path: String,
        codec: String,
        container: String,
        sample_rate: i64,
        channels: i64,
        bitrate_bps: i64,
        duration_ms: Option<i64>,
        bytes: Option<i64>,
        sha256: Option<String>,
        encrypted: i64,
        state: String,
        purge_after_ms: Option<i64>,
        created_at: i64,
        updated_at: i64,
        deleted_at: Option<i64>,
        lamport: i64,
        origin_device_id: String,
    }
);

/// Everything one meeting is.
///
/// Serialized as `flyonthewall/meeting@1`. `notes` is a list even though
/// `notes` has `UNIQUE (meeting_id)` and therefore holds at most one row: the
/// shape stays the same whether or not a note exists, which is one fewer
/// special case for a third-party reader and one fewer branch here.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MeetingDoc {
    /// Always [`MEETING_SCHEMA`].
    pub schema: String,
    /// The meeting row.
    pub meeting: MeetingRow,
    /// Append-only attestations of disclosure and Start acknowledgement.
    #[serde(default)]
    pub disclosures: Vec<DisclosureRow>,
    /// Attendees.
    pub participants: Vec<ParticipantRow>,
    /// Tag links.
    pub meeting_tags: Vec<MeetingTagRow>,
    /// The tag definitions those links point at, and the owning folder.
    ///
    /// Denormalised on purpose, and the only denormalised data in the format.
    /// A single-meeting export has no manifest beside it, so without these a
    /// `meeting@1` document would name its folder and its tags by UUID and
    /// nothing could resolve them -- which would make the per-meeting JSON
    /// (EXP-01) strictly less useful than the Markdown next to it.
    ///
    /// The library importer does **not** insert these: `library.json` is
    /// authoritative for tables shared between meetings, and inserting them
    /// twice would only make the idempotency counters lie.
    pub tags: Vec<TagRow>,
    /// The meeting's folder, resolved. See [`MeetingDoc::tags`].
    pub folder: Option<FolderRow>,
    /// Every transcript.
    pub transcripts: Vec<TranscriptRow>,
    /// Every segment of every transcript.
    pub segments: Vec<SegmentRow>,
    /// Source/provider history. Absent in archives preceding durable speech.
    #[serde(default)]
    pub speech_epochs: Vec<SpeechEpochRow>,
    /// Original interval receipts for idempotent recovery after import.
    #[serde(default)]
    pub speech_receipts: Vec<SpeechReceiptRow>,
    /// The post-meeting cleanup job. Absent in older archives.
    #[serde(default)]
    pub post_pass_jobs: Vec<PostPassJobRow>,
    /// A pending cleanup's checkpoints. Absent in older archives.
    #[serde(default)]
    pub post_pass_windows: Vec<PostPassWindowRow>,
    /// The note document, if there is one.
    pub notes: Vec<NoteRow>,
    /// Its anchors.
    pub note_anchors: Vec<NoteAnchorRow>,
    /// Every summary version.
    pub summaries: Vec<SummaryRow>,
    /// Every sharing draft and saved revision. Absent in older archives.
    #[serde(default)]
    pub documents: Vec<DocumentRow>,
    /// Extracted items.
    pub action_items: Vec<ActionItemRow>,
    /// Audio metadata.
    pub recordings: Vec<RecordingRow>,
}

/// The two flavors a clipboard write carries (EXP-02).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Clipboard {
    /// `text/plain` — what lands in an editor.
    pub text: String,
    /// `text/html` — what lands in Slack or Notion.
    pub html: String,
}

impl Db {
    /// Everything stored about one meeting, as [`MeetingDoc`].
    ///
    /// # Errors
    ///
    /// [`StoreError::NotFound`] if there is no such meeting, so that an
    /// export of a mistyped id is a failure rather than an empty file the user
    /// discovers is empty months later.
    pub fn export_meeting(&self, meeting_id: &str) -> Result<MeetingDoc> {
        let meeting = self
            .fetch_one::<MeetingRow>("WHERE id = ?1", &[&meeting_id])?
            .ok_or_else(|| StoreError::NotFound {
                kind: "meeting",
                id: meeting_id.to_owned(),
            })?;

        Ok(MeetingDoc {
            schema: MEETING_SCHEMA.to_owned(),
            meeting,
            disclosures: self.fetch_by_meeting("ORDER BY recorded_at_ms, id", meeting_id)?,
            participants: self.fetch_by_meeting("ORDER BY id", meeting_id)?,
            meeting_tags: self.fetch_by_meeting("ORDER BY tag_id", meeting_id)?,
            tags: self.fetch_where(
                "WHERE id IN (SELECT tag_id FROM meeting_tags WHERE meeting_id = ?1) ORDER BY name",
                &[&meeting_id],
            )?,
            folder: self
                .fetch_where::<FolderRow>(
                    "WHERE id = (SELECT folder_id FROM meetings WHERE id = ?1)",
                    &[&meeting_id],
                )?
                .into_iter()
                .next(),
            transcripts: self.fetch_by_meeting("ORDER BY id", meeting_id)?,
            segments: self.fetch_by_meeting("ORDER BY transcript_id, idx", meeting_id)?,
            speech_epochs: self.fetch_by_meeting("ORDER BY session_id,source,epoch", meeting_id)?,
            speech_receipts: self.fetch_by_meeting("ORDER BY epoch_id,from_sample", meeting_id)?,
            post_pass_jobs: self.fetch_by_meeting("ORDER BY meeting_id", meeting_id)?,
            post_pass_windows: self.fetch_by_meeting("ORDER BY channel, idx", meeting_id)?,
            notes: self.fetch_by_meeting("ORDER BY id", meeting_id)?,
            note_anchors: self.fetch_by_meeting("ORDER BY note_id, block_idx", meeting_id)?,
            summaries: self.fetch_by_meeting("ORDER BY version", meeting_id)?,
            documents: self.fetch_by_meeting("ORDER BY version", meeting_id)?,
            action_items: self.fetch_by_meeting("ORDER BY id", meeting_id)?,
            recordings: self.fetch_by_meeting("ORDER BY channel", meeting_id)?,
        })
    }
}

/// Read and write one row type generically.
///
/// A trait rather than more macro output, so the archive writer can say
/// "select every row of this table" once instead of eighteen times.
pub(crate) trait TableRow: Sized + Serialize {
    /// The table.
    const TABLE_NAME: &'static str;
    /// Column names.
    const COLUMN_NAMES: &'static [&'static str];
    /// Primary-key column names — how "is this row already here?" is asked.
    const PK_COLUMNS: &'static [&'static str];
    /// Columns behind a partial unique index that at most one row may set:
    /// `templates.is_default`, `summaries.is_current`,
    /// `transcripts.is_primary`, `devices.is_self`. These are the constraints
    /// two independent libraries can both satisfy and not jointly satisfy, and
    /// the reason the importer has a demotion path at all.
    const EXCLUSIVE_FLAGS: &'static [&'static str];
    /// Read from a row.
    fn read(row: &Row<'_>) -> rusqlite::Result<Self>;
    /// `SELECT <cols> FROM <table>`.
    fn select_prefix() -> String;
    /// `INSERT INTO <table> (<cols>) VALUES (?1, ...)`.
    fn insert_statement() -> String;
    /// Bindable values, in column order.
    fn values(&self) -> Vec<&dyn ToSql>;

    /// The primary-key values, in `PK_COLUMNS` order.
    ///
    /// # Panics
    ///
    /// If a declared primary-key column is not one of the row's columns, which
    /// is a typo in the declaration and is caught by the first test that
    /// touches the table.
    fn pk_values(&self) -> Vec<&dyn ToSql> {
        let all = self.values();
        Self::PK_COLUMNS
            .iter()
            .map(|pk| {
                let i = Self::COLUMN_NAMES
                    .iter()
                    .position(|c| c == pk)
                    .unwrap_or_else(|| {
                        panic!("{}: primary key `{pk}` is not a column", Self::TABLE_NAME)
                    });
                all[i]
            })
            .collect()
    }

    /// The same values, with every exclusive flag forced to 0.
    fn values_with_flags_cleared(&self) -> Vec<&dyn ToSql> {
        static ZERO: i64 = 0;
        let mut all = self.values();
        for flag in Self::EXCLUSIVE_FLAGS {
            if let Some(i) = Self::COLUMN_NAMES.iter().position(|c| c == flag) {
                all[i] = &ZERO;
            }
        }
        all
    }

    /// The row's identity as text, for a report a human reads.
    fn pk_display(&self) -> String {
        let v = serde_json::to_value(self).unwrap_or(serde_json::Value::Null);
        Self::PK_COLUMNS
            .iter()
            .map(|c| match v.get(*c) {
                Some(serde_json::Value::String(s)) => s.clone(),
                Some(other) => other.to_string(),
                None => String::new(),
            })
            .collect::<Vec<_>>()
            .join("/")
    }
}

macro_rules! impl_table_row {
    ($($name:ident),* $(,)?) => {
        $(
            impl TableRow for $name {
                const TABLE_NAME: &'static str = Self::TABLE;
                const COLUMN_NAMES: &'static [&'static str] = Self::COLUMNS;
                const PK_COLUMNS: &'static [&'static str] = Self::PK;
                const EXCLUSIVE_FLAGS: &'static [&'static str] = Self::EXCLUSIVE;
                fn read(row: &Row<'_>) -> rusqlite::Result<Self> { Self::from_row(row) }
                fn select_prefix() -> String {
                    format!("SELECT {} FROM \"{}\" ", Self::select_list(), Self::TABLE)
                }
                fn insert_statement() -> String { Self::insert_sql() }
                fn values(&self) -> Vec<&dyn ToSql> { self.to_sql_values() }
            }
        )*
    };
}

impl_table_row!(
    DeviceRow,
    AppMetaRow,
    SettingRow,
    SessionNoteRow,
    SessionNoteLinkRow,
    FolderRow,
    TemplateRow,
    PersonRow,
    TagRow,
    TombstoneRow,
    MeetingRow,
    ParticipantRow,
    MeetingTagRow,
    TranscriptRow,
    SegmentRow,
    SpeechEpochRow,
    SpeechReceiptRow,
    PostPassJobRow,
    PostPassWindowRow,
    DisclosureRow,
    NoteRow,
    NoteAnchorRow,
    SummaryRow,
    DocumentRow,
    ActionItemRow,
    RecordingRow,
);

impl Db {
    pub(crate) fn fetch_all<T: TableRow>(&self, suffix: &str) -> Result<Vec<T>> {
        self.fetch_where::<T>(suffix, &[])
    }

    pub(crate) fn fetch_where<T: TableRow>(
        &self,
        suffix: &str,
        params: &[&dyn ToSql],
    ) -> Result<Vec<T>> {
        let sql = format!("{}{suffix}", T::select_prefix());
        let conn = self.conn();
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(params.iter()), |r| T::read(r))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    fn fetch_one<T: TableRow>(&self, suffix: &str, params: &[&dyn ToSql]) -> Result<Option<T>> {
        Ok(self.fetch_where::<T>(suffix, params)?.into_iter().next())
    }

    fn fetch_by_meeting<T: TableRow>(&self, order: &str, meeting_id: &str) -> Result<Vec<T>> {
        self.fetch_where::<T>(&format!("WHERE meeting_id = ?1 {order}"), &[&meeting_id])
    }
}

// ------------------------------------------------------------------ renderers

impl MeetingDoc {
    /// Serialize as pretty-printed `meeting@1`.
    ///
    /// # Panics
    ///
    /// Never in practice: every field is a plain scalar or a `Vec` of them, and
    /// `serde_json` only fails on maps with non-string keys or on a `f64` that
    /// is NaN — neither of which SQLite can produce here.
    #[must_use]
    pub fn to_json_pretty(&self) -> String {
        let mut value = serde_json::to_value(self).expect("meeting@1 is always serializable");
        value["speech_origin_ms"] = serde_json::json!(self.speech_origin_ms());
        serde_json::to_string_pretty(&value).expect("meeting@1 is always serializable")
    }

    /// Parse a `meeting@1` document.
    ///
    /// # Errors
    ///
    /// [`StoreError::InvalidArgument`] with the JSON parser's message, and a
    /// refusal if the `schema` field names a document kind this build does not
    /// understand — guessing at an unknown format is how half a meeting gets
    /// imported.
    pub fn from_json(text: &str) -> Result<Self> {
        let doc: Self = serde_json::from_str(text)
            .map_err(|e| StoreError::InvalidArgument(format!("not a meeting@1 document: {e}")))?;
        if doc.schema != MEETING_SCHEMA {
            return Err(StoreError::InvalidArgument(format!(
                "expected a `{MEETING_SCHEMA}` document, found `{}`",
                doc.schema
            )));
        }
        Ok(doc)
    }

    /// Earliest recognized speech in the authoritative transcript. Canonical
    /// offsets stay capture-relative; this origin is presentation metadata.
    #[must_use]
    pub fn speech_origin_ms(&self) -> Option<i64> {
        self.primary_segments().first().map(|s| s.start_ms)
    }

    fn primary_transcript(&self) -> Option<&TranscriptRow> {
        self.transcripts
            .iter()
            .find(|t| t.is_primary != 0)
            .or_else(|| self.transcripts.first())
    }

    fn primary_segments(&self) -> Vec<&SegmentRow> {
        self.primary_transcript()
            .map(|p| self.segments_of(&p.id))
            .unwrap_or_default()
    }

    fn segments_of(&self, transcript_id: &str) -> Vec<&SegmentRow> {
        let mut rows: Vec<_> = self
            .segments
            .iter()
            .filter(|s| s.transcript_id == transcript_id && !s.text.trim().is_empty())
            .collect();
        rows.sort_by_key(|s| (s.start_ms, s.idx));
        rows
    }

    /// A finished post-meeting cleanup (#246) and the version it is not
    /// showing: `(job, other transcript, whether the cleaned one is shown)`.
    fn cleanup_versions(&self) -> Option<(&PostPassJobRow, &TranscriptRow, bool)> {
        let job = self.post_pass_jobs.iter().find(|j| j.state == "done")?;
        let cleaned = job.cleaned_transcript_id.as_deref()?;
        let live = job.live_transcript_id.as_deref()?;
        let primary = self.primary_transcript()?;
        let cleaned_shown = primary.id == cleaned;
        if !cleaned_shown && primary.id != live {
            return None;
        }
        let other = if cleaned_shown { live } else { cleaned };
        let other = self.transcripts.iter().find(|t| t.id == other)?;
        Some((job, other, cleaned_shown))
    }

    /// Both transcript versions and where each came from.
    fn versions_text(&self, markdown: bool) -> String {
        let Some((job, other, cleaned_shown)) = self.cleanup_versions() else {
            return String::new();
        };
        let field = |value: &str| export_metadata(value, markdown);
        let provenance: serde_json::Value = job
            .provenance_json
            .as_deref()
            .and_then(|p| serde_json::from_str(p).ok())
            .unwrap_or_default();
        let engines = ["asr", "vad", "diarizer"]
            .iter()
            .filter_map(|k| provenance["engines"][k].as_str())
            .map(field)
            .collect::<Vec<_>>()
            .join(", ");
        let labels = if provenance["speaker_labels"] == true {
            "with speaker labels"
        } else {
            "without speaker labels"
        };
        let live = if cleaned_shown {
            other
        } else {
            self.primary_transcript().unwrap_or(other)
        };
        let mut out = String::from(if markdown {
            "## Transcript versions\n\n"
        } else {
            "Transcript versions\n\n"
        });
        out.push_str(&format!(
            "- Cleaned{}: re-transcribed on this Mac after the meeting from the saved audio ({engines}), in {} s windows with {} s overlap, {labels}.\n",
            if cleaned_shown { " (shown above)" } else { "" },
            provenance["window_ms"].as_u64().unwrap_or(0) / 1000,
            provenance["overlap_ms"].as_u64().unwrap_or(0) / 1000,
        ));
        out.push_str(&format!(
            "- Live{}: transcribed during the meeting by {} / {}.\n",
            if cleaned_shown { "" } else { " (shown above)" },
            field(&live.provider),
            field(&live.model),
        ));
        if let Some(detail) = job.detail.as_deref().filter(|d| !d.is_empty()) {
            out.push_str(&format!("- Note: {}.\n", field(detail)));
        }
        out.push('\n');
        out
    }

    /// The version not shown, under its own heading.
    fn other_version_text(&self, markdown: bool) -> String {
        let Some((_, other, cleaned_shown)) = self.cleanup_versions() else {
            return String::new();
        };
        let lines = self.lines_of(
            &self.segments_of(&other.id),
            if markdown { "- " } else { "" },
        );
        if lines.is_empty() {
            return String::new();
        }
        let title = if cleaned_shown {
            "Live transcript"
        } else {
            "Cleaned transcript"
        };
        if markdown {
            format!("\n## {title}\n\n{lines}")
        } else {
            format!("\n{title}\n\n{lines}")
        }
    }

    /// The summary the UI shows, if there is one.
    #[must_use]
    pub fn current_summary(&self) -> Option<&SummaryRow> {
        self.summaries
            .iter()
            .find(|s| s.is_current != 0)
            .or_else(|| self.summaries.iter().max_by_key(|s| s.version))
    }

    /// A one-line description for OKF frontmatter.
    ///
    /// The first substantive line of the summary — skipping headings, quoted
    /// lines and blank lines — bounded so the frontmatter stays a scalar; the
    /// title when the summary has no such line or there is no summary yet; a
    /// constant when there is neither.
    fn okf_description(&self) -> String {
        const BUDGET: usize = 200;
        let from_summary = self.current_summary().and_then(|s| {
            s.body_md
                .lines()
                .map(str::trim)
                // Lines starting with `>` are skipped along with headings and
                // blanks: a low-grounding summary opens with a `> [!WARNING]`
                // banner, and taking it made the marker the whole description
                // (#105). The test is the first character only, so a prose
                // line that happens to start with `>` is skipped too.
                .find(|line| !line.is_empty() && !line.starts_with('#') && !line.starts_with('>'))
                .map(ToOwned::to_owned)
        });
        let text = from_summary
            .filter(|s| !s.is_empty())
            .or_else(|| Some(self.meeting.title.clone()).filter(|t| !t.is_empty()))
            .unwrap_or_else(|| "Meeting transcript".to_owned());
        if text.chars().count() <= BUDGET {
            return text;
        }
        let cut: String = text.chars().take(BUDGET - 1).collect();
        let cut = cut.rfind(' ').map_or(cut.as_str(), |i| &cut[..i]);
        format!("{cut}…")
    }

    /// Markdown with YAML frontmatter — a valid Obsidian note (EXP-01).
    #[must_use]
    pub fn to_markdown(&self) -> String {
        let m = &self.meeting;
        let mut out = String::from("---\n");
        if let Some(origin) = self.speech_origin_ms() {
            out.push_str(&format!(
                "speech_origin_ms: {origin}\ntimestamp_basis: first_speech\n"
            ));
        }
        // `type` is the one field OKF (Google's Open Knowledge Format) requires
        // on every concept, so a repo of these files is an agent-consumable
        // bundle rather than a pile of notes. It is additive YAML that Obsidian
        // ignores, so the same file is still a valid note (EXP-01).
        out.push_str("type: meeting-transcript\n");
        out.push_str(&format!("id: {}\n", yaml_scalar(&m.id)));
        out.push_str(&format!("title: {}\n", yaml_scalar(&m.title)));
        // OKF's recommended one-line summary — the first real line of the
        // generated summary, or the title, so a listing can show what the
        // meeting was about without opening it.
        out.push_str(&format!(
            "description: {}\n",
            yaml_scalar(&self.okf_description())
        ));
        out.push_str(&format!(
            "date: {}\n",
            yaml_scalar(&iso_date(m.started_at_ms))
        ));
        out.push_str(&format!("started_at_ms: {}\n", m.started_at_ms));
        match m.duration_ms {
            Some(duration) => out.push_str(&format!("duration: {}\n", yaml_scalar(&hms(duration)))),
            None => out.push_str("duration: null\n"),
        }
        out.push_str(&format!("timezone: {}\n", yaml_scalar(&m.tz)));
        out.push_str("attendees:\n");
        for p in &self.participants {
            out.push_str(&format!("  - {}\n", yaml_scalar(&p.display_name)));
        }
        // Names, not UUIDs: an Obsidian note tagged `018f-...` is a note with
        // no tags. `tags` above carries the definitions so this resolves even
        // for a single meeting exported on its own.
        out.push_str("tags:\n");
        for t in &self.tags {
            out.push_str(&format!("  - {}\n", yaml_scalar(&t.name)));
        }
        out.push_str(&format!(
            "folder: {}\n",
            yaml_scalar(self.folder.as_ref().map_or("", |f| f.name.as_str()))
        ));
        // §11: whether participants were told is part of the record, so it
        // travels with the note rather than living only in the app.
        out.push_str(&format!("disclosed: {}\n", m.disclosed != 0));
        // OKF provenance: who produced the derived content and when. Only when
        // a summary exists — a transcript-only export was not model-generated,
        // and claiming otherwise would be the dishonest kind of metadata.
        if let Some(s) = self.current_summary() {
            let by = if s.model.trim().is_empty() {
                s.provider.clone()
            } else {
                format!("{} {}", s.provider, s.model)
            };
            out.push_str("generated:\n");
            out.push_str(&format!("  by: {}\n", yaml_scalar(&by)));
            out.push_str(&format!("  at: {}\n", yaml_scalar(&iso_date(s.created_at))));
        }
        out.push_str("---\n\n");

        out.push_str(&format!(
            "# {}\n\n",
            if m.title.is_empty() {
                "Untitled meeting"
            } else {
                &m.title
            }
        ));

        if let Some(s) = self.current_summary() {
            out.push_str(s.body_md.trim_end());
            out.push_str("\n\n");
        }

        if let Some(note) = self.notes.first()
            && !note.body_md.trim().is_empty()
        {
            out.push_str("## Notes\n\n");
            out.push_str(note.body_md.trim_end());
            out.push_str("\n\n");
        }

        if !self.action_items.is_empty() {
            out.push_str("## Action items\n\n");
            for item in &self.action_items {
                let owner = item
                    .owner_label
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .map_or(String::new(), |o| format!(" — {o}"));
                let done = if item.status == "done" { "x" } else { " " };
                out.push_str(&format!("- [{done}] {}{owner}\n", item.text));
            }
            out.push('\n');
        }

        if let Some(detail) = &m.capture_detail {
            out.push_str("## Capture diagnostics\n\n");
            for warning in detail.lines() {
                out.push_str(&format!("- {}\n", export_metadata(warning, true)));
            }
            out.push('\n');
        }

        out.push_str(&self.speech_history_text(true));
        out.push_str(&self.versions_text(true));
        if !self.segments.is_empty() {
            out.push_str("## Transcript\n\n");
            out.push_str(&self.transcript_lines("- "));
            out.push_str(&self.other_version_text(true));
            out.push('\n');
        }
        out
    }

    /// The transcript as `[00:12:34 | 11:41:09 AM EDT] Alice: …` (issue #37).
    #[must_use]
    pub fn to_plain_text(&self) -> String {
        let m = &self.meeting;
        let mut out = String::new();
        out.push_str(&format!(
            "{}\n{}\n\n",
            if m.title.is_empty() {
                "Untitled meeting"
            } else {
                &m.title
            },
            iso_date(m.started_at_ms)
        ));
        if let Some(detail) = &m.capture_detail {
            out.push_str("Capture diagnostics\n\n");
            out.push_str(detail);
            out.push_str("\n\n");
        }
        out.push_str(&self.speech_history_text(false));
        out.push_str(&self.versions_text(false));
        out.push_str(&self.transcript_lines(""));
        out.push_str(&self.other_version_text(false));
        out
    }

    // Actual recorded facts only; this section never becomes transcript words.
    fn speech_history_text(&self, markdown: bool) -> String {
        let mut epochs: Vec<_> = self
            .speech_epochs
            .iter()
            .filter(|e| {
                self.primary_transcript()
                    .is_some_and(|t| e.transcript_id == t.id)
                    && e.meeting_id == self.meeting.id
            })
            .collect();
        epochs.sort_by(|a, b| (&a.source, a.epoch).cmp(&(&b.source, b.epoch)));
        let mut out = String::from(if markdown {
            "## Transcription sources\n\n"
        } else {
            "Transcription sources\n\n"
        });
        if epochs.is_empty() {
            out.push_str("Engine history was not recorded for this transcript.\n\n");
            return out;
        }
        out.push_str("Times use the original recording clock. Processed audio does not guarantee a complete or accurate transcript.\n\n");
        let mut boundaries = std::collections::BTreeMap::<&str, i64>::new();
        for receipt in &self.speech_receipts {
            if receipt.meeting_id == self.meeting.id
                && self
                    .primary_transcript()
                    .is_some_and(|t| receipt.transcript_id == t.id)
            {
                boundaries
                    .entry(receipt.epoch_id.as_str())
                    .and_modify(|end| *end = (*end).max(receipt.through_sample))
                    .or_insert(receipt.through_sample);
            }
        }
        let field = |value: &str| export_metadata(value, markdown);
        for epoch in epochs {
            let source = if epoch.source == "mic" {
                "Microphone"
            } else {
                "System audio"
            };
            out.push_str(&format!(
                "- {source}: {} / {}. ",
                field(&epoch.provider),
                field(&epoch.model)
            ));
            let from = hms(epoch.from_sample / 16);
            if let Some(through) = boundaries
                .get(epoch.id.as_str())
                .filter(|end| **end > epoch.from_sample)
            {
                out.push_str(&format!("Audio processed {from}–{}. ", hms(through / 16)));
            } else {
                out.push_str(&format!(
                    "Engine selected at {from}; no confirmed processed audio. "
                ));
            }
            if let Some(reason) = &epoch.reason {
                let friendly = match reason.as_str() {
                    "transport_budget" => "network retry budget exhausted",
                    "terminal_provider" => "provider refused the request",
                    "provider_configuration" => "provider configuration failed",
                    "replay_gap" => "cloud replay coverage unavailable",
                    "manual" => "manual provider change",
                    _ => reason,
                };
                out.push_str(&format!("Provider change: {}. ", field(friendly)));
            }
            if let Ok(capabilities) =
                serde_json::from_str::<serde_json::Value>(&epoch.capabilities_json)
            {
                if capabilities["diarization"] == "none" {
                    out.push_str("Speaker labels unavailable. ");
                }
                if capabilities["wordTimestamps"] == "none" {
                    out.push_str("Word timing unavailable. ");
                }
            } else {
                out.push_str("Capability metadata unavailable. ");
            }
            if epoch.epoch > 0 && epoch.source == "system" {
                out.push_str("Speaker identities are separate for each engine. ");
            }
            if let Some(revision) = &epoch.revision {
                out.push_str(&format!("Model revision: {}.", field(revision)));
            } else {
                out.push_str("Model revision not recorded.");
            }
            out.push('\n');
        }
        out.push('\n');
        out
    }

    /// `[00:12:34 | 11:41:09 AM EDT] Alice: …`, one segment per line.
    ///
    /// `prefix` is `"- "` for Markdown and empty for plain text, and that is
    /// not cosmetic: CommonMark joins consecutive lines into one paragraph, so
    /// a Markdown transcript written as bare lines renders in Obsidian as a
    /// single wall of text with the timestamps buried mid-sentence. List items
    /// are the only form that survives every renderer.
    fn transcript_lines(&self, prefix: &str) -> String {
        self.lines_of(&self.primary_segments(), prefix)
    }

    fn lines_of(&self, rows: &[&SegmentRow], prefix: &str) -> String {
        let rows = rows.to_vec();
        let Some(origin) = rows.first().map(|s| s.start_ms) else {
            return String::new();
        };
        let mut lines = String::from("Time since first speech\n\n");
        let clock = TranscriptClock::new(self.meeting.started_at_ms);
        for s in rows {
            let who = s
                .speaker_label
                .as_deref()
                .filter(|l| !l.is_empty())
                .unwrap_or("Speaker");
            // A segment's text can itself contain a newline (STT providers
            // emit them), which would break out of the list item. One line in,
            // one line out.
            let text = s.text.replace(['\n', '\r'], " ");
            lines.push_str(&format!(
                "{prefix}[{}] {who}: {text}\n",
                clock.label(s.start_ms.saturating_sub(origin), s.start_ms)
            ));
        }
        lines
    }

    /// Both clipboard flavors (EXP-02).
    ///
    /// The export side of it: `fotwd`'s own surfaces, and anything else holding
    /// a [`MeetingDoc`]. The dashboard does **not** call this. It builds its two
    /// flavors in `app.js` from the meeting it already has, because the live
    /// pane it also copies from has no row here at all, and because a browser
    /// that fetched a payload before writing it would lose the user gesture in
    /// Safari.
    ///
    /// The two agree on the parts they share — an `<h1>` title, then the summary
    /// through the same small Markdown subset — and differ in two named ways.
    /// This one renders the action items `MeetingDetail` does not carry. And the
    /// browser's transcript lines name the capture leg (`me`/`them`) where
    /// [`MeetingDoc::transcript_lines`] has no channel to consult and says
    /// `Speaker`.
    #[must_use]
    pub fn to_clipboard(&self) -> Clipboard {
        let m = &self.meeting;
        let title = if m.title.is_empty() {
            "Untitled meeting"
        } else {
            &m.title
        };
        let mut text = format!("{title}\n\n");
        let mut html = format!("<h1>{}</h1>\n", escape_html(title));

        if let Some(s) = self.current_summary() {
            text.push_str(s.body_md.trim_end());
            text.push_str("\n\n");
            html.push_str(&markdown_to_html(&s.body_md));
        }
        if !self.action_items.is_empty() {
            text.push_str("Action items\n");
            html.push_str("<h2>Action items</h2>\n<ul>\n");
            for item in &self.action_items {
                let owner = item
                    .owner_label
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .map_or(String::new(), |o| format!(" — {o}"));
                text.push_str(&format!("- {}{owner}\n", item.text));
                html.push_str(&format!(
                    "<li>{}{}</li>\n",
                    escape_html(&item.text),
                    escape_html(&owner)
                ));
            }
            html.push_str("</ul>\n");
        }
        Clipboard { text, html }
    }
}

/// A deliberately small Markdown subset: headings, bullets, paragraphs,
/// blockquotes.
///
/// Not a Markdown library, and not because one would be hard to add. HTML on a
/// clipboard is *live markup* in whatever application receives it, and the
/// input is a model-generated document about a meeting that may itself contain
/// pasted HTML. Everything here goes through [`escape_html`] first and the
/// structure is added afterwards, so there is no path by which source text can
/// become a tag. A general converter's job is the opposite of that.
fn markdown_to_html(md: &str) -> String {
    let mut out = String::new();
    let mut in_list = false;
    let mut in_quote = false;
    for raw in md.lines() {
        let line = raw.trim_end();
        let (marker, rest) = if let Some(r) = line.strip_prefix("- ") {
            ("li", r)
        } else if let Some(r) = line.strip_prefix("* ") {
            ("li", r)
        } else if let Some(r) = line.strip_prefix("### ") {
            ("h3", r)
        } else if let Some(r) = line.strip_prefix("## ") {
            ("h2", r)
        } else if let Some(r) = line.strip_prefix("# ") {
            ("h1", r)
        } else if let Some(r) = line.strip_prefix('>') {
            ("quote", r.strip_prefix(' ').unwrap_or(r))
        } else if line.trim().is_empty() {
            ("", "")
        } else {
            ("p", line)
        };

        if marker != "li" && in_list {
            out.push_str("</ul>\n");
            in_list = false;
        }
        if marker != "quote" && in_quote {
            out.push_str("</blockquote>\n");
            in_quote = false;
        }
        match marker {
            "" => {}
            "li" => {
                if !in_list {
                    out.push_str("<ul>\n");
                    in_list = true;
                }
                out.push_str(&format!("<li>{}</li>\n", escape_html(rest)));
            }
            // #90. `body_md` carries the daemon's run warnings as GitHub-style
            // `> [!WARNING]` admonitions, and consecutive quoted lines are one
            // quote: rendered a line at a time, the marker and the sentence it
            // labels paste as two unrelated paragraphs of source.
            "quote" => {
                let label = if in_quote {
                    None
                } else {
                    admonition_label(rest)
                };
                if !in_quote {
                    out.push_str("<blockquote>\n");
                    in_quote = true;
                }
                if let Some(label) = label {
                    // A paste carries no stylesheet, so the marker becomes a
                    // word. `label` is a literal from the table below, never
                    // the matched text.
                    out.push_str(&format!("<p><strong>{label}</strong></p>\n"));
                } else if !rest.trim().is_empty() {
                    out.push_str(&format!("<p>{}</p>\n", escape_html(rest)));
                }
            }
            tag => out.push_str(&format!("<{tag}>{}</{tag}>\n", escape_html(rest))),
        }
    }
    if in_list {
        out.push_str("</ul>\n");
    }
    if in_quote {
        out.push_str("</blockquote>\n");
    }
    out
}

/// The label for a recognised admonition marker, or `None` for anything else.
///
/// An allowlist, and what it returns is a literal from this table rather than
/// the text that matched: `body_md` is model output written over an untrusted
/// transcript, so a marker-shaped string in it must not get to choose what the
/// paste says. Anything unrecognised stays ordinary quoted text, which is the
/// same failure direction as the paragraph fallback above.
///
/// Only `[!WARNING]` is emitted today — by both `fotwd`'s admonitions, #75's
/// failed extraction and #84's low-grounding banner. `[!NOTE]` costs one arm
/// and spares the next warning worded as an aside from reopening this.
fn admonition_label(line: &str) -> Option<&'static str> {
    match line.trim() {
        "[!WARNING]" => Some("Warning"),
        "[!NOTE]" => Some("Note"),
        _ => None,
    }
}

// A metadata value is one scalar, never a new Markdown block or raw HTML.
fn export_metadata(value: &str, markdown: bool) -> String {
    let value = value.replace(['\n', '\r'], " ");
    if !markdown {
        return value;
    }
    let escaped = escape_html(&value);
    let mut out = String::new();
    for ch in escaped.chars() {
        if matches!(
            ch,
            '\\' | '`' | '*' | '_' | '[' | ']' | '(' | ')' | '!' | '#' | '|' | '~'
        ) {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

fn escape_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}

/// Render a value as a YAML scalar that survives a round trip.
///
/// Always double-quoted with JSON escaping, which is a strict subset of YAML's
/// double-quoted style. The alternative — quote only when it looks necessary —
/// is a rule with a long tail (`yes`, `no`, `on`, `null`, `~`, `1.0`, a leading
/// `@`, a trailing space, anything with a `:` in it) and every miss produces an
/// Obsidian note whose frontmatter silently fails to parse.
fn yaml_scalar(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| format!("\"{s}\""))
}

/// Read back a scalar written by [`yaml_scalar`]. Public so the export tests
/// can assert the round trip rather than eyeballing the quoting.
///
/// # Panics
///
/// Never: a non-JSON input is returned as-is.
#[must_use]
pub fn parse_yaml_scalar(s: &str) -> String {
    serde_json::from_str::<String>(s.trim()).unwrap_or_else(|_| s.trim().to_owned())
}

/// Eastern wall-clock labels derived from one recording's capture start.
pub struct TranscriptClock(Option<jiff::ZonedDateTime>);

impl TranscriptClock {
    /// Anchor clock labels to the original UTC capture timestamp.
    #[must_use]
    pub fn new(capture_start_ms: i64) -> Self {
        let start = jiff::Timestamp::from_millisecond(capture_start_ms)
            .and_then(|instant| instant.in_tz("America/New_York"))
            .ok();
        Self(start)
    }

    /// Combine the display-relative elapsed time and the original capture offset.
    #[must_use]
    pub fn label(&self, elapsed_ms: i64, source_offset_ms: i64) -> String {
        let elapsed = hms(elapsed_ms);
        let Some(start) = &self.0 else {
            return elapsed;
        };
        let Some(at) = start
            .timestamp()
            .as_millisecond()
            .checked_add(source_offset_ms)
            .and_then(|ms| jiff::Timestamp::from_millisecond(ms).ok())
        else {
            return elapsed;
        };
        let at = at.to_zoned_datetime(start.time_zone().clone());
        let format = if at.date() == start.date() {
            "%-I:%M:%S %p %Z"
        } else {
            "%Y-%m-%d %-I:%M:%S %p %Z"
        };
        format!("{elapsed} | {}", at.strftime(format))
    }
}

/// `HH:MM:SS` from milliseconds, saturating rather than panicking on a
/// nonsense duration.
fn hms(ms: i64) -> String {
    let total = ms.max(0) / 1000;
    format!(
        "{:02}:{:02}:{:02}",
        total / 3600,
        (total % 3600) / 60,
        total % 60
    )
}

/// `YYYY-MM-DD` UTC from epoch milliseconds.
///
/// The civil-from-days algorithm supports the whole i64 millisecond range.
/// Euclidean division keeps pre-1970 timestamps on the correct date.
fn iso_date(ms: i64) -> String {
    let days = ms.div_euclid(86_400_000);
    let (y, m, d) = civil_from_days(days);
    format!("{y:04}-{m:02}-{d:02}")
}

/// Howard Hinnant's `civil_from_days`, days since 1970-01-01.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hms_formats_and_saturates() {
        assert_eq!(hms(0), "00:00:00");
        assert_eq!(hms(754_000), "00:12:34");
        assert_eq!(hms(3_600_000), "01:00:00");
        assert_eq!(hms(-5), "00:00:00");
        assert_eq!(hms(90_061_000), "25:01:01");
    }

    #[test]
    fn iso_date_handles_pre_epoch_and_leap_years() {
        assert_eq!(iso_date(0), "1970-01-01");
        assert_eq!(iso_date(-1), "1969-12-31");
        assert_eq!(iso_date(-86_400_000), "1969-12-31");
        assert_eq!(iso_date(1_700_000_000_000), "2023-11-14");
        // 2024-02-29 00:00:00 UTC.
        assert_eq!(iso_date(1_709_164_800_000), "2024-02-29");
        assert_eq!(iso_date(4_102_444_800_000), "2100-01-01");
    }

    #[test]
    fn yaml_scalars_round_trip_through_the_nasty_cases() {
        for s in [
            "",
            "plain",
            "yes",
            "no",
            "null",
            "~",
            "1.0",
            "Q3: planning",
            "trailing space ",
            "with \"quotes\"",
            "with\nnewline",
            "with\ttab",
            "café",
            "cafe\u{301}",
            "👩‍💻",
            "- looks like a list",
            "#comment",
            "@reserved",
        ] {
            let written = yaml_scalar(s);
            assert!(
                !written.contains('\n'),
                "{s:?} produced a multi-line scalar"
            );
            assert_eq!(
                parse_yaml_scalar(&written),
                s,
                "round trip failed for {s:?}"
            );
        }
    }

    #[test]
    fn html_conversion_never_emits_source_markup() {
        let html = markdown_to_html("# <script>x</script>\n- a & b\n\nplain <b>text</b>");
        assert!(!html.contains("<script"), "{html}");
        assert!(!html.contains("<b>text"), "{html}");
        assert!(html.contains("&lt;script&gt;"), "{html}");
        assert!(html.contains("&amp;"), "{html}");
        assert!(html.contains("<h1>"), "{html}");
        assert!(html.contains("<ul>") && html.contains("</ul>"), "{html}");
    }

    /// #90. The daemon writes its run warnings into `body_md` as GitHub-style
    /// admonitions (#75's failed extraction, #84's grounding banner), and a
    /// converter that knows only headings, bullets and paragraphs pastes them
    /// into Slack as their own source text — `> [!WARNING]` and all.
    #[test]
    fn an_admonition_pastes_as_a_callout_rather_than_as_its_own_source() {
        let html = markdown_to_html("> [!WARNING]\n> Low grounding.\n\nBody.");
        assert!(!html.contains("[!WARNING]"), "the marker is source: {html}");
        assert!(!html.contains("&gt;"), "the quote prefix is source: {html}");
        assert!(html.contains("<blockquote>"), "{html}");
        assert!(html.contains("Warning"), "the alert lost its label: {html}");
        assert!(html.contains("Low grounding."), "{html}");
        assert!(html.contains("<p>Body.</p>"), "{html}");
    }

    /// The other half of #90's acceptance: an ordinary quoted line is still a
    /// quote, and consecutive ones are one quote rather than one each.
    #[test]
    fn consecutive_quoted_lines_become_a_single_unmarked_blockquote() {
        let html = markdown_to_html("> plain quote\n> second line\n\nafter");
        assert_eq!(html.matches("<blockquote>").count(), 1, "{html}");
        assert_eq!(html.matches("</blockquote>").count(), 1, "{html}");
        assert!(html.contains("plain quote"), "{html}");
        assert!(html.contains("second line"), "{html}");
        assert!(
            html.contains("<p>after</p>"),
            "the quote never closed: {html}"
        );
    }

    #[test]
    fn every_float_the_schema_can_hold_survives_the_json_round_trip_bit_for_bit() {
        // `segments.confidence` and `summaries.coverage` are REAL columns, and
        // a confidence that comes back one ULP different is a lossy export
        // that no eyeball comparison would ever catch. Compared by bits, so
        // `-0.0` is not `0.0` and `0.9999999999999999` is not `1.0`.
        for v in [
            0.0f64,
            -0.0,
            1.0,
            0.1,
            0.1 + 0.2,
            0.7,
            0.9999999999999999,
            f64::MIN_POSITIVE,
            5e-324,
            f64::MAX,
            -f64::MAX,
            1e-300,
            123_456_789.123_456_79,
        ] {
            let json = serde_json::to_string(&Some(v)).unwrap();
            let back: Option<f64> = serde_json::from_str(&json).unwrap();
            assert_eq!(
                back.unwrap().to_bits(),
                v.to_bits(),
                "{v} ({json}) did not survive: {:016x} -> {:016x}",
                v.to_bits(),
                back.unwrap().to_bits()
            );
        }
    }

    #[test]
    fn base64_round_trips_the_bytes_that_are_not_text() {
        for bytes in [
            vec![],
            vec![0u8],
            vec![0xff, 0x00, 0xfe],
            (0..=255u8).collect(),
        ] {
            let b = Blob(bytes.clone());
            let json = serde_json::to_string(&b).unwrap();
            let back: Blob = serde_json::from_str(&json).unwrap();
            assert_eq!(back.0, bytes);
        }
    }

    #[test]
    fn the_generated_sql_names_every_column_once() {
        // The macro is the single source of truth for reads and writes alike;
        // this is what stops a future edit from adding a column to one half.
        let insert = SegmentRow::insert_sql();
        for c in SegmentRow::COLUMNS {
            assert_eq!(
                insert.matches(&format!("\"{c}\"")).count(),
                1,
                "column {c} appears wrong number of times in {insert}"
            );
        }
        assert!(insert.contains(&format!("?{}", SegmentRow::COLUMNS.len())));
        assert!(!insert.contains(&format!("?{}", SegmentRow::COLUMNS.len() + 1)));
    }
}
