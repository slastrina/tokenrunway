//! Gemini CLI: `~/.gemini/tmp/<project>/chats/session-*.jsonl` (older versions wrote one `.json`
//! object per session), with subagents in `chats/<parent session>/<id>.jsonl`.
//!
//! The format is upstream's `chatRecordingService.ts` (checked December 2026; there were no logs on
//! the development machine). A JSONL file starts with the session's metadata, then has one line per
//! message, written again when it changes, plus `$set`, `$patch` and `$rewindTo` records. Rewound
//! messages were still paid for, so `$rewindTo` is ignored, and the last copy of a message wins.
//!
//! A model message's `tokens` are the API's: `input` is the whole prompt, cached part included, and
//! `output` leaves out `thoughts`. `tool` is prompt spent on tool results, on top of `input`.
//!
//! Messages change after they're written, so a changed file is read again whole.

use super::{parse_ts, Batch, Event, Tokens};
use crate::model::Harness;
use serde_json::Value;
use std::collections::HashMap;
use std::io;
use std::path::Path;

pub const ID: &str = "gemini-cli";

pub fn is_log(name: &str) -> bool {
    name.ends_with(".jsonl") || (name.starts_with("session-") && name.ends_with(".json"))
}

pub fn read(path: &Path, _from: u64, _state: &str) -> io::Result<(Batch, u64, String)> {
    let raw = std::fs::read_to_string(path)?;
    Ok((parse(path, &raw), raw.len() as u64, String::new()))
}

#[derive(Default)]
struct Session {
    id: String,
    dir: Option<String>,
    subagent: bool,
    order: Vec<String>,
    messages: HashMap<String, Value>,
}

impl Session {
    fn meta(&mut self, v: &Value) {
        if let Some(s) = v["sessionId"].as_str() {
            self.id = s.to_string();
        }
        if let Some(d) = v["directories"][0].as_str() {
            self.dir.get_or_insert_with(|| d.to_string());
        }
        self.subagent |= v["kind"] == "subagent";
        for m in v["messages"].as_array().into_iter().flatten() {
            self.message(m.clone());
        }
    }

    fn message(&mut self, m: Value) {
        let Some(id) = m["id"].as_str().map(str::to_string) else { return };
        // A later copy without its counts (a history checkpoint) doesn't take them away.
        if self.messages.get(&id).is_some_and(|old| old["tokens"].is_object()) && !m["tokens"].is_object() {
            return;
        }
        if self.messages.insert(id.clone(), m).is_none() {
            self.order.push(id);
        }
    }
}

