use murmur::agent::talk::{Detector, Reply};
use serde_json::json;

#[test]
fn detector_requires_sustained_voice_then_uninterrupted_quiet() {
    let mut vad = Detector::default();
    let quiet = vec![0.001; 16000];
    assert!(!vad.push(&quiet));
    assert!(!vad.push(&[0.1; 480]));
    assert!(!vad.push(&quiet));
    assert!(!vad.started());
    for chunk in vec![0.04; 3200].chunks(73) {
        assert!(!vad.push(chunk));
    }
    assert!(vad.started());
    assert!(!vad.push(&quiet[..8000]));
    assert!(!vad.push(&[0.04; 640]));
    assert!(!vad.push(&quiet[..8000]));
    assert!(vad.push(&quiet[8000..]));
}

#[test]
fn reply_waits_for_our_prompt_streams_sentences_and_flushes_once() {
    let mut reply = Reply::new("hello");
    let event = |kind: &str, text: &str| json!({"type":"event_msg","payload":{"type":kind,"message":text,"delta":text}});
    assert!(reply.accept(&event("agent_message", "Earlier.")).is_empty());
    reply.accept(&event("task_complete", ""));
    assert!(!reply.done());
    reply.accept(&event("user_message", "hello"));
    assert!(
        reply
            .accept(&event("agent_message_delta", "Cost 1.2"))
            .is_empty()
    );
    assert_eq!(
        reply.accept(&event("agent_message_delta", "5! Part")),
        ["Cost 1.25!"]
    );
    assert!(!reply.done());
    assert_eq!(
        reply.accept(&event("agent_message", "Cost 1.25! Partial")),
        ["Partial"]
    );
    assert!(reply.accept(&json!({"type":"response_item","payload":{"type":"message","role":"assistant","content":"Cost 1.25! Partial"}})).is_empty());
    assert!(
        reply
            .accept(&event("agent_message_delta", "Last"))
            .is_empty()
    );
    assert_eq!(reply.accept(&event("task_complete", "")), ["Last"]);
    assert!(reply.done());
    assert!(reply.accept(&event("agent_message", "Later.")).is_empty());
}

#[test]
fn reply_supports_rollouts_without_deltas_and_stops_at_a_different_prompt() {
    let mut reply = Reply::new("hello");
    let message = |role: &str, text: &str| json!({"type":"response_item","payload":{"type":"message","role":role,"content":[{"type":"output_text","text":text}]}});
    reply.accept(&message("user", "hello"));
    assert_eq!(
        reply.accept(&message("assistant", "First. Second?")),
        ["First.", "Second?"]
    );
    reply.accept(&message("user", "other"));
    assert!(reply.done());
    assert!(reply.accept(&message("assistant", "Unrelated.")).is_empty());
}

#[test]
fn barge_in_stops_current_audio_drops_pending_and_ignores_late_records() {
    use murmur::agent::{queue::Queue, talk::play_reply};
    use std::sync::mpsc;
    let (tx, rx) = mpsc::channel();
    let queue = Queue::new(Box::new(move |text, _, playback| {
        tx.send(text.to_owned()).unwrap();
        while !playback.stopped() {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        Ok(())
    }));
    let mut records = [
        json!({"type":"event_msg","payload":{"type":"user_message","message":"hi"}}),
        json!({"type":"event_msg","payload":{"type":"agent_message","message":"First. Second."}}),
        json!({"type":"event_msg","payload":{"type":"agent_message","message":"Late."}}),
    ]
    .into_iter();
    let mut heard = Vec::new();
    play_reply(
        "hi",
        &queue,
        || Ok(records.next()),
        || {
            if let Ok(text) = rx.try_recv() {
                heard.push(text);
            }
            !heard.is_empty()
        },
    )
    .unwrap();
    queue.idle();
    assert_eq!(heard, ["First."]);
    assert!(rx.try_recv().is_err());
}

#[test]
fn streaming_stdin_emits_before_eof_and_preserves_split_utf8() {
    use std::{cell::RefCell, io::Read};
    struct Pipe<'a>(&'a RefCell<Vec<String>>, usize);
    impl Read for Pipe<'_> {
        fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
            if self.1 == 5 {
                assert_eq!(*self.0.borrow(), ["One."]);
            }
            let Some(byte) = "One. Café".as_bytes().get(self.1) else {
                return Ok(0);
            };
            out[0] = *byte;
            self.1 += 1;
            Ok(1)
        }
    }
    let spoken = RefCell::new(Vec::new());
    murmur::agent::talk::stream(Pipe(&spoken, 0), |s| spoken.borrow_mut().push(s)).unwrap();
    assert_eq!(spoken.into_inner(), ["One.", "Café"]);
}

