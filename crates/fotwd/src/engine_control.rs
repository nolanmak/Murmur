//! The dashboard's engine settings, backed by the real library and keychain.
//!
//! [`fotw_web::SummarizeControl`] over its own [`Db`] plus the OS keystore —
//! the [`GithubExporter`](crate::github::GithubExporter) precedent, for the
//! same reason: the UI's `StoreSource` mutex must never wait on a keychain
//! prompt or a filesystem probe.
//!
//! # Why this is not just a settings CRUD
//!
//! The interesting half is [`EngineControl::status`], which answers "what
//! would this daemon do right now" by running the daemon's own resolver. Both
//! `fotwd engine` and this call [`resolve_binary`], so the terminal and the
//! dashboard cannot disagree — which they did, and that disagreement was
//! mechanism two of #74: the status arm re-ran the resolver *in the user's
//! shell*, where `~/.local/bin` is on `$PATH`, and reported an engine the
//! daemon could not see.

use std::sync::{Mutex, MutexGuard};

use fotw_secrets::{KeyStore, Provider, SecretKey};
use fotw_store::Db;
use fotw_web::{SummarizeControl, SummarizeError, SummarizeSettingsDoc, SummarizeStatus};

use crate::engine::{CliKind, SETTINGS_KEY, SummarizeSettings, resolve_binary};

/// Reads and writes the engine choice, and reports what it resolves to.
pub struct EngineControl {
    db: Mutex<Db>,
    store: &'static dyn KeyStore,
}

impl std::fmt::Debug for EngineControl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("EngineControl(<redacted>)")
    }
}

impl EngineControl {
    /// Over an open library and the process keystore.
    #[must_use]
    pub fn new(db: Db, store: &'static dyn KeyStore) -> Self {
        Self {
            db: Mutex::new(db),
            store,
        }
    }