fn parse(path: &Path, raw: &str) -> Batch {
    let mut s = Session::default();
    if path.extension().is_some_and(|e| e == "json") {
        if let Ok(v) = serde_json::from_str::<Value>(raw) {
            s.meta(&v);
        }
    } else {
        for v in raw.lines().filter_map(|l| serde_json::from_str::<Value>(l).ok()) {
            if v["$set"].is_object() {
                s.meta(&v["$set"]);
            } else if v["sessionId"].is_string() {
                s.meta(&v);
            } else if v["type"].is_string() {
                s.message(v);
            }
        }
    }
    // <tmp>/<project>/chats/[<parent session>/]<file>
    let chats = path.ancestors().find(|p| p.file_name().is_some_and(|n| n == "chats"));
    let folder = path.parent().filter(|p| Some(*p) != chats);
    if let Some(parent) = folder.and_then(|p| p.file_name()).and_then(|n| n.to_str()) {
        s.id = parent.to_string();
        s.subagent = true;
    }
    if s.id.is_empty() {
        s.id = path.file_stem().unwrap_or_default().to_string_lossy().into_owned();
    }
    let project = chats.and_then(Path::parent);
    let cwd = project
        .and_then(|p| std::fs::read_to_string(p.join(".project_root")).ok())
        .map(|d| d.trim().to_string())
        .filter(|d| !d.is_empty())
        .or(s.dir.clone())
        .or_else(|| {
            // The folder is the project's short name, or in older versions a hash of its path.
            let n = project?.file_name()?.to_str()?;
            (!(n.len() == 64 && n.bytes().all(|b| b.is_ascii_hexdigit()))).then(|| n.to_string())
        })
        .unwrap_or_default();

    let mut out = Batch { replace_turns: true, ..Default::default() };
    let mut turn = format!("gem:{}:start", s.id);
    for id in &s.order {
        let m = &s.messages[id];
        match m["type"].as_str() {
            Some("user") => {
                let text = super::text_of(&m["content"]);
                if !text.trim().is_empty() {
                    turn = format!("gem:{}:{id}", s.id);
                    out.turn(&turn).prompt(&text);
                }
            }
            Some("gemini") => {
                for t in m["toolCalls"].as_array().into_iter().flatten() {
                    let a = &t["args"];
                    let file = a["file_path"].as_str().or(a["absolute_path"].as_str()).or(a["path"].as_str());
                    out.turn(&turn).tool(t["name"].as_str().unwrap_or(""), file, a["command"].as_str());
                }
                let n = |k: &str| m["tokens"][k].as_u64().unwrap_or(0);
                let (cached, thoughts) = (n("cached"), n("thoughts"));
                let tokens = Tokens {
                    input: n("input").saturating_sub(cached) + n("tool"),
                    output: n("output") + thoughts,
                    cache_read: cached,
                    reasoning: thoughts,
                    ..Default::default()
                };
                let Some(ts) = m["timestamp"].as_str().and_then(parse_ts).filter(|_| tokens.total() > 0) else { continue };
                out.events.push(Event {
                    key: format!("gem:{}:{id}", s.id),
                    ts,
                    harness: Harness::GeminiCli,
                    model: m["model"].as_str().unwrap_or("unknown").to_string(),
                    session_id: s.id.clone(),
                    turn_id: Some(turn.clone()),
                    cwd: cwd.clone(),
                    branch: None,
                    sidechain: s.subagent,
                    fast: false,
                    tokens,
                    cost_actual: None,
                    account: None,
                });
            }
            _ => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const LINES: &str = r#"{"sessionId":"s1","projectHash":"p","startTime":"2026-12-01T10:00:00.000Z","lastUpdated":"2026-12-01T10:00:00.000Z","kind":"main"}
{"id":"u1","timestamp":"2026-12-01T10:00:01.000Z","type":"user","content":[{"text":"fix the crash bug"}]}
{"id":"g1","timestamp":"2026-12-01T10:00:05.000Z","type":"gemini","content":"","model":"gemini-2.5-pro"}
{"id":"g1","timestamp":"2026-12-01T10:00:05.000Z","type":"gemini","content":"","model":"gemini-2.5-pro","tokens":{"input":1000,"output":50,"cached":600,"thoughts":20,"tool":5,"total":1075},"toolCalls":[{"id":"t","name":"replace","args":{"file_path":"src/a.rs"}}]}
{"$rewindTo":"g1"}
{"$set":{"messages":[{"id":"g1","timestamp":"2026-12-01T10:00:05.000Z","type":"gemini","content":""}]}}
not json
"#;

    #[test]
    fn reads_jsonl() {
        let b = parse(Path::new("/g/tmp/my-app/chats/session-2026-12-01T10-00-s1.jsonl"), LINES);
        assert_eq!(b.events.len(), 1, "one message, however many copies");
        let e = &b.events[0];
        assert_eq!((e.key.as_str(), e.session_id.as_str(), e.cwd.as_str()), ("gem:s1:g1", "s1", "my-app"));
        assert_eq!(e.tokens, Tokens { input: 405, output: 70, cache_read: 600, reasoning: 20, ..Default::default() });
        let t = &b.turns["gem:s1:u1"];
        assert_eq!((t.prompts, t.edit_src), (1, 1));
        assert_eq!(e.turn_id.as_deref(), Some("gem:s1:u1"));
        assert!(!e.sidechain);
    }

    #[test]
    fn subagents_count_towards_their_parent() {
        let b = parse(Path::new("/g/tmp/my-app/chats/parent-id/s1.jsonl"), LINES);
        assert_eq!((b.events[0].session_id.as_str(), b.events[0].sidechain), ("parent-id", true));
    }

    #[test]
    fn reads_the_older_whole_file() {
        let v = r#"{"sessionId":"s2","directories":["/x/proj"],"messages":[
            {"id":"u","timestamp":"2026-12-01T10:00:01Z","type":"user","content":"explain this"},
            {"id":"g","timestamp":"2026-12-01T10:00:02Z","type":"gemini","content":"x","model":"gemini-3-flash","tokens":{"input":10,"output":2,"cached":0,"total":12}}]}"#;
        let hash = "a".repeat(64);
        let b = parse(Path::new(&format!("/g/tmp/{hash}/chats/session-x.json")), v);
        assert_eq!((b.events[0].cwd.as_str(), b.events[0].tokens.input), ("/x/proj", 10));
        assert!(is_log("session-x.json") && is_log("s1.jsonl") && !is_log("logs.json"));
    }
}
