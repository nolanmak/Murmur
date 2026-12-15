//! Share-by-email records (#372 D8, D9).

use fotw_store::{
    Db, DbKey, NewMeeting, NewShare, ShareBegin, ShareIncluded, ShareOutcome, ShareState,
};

fn library() -> (Db, String) {
    let mut db = Db::open_in_memory(&DbKey::from_bytes([11; 32])).unwrap();
    let id = db
        .meetings()
        .create(NewMeeting::new("dev", "UTC").title("Sync"))
        .unwrap();
    (db, id)
}

fn to(list: &[&str]) -> Vec<String> {
    list.iter().map(|a| (*a).to_owned()).collect()
}

fn share<'a>(meeting: &'a str, token: &'a str, recipients: &'a [String]) -> NewShare<'a> {
    NewShare {
        meeting_id: meeting,
        client_token: token,
        recipients,
        subject: "Notes: Sync (2026-11-28)",
        included: ShareIncluded {
            summary: true,
            transcript: true,
            notes: false,
        },
        summary_id: None,
    }
}

const T1: &str = "6f1c2a7e-3b9d-4c1e-8f2a-1d2e3f4a5b6c";
const T2: &str = "7a2d3b8f-4cae-4d2f-9a3b-2e3f4a5b6c7d";

#[test]
fn a_sent_share_records_its_recipients_in_the_same_write() {
    let (mut db, id) = library();
    let r = to(&["ana@example.com", "bo@example.org"]);
    let ShareBegin::Started(share_id) = db.begin_share(&share(&id, T1, &r)).unwrap() else {
        panic!("first use of a token starts a share");
    };
    assert!(db.shared_before(&r).unwrap().is_empty());
    assert!(
        db.finish_share(
            &share_id,
            &ShareOutcome::Sent {
                message_id: Some("m1".into())
            }
        )
        .unwrap()
    );
    let rows = db.meeting_shares(&id).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].state, ShareState::Sent);
    assert_eq!(rows[0].recipients, r);
    assert_eq!(rows[0].gmail_message_id.as_deref(), Some("m1"));
    assert_eq!(db.shared_before(&r).unwrap().len(), 2);
}

#[test]
fn a_repeated_token_is_the_same_share_not_a_second_one() {
    let (mut db, id) = library();
    let r = to(&["ana@example.com"]);
    let ShareBegin::Started(first) = db.begin_share(&share(&id, T1, &r)).unwrap() else {
        panic!()
    };
    match db.begin_share(&share(&id, T1, &r)).unwrap() {
        ShareBegin::Duplicate(row) => {
            assert_eq!(row.id, first);
            assert_eq!(row.state, ShareState::Sending);
        }
        ShareBegin::Started(_) => panic!("a double click must not start a second share"),
    }
    assert_eq!(db.meeting_shares(&id).unwrap().len(), 1);
}

#[test]
fn a_token_from_another_meeting_is_refused() {
    let (mut db, id) = library();
    let other = db
        .meetings()
        .create(NewMeeting::new("dev", "UTC").title("Other"))
        .unwrap();
    let r = to(&["ana@example.com"]);
    db.begin_share(&share(&id, T1, &r)).unwrap();
    assert!(db.begin_share(&share(&other, T1, &r)).is_err());
}

#[test]
fn failed_and_unknown_never_enter_the_recipient_ledger() {
    let (mut db, id) = library();
    let r = to(&["ana@example.com"]);
    let ShareBegin::Started(a) = db.begin_share(&share(&id, T1, &r)).unwrap() else {
        panic!()
    };
    db.finish_share(
        &a,
        &ShareOutcome::Failed {
            code: "refused_http_400".into(),
        },
    )
    .unwrap();
    let ShareBegin::Started(b) = db.begin_share(&share(&id, T2, &r)).unwrap() else {
        panic!()
    };
    db.finish_share(
        &b,
        &ShareOutcome::Unknown {
            code: "timeout".into(),
        },
    )
    .unwrap();
    assert!(db.shared_before(&r).unwrap().is_empty());
    let states: Vec<_> = db
        .meeting_shares(&id)
        .unwrap()
        .into_iter()
        .map(|s| (s.state, s.error_code))
        .collect();
    assert!(states.contains(&(ShareState::Failed, Some("refused_http_400".into()))));
    assert!(states.contains(&(ShareState::Unknown, Some("timeout".into()))));
}

#[test]
fn only_a_sending_row_can_be_finished() {
    let (mut db, id) = library();
    let r = to(&["ana@example.com"]);
    let ShareBegin::Started(a) = db.begin_share(&share(&id, T1, &r)).unwrap() else {
        panic!()
    };
    assert_eq!(db.sweep_sending_shares().unwrap(), 1);
    assert!(
        !db.finish_share(&a, &ShareOutcome::Sent { message_id: None })
            .unwrap(),
        "a row the sweep marked unknown is not overwritten"
    );
    assert_eq!(
        db.meeting_shares(&id).unwrap()[0].state,
        ShareState::Unknown
    );
}

#[test]
fn the_ledger_keeps_first_sent_and_moves_last_sent() {
    let (mut db, id) = library();
    let r = to(&["ana@example.com"]);
    for token in [T1, T2] {
        let ShareBegin::Started(s) = db.begin_share(&share(&id, token, &r)).unwrap() else {
            panic!()
        };
        db.finish_share(&s, &ShareOutcome::Sent { message_id: None })
            .unwrap();
    }
    let (first, last): (i64, i64) = db
        .conn()
        .query_row(
            "SELECT first_sent_ms, last_sent_ms FROM share_recipients",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert!(last >= first);
    assert_eq!(db.recent_share_recipients("", 10).unwrap(), r);
    assert_eq!(db.recent_share_recipients("ANA", 10).unwrap(), r);
    assert!(db.recent_share_recipients("zed", 10).unwrap().is_empty());
}

#[test]
fn deleting_the_meeting_drops_its_shares_but_keeps_the_ledger() {
    let (mut db, id) = library();
    let r = to(&["ana@example.com"]);
    let ShareBegin::Started(s) = db.begin_share(&share(&id, T1, &r)).unwrap() else {
        panic!()
    };
    db.finish_share(&s, &ShareOutcome::Sent { message_id: None })
        .unwrap();
    db.delete_meeting(&id).unwrap();
    let count = |sql: &str| -> i64 { db.conn().query_row(sql, [], |r| r.get(0)).unwrap() };
    assert_eq!(count("SELECT count(*) FROM meeting_shares"), 0);
    assert_eq!(count("SELECT count(*) FROM share_recipients"), 1);
}
