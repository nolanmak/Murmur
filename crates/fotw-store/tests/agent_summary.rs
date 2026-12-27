//! A summary steered in an agent session (#372 D11) must not be replaced by
//! an automatic summary that was already running when it was saved.

use fotw_store::{AGENT_SESSION_PROVIDER, Db, DbKey, NewMeeting, NewSummary, StoreError};

fn summary(provider: &str, body: &str) -> NewSummary {
    NewSummary {
        transcript_id: None,
        provider: provider.into(),
        model: "fixture".into(),
        prompt_hash: String::new(),
        map_reduced: None,
        body_md: body.into(),
        coverage: None,
        input_tokens: None,
        output_tokens: None,
        cost_micros: None,
        sources: None,
        template_id: None,
        origin_device_id: "local".into(),
    }
}

fn library() -> (Db, String) {
    let mut db = Db::open_in_memory(&DbKey::from_bytes([9; 32])).unwrap();
    let id = db
        .meetings()
        .create(NewMeeting::new("fixture", "UTC").title("Sync"))
        .unwrap();
    db.put_setting("summarize", "hosted").unwrap();
    (db, id)
}

#[test]
fn a_generated_summary_that_lands_after_an_agent_save_is_refused() {
    let (mut db, id) = library();
    // The enrichment pass stamps its version before its engine runs...
    let version = db.setting_version("summarize").unwrap();
    // ...the user steers the summary in a Talk session meanwhile...
    let agent = db
        .meetings()
        .insert_summary(&id, summary(AGENT_SESSION_PROVIDER, "Steered"))
        .unwrap();
    // ...and the pass finishes afterwards.
    let late =
        db.meetings()
            .insert_summary_if_setting(&id, summary("claude-cli", "Generated"), &version);
    assert!(
        matches!(late, Err(StoreError::SupersededByAgent)),
        "got {late:?}"
    );
    let current = db.meetings().current_summary(&id).unwrap().unwrap();
    assert_eq!(current.id, agent.id, "the steered summary stays current");
    assert_eq!(db.meetings().summary_versions(&id).unwrap().len(), 1);
}

#[test]
fn an_explicit_regeneration_may_still_supersede_an_agent_summary() {
    let (mut db, id) = library();
    db.meetings()
        .insert_summary(&id, summary(AGENT_SESSION_PROVIDER, "Steered"))
        .unwrap();
    let version = db.setting_version("summarize").unwrap();
    let manual = db
        .meetings()
        .insert_summary_if_setting_over_agent(&id, summary("claude-cli", "Regenerated"), &version)
        .unwrap();
    let current = db.meetings().current_summary(&id).unwrap().unwrap();
    assert_eq!(current.id, manual.id);
}

#[test]
fn a_generated_summary_still_replaces_a_generated_one() {
    let (mut db, id) = library();
    db.meetings()
        .insert_summary(&id, summary("claude-cli", "First"))
        .unwrap();
    let version = db.setting_version("summarize").unwrap();
    let second = db
        .meetings()
        .insert_summary_if_setting(&id, summary("claude-cli", "Second"), &version)
        .unwrap();
    assert_eq!(
        db.meetings().current_summary(&id).unwrap().unwrap().id,
        second.id
    );
}
