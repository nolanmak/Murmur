//! Correlate streamed Codex messages with the prompt sent by this voice loop.
use serde_json::Value;
use std::collections::HashMap;

pub(super) struct Reply<'a> {
    thread: &'a str,
    prompt: &'a str,
    turn: Option<String>,
    items: HashMap<String, SentenceBuffer>,
}

impl<'a> Reply<'a> {
    pub(super) fn new(thread: &'a str, prompt: &'a str) -> Self {
        Self {
            thread,
            prompt,
            turn: None,
            items: HashMap::new(),
        }
    }

    /// Returns the terminal status for the matched turn.
    pub(super) fn observe(&mut self, event: &Value, mut speak: impl FnMut(String)) -> Option<bool> {
        let params = &event["params"];
        if params["threadId"].as_str() != Some(self.thread) {
            return None;
        }
        let method = event["method"].as_str()?;
        let turn_id = if matches!(method, "turn/started" | "turn/completed") {
            params["turn"]["id"].as_str()?
        } else {
            params["turnId"].as_str()?
        };
        if self.turn.is_none() {
            let matched = match method {
                "item/started" | "item/completed" => self.matches_prompt(&params["item"]),
                "turn/started" | "turn/completed" => params["turn"]["items"]
                    .as_array()
                    .is_some_and(|items| items.iter().any(|item| self.matches_prompt(item))),
                _ => false,
            };
            if !matched {
                return None;
            }
            self.turn = Some(turn_id.to_owned());
        }
        if self.turn.as_deref() != Some(turn_id) {
            return None;
        }
        match method {
            "item/agentMessage/delta" => {
                let item = params["itemId"].as_str()?;
                let delta = params["delta"].as_str()?;
                self.items
                    .entry(item.to_owned())
                    .or_default()
                    .push(delta, speak);
            }
            "item/completed" if params["item"]["type"] == "agentMessage" => {
                let item = &params["item"];
                self.complete_item(item, &mut speak);
            }
            "turn/completed" => {
                let success = params["turn"]["status"] == "completed";
                if success {
                    if let Some(items) = params["turn"]["items"].as_array() {
                        for item in items.iter().filter(|item| item["type"] == "agentMessage") {
                            self.complete_item(item, &mut speak);
                        }
                    }
                    for buffer in self.items.values_mut() {
                        buffer.finish(&mut speak);
                    }
                }
                return Some(success);
            }
            _ => {}
        }
        None
    }

    fn matches_prompt(&self, item: &Value) -> bool {
        item["type"] == "userMessage"
            && item["content"].as_array().is_some_and(|content| {
                matches!(content.as_slice(), [text] if text["type"] == "text"
                    && text["text"].as_str() == Some(self.prompt))
            })
    }

    fn complete_item(&mut self, item: &Value, speak: &mut impl FnMut(String)) {
        let (Some(id), Some(text)) = (item["id"].as_str(), item["text"].as_str()) else {
            return;
        };
        let buffer = self.items.entry(id.to_owned()).or_default();
        if !buffer.complete {
            if !buffer.received {
                buffer.push(text, &mut *speak);
            }
            buffer.finish(speak);
        }
    }
}

#[derive(Default)]
struct SentenceBuffer {
    text: String,
    received: bool,
    complete: bool,
}

impl SentenceBuffer {
    fn push(&mut self, delta: &str, mut speak: impl FnMut(String)) {
        if self.complete || delta.is_empty() {
            return;
        }
        self.received = true;
        self.text.push_str(delta);
        let mut start = 0;
        let mut chars = self.text.char_indices().peekable();
        while let Some((index, ch)) = chars.next() {
            let end = index + ch.len_utf8();
            if ch == '\n'
                || (matches!(ch, '.' | '?' | '!' | '。' | '？' | '！')
                    && (matches!(ch, '。' | '？' | '！')
                        || chars.peek().is_some_and(|(_, next)| next.is_whitespace())))
                || end - start >= 1900
            {
                emit(&self.text[start..end], &mut speak);
                start = end;
            }
        }
        self.text.drain(..start);
    }

    fn finish(&mut self, speak: &mut impl FnMut(String)) {
        emit(&std::mem::take(&mut self.text), speak);
        self.complete = true;
    }
}

fn emit(text: &str, speak: &mut impl FnMut(String)) {
    let text = text.trim();
    if !text.is_empty() {
        speak(text.to_owned());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn user(thread: &str, turn: &str, text: &str) -> Value {
        json!({"method": "item/completed", "params": {
            "threadId": thread, "turnId": turn,
            "item": {"type": "userMessage", "content": [{"type": "text", "text": text}]}
        }})
    }

    fn delta(thread: &str, turn: &str, text: &str) -> Value {
        json!({"method": "item/agentMessage/delta", "params": {
            "threadId": thread, "turnId": turn, "itemId": "answer", "delta": text
        }})
    }

    #[test]
    fn streams_only_the_matching_turn_and_flushes_without_repeating() {
        let mut reply = Reply::new("selected", "Where?");
        let mut audio = Vec::new();
        for event in [
            user("another", "wrong", "Where?"),
            user("selected", "old", "Who?"),
            delta("another", "wrong", "Private. Irrelevant."),
            delta("selected", "old", "Old reply. Still old."),
            user("selected", "queued", "Where?"),
            delta("selected", "queued", "In v1."),
            delta("selected", "queued", "5. Try the next"),
        ] {
            assert_eq!(reply.observe(&event, |text| audio.push(text)), None);
        }
        assert_eq!(audio, ["In v1.5."]);
        let final_item =
            json!({"type": "agentMessage", "id": "answer", "text": "In v1.5. Try the next step"});
        let completed = json!({"method": "item/completed", "params": {
            "threadId": "selected", "turnId": "queued", "item": final_item
        }});
        let turn = json!({"method": "turn/completed", "params": {
            "threadId": "selected", "turn": {"id": "queued", "status": "completed", "items": [final_item]}
        }});
        reply.observe(&delta("selected", "queued", " step"), |text| {
            audio.push(text)
        });
        reply.observe(&completed, |text| audio.push(text));
        assert_eq!(reply.observe(&turn, |text| audio.push(text)), Some(true));
        assert_eq!(audio, ["In v1.5.", "Try the next step"]);
    }

    #[test]
    fn speaks_item_text_when_the_server_sends_no_deltas() {
        let mut reply = Reply::new("selected", "What?");
        reply.observe(&user("selected", "queued", "What?"), |_| {});
        let item = json!({"method": "item/completed", "params": {
            "threadId": "selected", "turnId": "queued",
            "item": {"type": "agentMessage", "id": "answer", "text": "はい。次へ。"}
        }});
        let mut audio = Vec::new();
        reply.observe(&item, |text| audio.push(text));
        assert_eq!(audio, ["はい。", "次へ。"]);
    }
}