#[test]
fn tail_skips_old_records_and_handles_partial_and_oversized_lines() {
    use std::io::Write;
    let mut file = tempfile::NamedTempFile::new().unwrap();
    writeln!(file, "{{\"old\":1}}").unwrap();
    let mut tail = murmur::agent::talk::Tail::open(file.path()).unwrap();
    write!(file, "{{\"new\":").unwrap();
    assert_eq!(tail.poll().unwrap(), None);
    writeln!(file, "1}}").unwrap();
    assert_eq!(tail.poll().unwrap(), Some(json!({"new":1})));
    // Valid JSON, so only its size can be the reason it is skipped.
    writeln!(file, "{{\"big\":\"{}\"}}", "x".repeat(1024 * 1024)).unwrap();
    writeln!(file, "{{\"new\":2}}").unwrap();
    assert_eq!(
        (0..300).find_map(|_| tail.poll().unwrap()),
        Some(json!({"new":2}))
    );
}

#[test]
fn conversation_skips_empty_turns_and_waits_for_playback_before_listening_again() {
    use murmur::agent::{queue::Queue, talk::conversation};
    use std::sync::{Arc, Mutex};
    let heard = Arc::new(Mutex::new(Vec::new()));
    let played = heard.clone();
    let queue = Queue::new(Box::new(move |text, _, _| {
        std::thread::sleep(std::time::Duration::from_millis(10));
        played.lock().unwrap().push(text.to_owned());
        Ok(())
    }));
    let mut listens = 0;
    let mut sent = Vec::new();
    conversation(&queue, ||{
        listens+=1;
        assert!(queue.is_idle());
        Ok(match listens {
            1=>Some("  ".into()),
            2=>Some(" one ".into()),
            3=>{assert_eq!(*heard.lock().unwrap(),["one!"]);Some("two".into())},
            _=>None,
        })
    }, |prompt|{
        sent.push(prompt.to_owned());
        let mut records=[
            json!({"type":"event_msg","payload":{"type":"user_message","message":prompt}}),
            json!({"type":"event_msg","payload":{"type":"agent_message","message":format!("{prompt}!")}}),
            json!({"type":"event_msg","payload":{"type":"task_complete"}}),
        ].into_iter();
        Ok(move || Ok(records.next()))
    }, ||false).unwrap();
    assert_eq!(sent, ["one", "two"]);
    assert_eq!(*heard.lock().unwrap(), ["one!", "two!"]);
}

#[test]
fn a_new_task_cannot_supply_the_missing_end_of_the_queued_turn() {
    let mut reply = Reply::new("hello");
    reply.accept(&json!({"type":"event_msg","payload":{"type":"user_message","message":"hello"}}));
    reply
        .accept(&json!({"type":"event_msg","payload":{"type":"task_started","turn_id":"another"}}));
    assert!(reply.done());
    assert!(
        reply
            .accept(
                &json!({"type":"event_msg","payload":{"type":"agent_message","message":"Private."}})
            )
            .is_empty()
    );
}

#[test]
fn playback_failure_ends_the_loop_before_reopening_the_microphone() {
    use murmur::agent::{queue::Queue, talk::conversation};
    let queue = Queue::new(Box::new(|_, _, _| Err("failed".into())));
    let mut listens = 0;
    let result = conversation(
        &queue,
        || {
            listens += 1;
            Ok((listens == 1).then(|| "hello".into()))
        },
        |_| {
            let mut records=[
            json!({"type":"event_msg","payload":{"type":"user_message","message":"hello"}}),
            json!({"type":"event_msg","payload":{"type":"task_complete","last_agent_message":"Answer."}}),
        ].into_iter();
            Ok(move || Ok(records.next()))
        },
        || false,
    );
    assert!(result.is_err());
    assert_eq!(listens, 1);
}