    fn lock_db(&self) -> MutexGuard<'_, Db> {
        // A panic inside a query leaves SQLite consistent — rusqlite's guard
        // rolls the transaction back — so the poison flag carries no
        // information, and honouring it would take the settings pane down for
        // the rest of the session.
        self.db
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl SummarizeControl for EngineControl {
    fn settings(&self) -> SummarizeSettingsDoc {
        to_doc(&SummarizeSettings::read(&self.lock_db()))
    }

    fn set_settings(
        &self,
        settings: SummarizeSettingsDoc,
    ) -> Result<SummarizeSettingsDoc, SummarizeError> {
        let mut db = self.lock_db();
        let previous = SummarizeSettings::read(&db);
        let mut settings = settings.normalized()?;
        // An old client which cannot express a destination must not erase a
        // saved Local-only/Off choice and restore legacy key precedence.
        settings.policy = settings.policy.or(previous.policy);
        let settings = settings.normalized()?;

        let inactive_cli = matches!(
            settings.policy,
            Some(
                fotw_web::SummaryPolicy::Off
                    | fotw_web::SummaryPolicy::LocalOnly
                    | fotw_web::SummaryPolicy::Anthropic
            )
        );
        let kind = if inactive_cli && settings.binary.is_empty() {
            previous.cli_kind
        } else {
            CliKind::from(settings.cli_kind)
        };
        let stored = SummarizeSettings {
            policy: settings.policy,
            local_model: previous.local_model,
            cli_enabled: settings.cli_enabled,
            // The handler already refused enablement without this (KEY-04);
            // storing it verbatim keeps the resolver's own second check —
            // which is the one enrichment actually consults — meaningful.
            acknowledged_egress: settings.acknowledged_egress,
            cli_kind: kind,
            // An empty binary means "whatever this engine installs as". Keep
            // the previous spelling when the kind is unchanged, so a user who
            // edits the checkbox does not silently lose a path they typed.
            binary: if !settings.binary.is_empty() {
                settings.binary.clone()
            } else if previous.cli_kind == kind && !previous.binary.is_empty() {
                previous.binary.clone()
            } else {
                kind.default_binary()
            },
        };

        let json = serde_json::to_string(&stored)
            .map_err(|e| SummarizeError::Failed(format!("could not encode the settings: {e}")))?;
        db.put_setting(SETTINGS_KEY, &json)
            .map_err(|e| SummarizeError::Failed(format!("could not store the settings: {e}")))?;
        Ok(to_doc(&stored))
    }

    fn local_work(&self) -> fotw_web::summarize::LocalWork {
        let mut db = self.lock_db();
        if SummarizeSettings::read(&db).policy != Some(fotw_web::SummaryPolicy::LocalOnly) {
            return fotw_web::summarize::LocalWork::default();
        }
        // The same order the background pass takes them in.
        const SHOWN: i64 = 200;
        let runs = crate::local_run::current();
        let mut waiting = db.meetings().needing_summary(SHOWN).unwrap_or_default();
        waiting.retain(|id| !runs.iter().any(|run| run.meeting_id == *id));
        fotw_web::summarize::LocalWork {
            enabled: true,
            paused: crate::summarize::recording_now(&db),
            runs,
            waiting,
        }
    }

    fn status(&self) -> SummarizeStatus {
        let db = self.lock_db();
        let settings = SummarizeSettings::read(&db);
        #[cfg(target_os = "macos")]
        let local_installed = settings.policy == Some(fotw_web::SummaryPolicy::LocalOnly)
            && crate::engine::local_config(&db, &settings).is_some();
        #[cfg(not(target_os = "macos"))]
        let local_installed = false;
        // A total that cannot be read must not hide the engine's state.
        let month_cost_micros = db.model_spend_this_month().unwrap_or_default();
        drop(db);
        // Presence, never the value. KEY-01 keeps the key in the keychain, and
        // "is one configured" is all a settings form needs to render.
        let api_key_checked = settings.allows_api_key();
        let api_key_present = api_key_checked
            && self
                .store
                .contains(SecretKey::ApiKey(Provider::Anthropic))
                .unwrap_or(false);

        let selected_cli = settings.selected_cli();
        let resolved = selected_cli
            .is_some()
            .then(|| resolve_binary(&settings.binary))
            .flatten();

        let engine = if api_key_present {
            // Only policies which permit this key consulted its presence.
            "anthropic"
        } else if resolved.is_some() {
            selected_cli.unwrap().subcommand()
        } else if settings.policy == Some(fotw_web::SummaryPolicy::Off) {
            "off"
        } else if settings.policy == Some(fotw_web::SummaryPolicy::LocalOnly) {
            if local_installed {
                "local-installed"
            } else {
                "local-setup-required"
            }
        } else {
            "none"
        };

        SummarizeStatus {
            engine: engine.to_owned(),
            local_model: settings.local_model,
            binary_resolves: resolved.is_some(),
            configured_binary: settings.binary.clone(),
            resolved_binary: resolved.map(|p| p.to_string_lossy().into_owned()),
            api_key_present,
            api_key_checked,
            month_cost_micros,
            disclosures: SummarizeStatus::all_disclosures(),
        }
    }
}

fn to_doc(settings: &SummarizeSettings) -> SummarizeSettingsDoc {
    SummarizeSettingsDoc {
        policy: settings.policy,
        cli_enabled: settings.cli_enabled,
        acknowledged_egress: settings.acknowledged_egress,
        cli_kind: settings.cli_kind.into(),
        binary: settings.binary.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fotw_secrets::InMemoryKeyStore;
    use fotw_store::DbKey;
    use fotw_web::CliEngine;

    /// A control over a throwaway library and an empty keystore.
    ///
    /// The store is leaked because [`EngineControl`] holds a `&'static dyn
    /// KeyStore` — the daemon's real one is a process-lifetime `OnceLock`, and
    /// a test that faked that with a shorter lifetime would not be exercising
    /// the same type.
    ///
    /// Nothing here calls [`EngineControl::status`], and that is deliberate:
    /// `status` runs `resolve_binary` against the *real* machine, so a row
    /// holding the bare `"claude"` these tests write is exactly the case #83's
    /// guard refuses. Storing what the row should hold is what is under test.
    fn control() -> EngineControl {
        let db = Db::open_in_memory(&DbKey::from_bytes([0x21; 32])).unwrap();
        let store: &'static InMemoryKeyStore = Box::leak(Box::new(InMemoryKeyStore::new()));
        EngineControl::new(db, store)
    }

    fn enable(binary: &str, kind: CliEngine) -> SummarizeSettingsDoc {
        SummarizeSettingsDoc {
            policy: Some(match kind {
                CliEngine::Claude => fotw_web::SummaryPolicy::ClaudeCli,
                CliEngine::Codex => fotw_web::SummaryPolicy::CodexCli,
            }),
            cli_enabled: true,
            acknowledged_egress: true,
            cli_kind: kind,
            binary: binary.to_owned(),
        }
    }

    /// The order shown is the order the background pass takes them in, and a
    /// hosted engine has no line to show.
    #[test]
    fn local_work_lists_waiting_meetings_in_order_and_only_for_this_mac() {
        use fotw_store::{NewMeeting, NewSegment};
        let control = control();
        let ids: Vec<String> = {
            let mut db = control.lock_db();
            [3_000, 1_000, 2_000]
                .into_iter()
                .map(|started| {
                    let mut meeting = NewMeeting::new("dev", "UTC");
                    meeting.started_at_ms = started;
                    let id = db.meetings().create(meeting).unwrap();
                    db.meetings()
                        .create_transcript_with_segments(
                            &id,
                            "synthetic",
                            "synthetic",
                            true,
                            &[NewSegment::new(0, 0, 1_000, "a line")],
                        )
                        .unwrap();
                    id
                })
                .collect()
        };
        let policy = |policy: &str| {
            control
                .lock_db()
                .put_setting(
                    SETTINGS_KEY,
                    &format!(r#"{{"policy":"{policy}","acknowledged_egress":true}}"#),
                )
                .unwrap();
        };
        policy("claude_cli");
        assert_eq!(control.local_work(), Default::default());

        policy("local_only");
        let work = control.local_work();
        assert!(work.enabled && !work.paused);
        assert_eq!(work.waiting, [&ids[1], &ids[2], &ids[0]].map(Clone::clone));

        // A failed one waits for a person, not for its turn.
        control
            .lock_db()
            .meetings()
            .set_enrich_report(&ids[1], "failed", None)
            .unwrap();
        assert_eq!(
            control.local_work().waiting,
            [&ids[2], &ids[0]].map(Clone::clone)
        );
        assert!(!control.lock_db().meetings().any_deferred_summary().unwrap());
        control
            .lock_db()
            .meetings()
            .set_enrich_report(&ids[2], "deferred", None)
            .unwrap();
        assert!(control.lock_db().meetings().any_deferred_summary().unwrap());
        assert_eq!(control.local_work().waiting.len(), 2);
    }

    /// #87: "pick one for me" stores the *name*, never today's path.
    ///
    /// The row a bare enablement writes has to stay right across a node
    /// upgrade, a Homebrew prefix move and a reinstall, and the only way it
    /// can is by not naming a directory. `resolve_binary` answers "where" on
    /// every run, so there is nothing a stored path buys.
    #[test]
    fn turning_the_engine_on_without_a_path_stores_the_bare_name() {
        let control = control();
        let stored = control.set_settings(enable("", CliEngine::Claude)).unwrap();
        assert_eq!(stored.binary, "claude");

        let stored = control.set_settings(enable("", CliEngine::Codex)).unwrap();
        assert_eq!(stored.binary, "codex");
    }

    /// A path the user typed is a different intent from "pick one for me", and
    /// survives verbatim. `probe` uses such a path as-is while it exists and
    /// only falls back to its basename when it does not (#74), so this is a
    /// choice the daemon still honours rather than a row it has to repair.
    #[test]
    fn a_binary_the_user_typed_is_stored_verbatim() {
        let control = control();
        let stored = control
            .set_settings(enable("/opt/custom/bin/claude", CliEngine::Claude))
            .unwrap();
        assert_eq!(stored.binary, "/opt/custom/bin/claude");
    }

    /// And is not quietly downgraded to the default by an unrelated edit.
    ///
    /// The settings pane posts the whole document, so a user who only ticks a
    /// checkbox re-sends an empty `binary`. Before the bare-name default that
    /// mistake would have swapped one working path for another; now it would
    /// silently discard a path the user chose on a machine where the probe
    /// finds something else.
    #[test]
    fn toggling_a_checkbox_does_not_discard_the_path_the_user_typed() {
        let control = control();
        control
            .set_settings(enable("/opt/custom/bin/claude", CliEngine::Claude))
            .unwrap();

        let stored = control.set_settings(enable("", CliEngine::Claude)).unwrap();
        assert_eq!(stored.binary, "/opt/custom/bin/claude");
    }
}
