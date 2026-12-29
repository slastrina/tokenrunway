//! Cline, and Roo Code and Kilo Code's VS Code extension, which grew from it.
//!
//! - Tasks: `<VS Code user dir>/globalStorage/<extension>/tasks/<id>/ui_messages.json`, a list of
//!   chat messages. Each `api_req_started` has one request's tokens and the extension's own cost.
//! - Cline's newer sessions: `~/.cline/data/sessions/<id>/<id>.messages.json`, whose assistant
//!   messages carry `metrics` and `modelInfo`, with the folder in `<id>.json` beside it.
//!
//! The formats are from the projects' source (checked December 2026; there were no logs on the
//! development machine). What `tokensIn` counts differs: Cline's tasks leave cached prompt out, while
//! Roo Code, Kilo and Cline's newer sessions put it in, so there it's taken off. These files are
//! rewritten as the task runs, so a changed one is read again whole.

use super::{Batch, Event, Tokens};
use crate::model::Harness;
use serde_json::Value;
use std::io;
use std::path::Path;

pub const TASK_FILE: &str = "ui_messages.json";

type Read = io::Result<(Batch, u64, String)>;

pub fn read_cline(path: &Path, _from: u64, _state: &str) -> Read {
    task(path, Harness::Cline, "cline")
}

pub fn read_roo(path: &Path, _from: u64, _state: &str) -> Read {
    task(path, Harness::Roo, "roo")
}

pub fn read_kilo(path: &Path, _from: u64, _state: &str) -> Read {
    task(path, Harness::Kilo, "kilo")
}

fn json(path: &Path) -> Option<Value> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

/// The text between `open` and `close`, if both are there.
fn between<'a>(s: &'a str, open: &str, close: &str) -> Option<&'a str> {
    let rest = &s[s.find(open)? + open.len()..];
    Some(rest[..rest.find(close)?].trim()).filter(|t| !t.is_empty() && t.len() < 1024 && !t.contains('\n'))
}

/// What a task's other files say about it: its folder, and which model ran from when.
#[derive(Default)]
struct About {
    cwd: String,
    models: Vec<(i64, String)>,
}

impl About {
    fn of(dir: &Path, id: &str) -> Self {
        let mut a = Self::default();
        if let Some(v) = json(&dir.join("history_item.json")) {
            a.cwd = v["workspace"].as_str().unwrap_or_default().to_string();
        }
        if a.cwd.is_empty() {
            // Cline keeps its list of tasks beside them: <storage>/state/taskHistory.json
            let list = dir.parent().and_then(Path::parent).and_then(|s| json(&s.join("state").join("taskHistory.json")));
            let mine = list.as_ref().and_then(|l| l.as_array()).and_then(|l| l.iter().find(|t| t["id"] == id));
            a.cwd = mine.and_then(|t| t["cwdOnTaskInitialization"].as_str()).unwrap_or_default().to_string();
        }
        for u in json(&dir.join("task_metadata.json")).iter().flat_map(|v| v["model_usage"].as_array().cloned().unwrap_or_default()) {
            if let Some(m) = u["model_id"].as_str() {
                a.models.push((u["ts"].as_i64().unwrap_or(0), m.to_string()));
            }
        }
        if a.cwd.is_empty() || a.models.is_empty() {
            // The environment details each prompt carries name both.
            for m in json(&dir.join("api_conversation_history.json")).iter().flat_map(|v| v.as_array().cloned().unwrap_or_default()) {
                if m["role"] != "user" {
                    continue;
                }
                let text = super::text_of(&m["content"]);
                let Some(env) = text.rfind("<environment_details>").map(|i| &text[i..]) else { continue };
                if a.cwd.is_empty() {
                    a.cwd = between(env, "Directory (", ") Files").unwrap_or_default().to_string();
                }
                if let Some(id) = between(env, "<model>", "</model>") {
                    a.models.push((m["ts"].as_i64().unwrap_or(0), id.to_string()));
                }
            }
        }
        a.models.sort_by_key(|m| m.0);
        a
    }

    fn model_at(&self, ts: i64) -> Option<&str> {
        self.models.iter().rev().find(|m| m.0 <= ts).or(self.models.first()).map(|m| m.1.as_str())
    }
}

fn task(path: &Path, harness: Harness, prefix: &str) -> Read {
    let raw = std::fs::read(path)?;
    let list: Vec<Value> = serde_json::from_slice(&raw).map_err(io::Error::other)?;
    let dir = path.parent().unwrap_or(Path::new(""));
    let id = dir.file_name().unwrap_or_default().to_string_lossy().into_owned();
    let about = About::of(dir, &id);
    Ok((build(&list, &id, &about, harness, prefix), raw.len() as u64, String::new()))
}

fn build(list: &[Value], id: &str, about: &About, harness: Harness, prefix: &str) -> Batch {
    let mut out = Batch { replace_turns: true, ..Default::default() };
    let mut turn = format!("{prefix}:{id}:start");
    let mut started = false;
    for m in list {
        let ts = m["ts"].as_i64().unwrap_or(0);
        let text = m["text"].as_str().unwrap_or("");
        let what = m["say"].as_str().or(m["ask"].as_str()).unwrap_or("");
        match what {
            // The task itself is the first message ("task" in Cline, "text" in Roo Code).
            "task" | "user_feedback" | "text" if what != "text" || !started => {
                if !text.is_empty() {
                    started = true;
                    turn = format!("{prefix}:{id}:{ts}");
                    out.turn(&turn).prompt(text);
                }
            }
            "tool" => {
                if let Ok(t) = serde_json::from_str::<Value>(text) {
                    out.turn(&turn).tool(t["tool"].as_str().unwrap_or(""), t["path"].as_str(), None);
                }
            }
            "command" => out.turn(&turn).tool("execute_command", None, Some(text)),
            "api_req_started" | "subagent_usage" => {
                let Ok(r) = serde_json::from_str::<Value>(text) else { continue };
                let n = |k: &str| r[k].as_u64().unwrap_or(0);
                let (input, read, write) = (n("tokensIn"), n("cacheReads"), n("cacheWrites"));
                // Older Roo Code versions left cached prompt out too: it can't be more than the whole.
                let whole = harness != Harness::Cline && input >= read + write;
                let tokens = Tokens {
                    input: if whole { input - read - write } else { input },
                    output: n("tokensOut"),
                    cache_read: read,
                    cache_write_5m: write,
                    ..Default::default()
                };
                if tokens.total() == 0 {
                    continue; // still running, or it failed
                }
                let model = m["modelInfo"]["modelId"].as_str().or_else(|| about.model_at(ts)).unwrap_or("unknown");
                out.events.push(Event {
                    key: format!("{prefix}:{id}:{ts}"),
                    ts,
                    harness,
                    model: model.to_string(),
                    session_id: id.to_string(),
                    turn_id: Some(turn.clone()),
                    cwd: about.cwd.clone(),
                    branch: None,
                    sidechain: what == "subagent_usage",
                    fast: false,
                    tokens,
                    cost_actual: r["cost"].as_f64(),
                    account: None,
                });
            }
            _ => {}
        }
    }
    out
}

pub fn is_session(name: &str) -> bool {
    name.ends_with(".messages.json")
}

/// The session a `.messages.json` belongs to: its folder.
pub fn session_id(path: &Path) -> String {
    path.parent().and_then(|p| p.file_name()).unwrap_or_default().to_string_lossy().into_owned()
}

/// Cline's newer sessions. A subagent's file sits in its session's folder.
pub fn read_session(path: &Path, _from: u64, _state: &str) -> Read {
    let raw = std::fs::read(path)?;
    let v: Value = serde_json::from_slice(&raw).map_err(io::Error::other)?;
    let id = session_id(path);
    let stem = path.file_name().unwrap_or_default().to_string_lossy().trim_end_matches(".messages.json").to_string();
    let about = path.parent().and_then(|d| json(&d.join(format!("{id}.json")))).unwrap_or_default();
    Ok((session(&v, &id, &stem, &about), raw.len() as u64, String::new()))
}

fn session(v: &Value, id: &str, stem: &str, about: &Value) -> Batch {
    let cwd = about["cwd"].as_str().or(about["workspace_root"].as_str()).unwrap_or_default();
    let mut out = Batch { replace_turns: true, ..Default::default() };
    let mut turn = format!("cline:{stem}:start");
    for (i, m) in v["messages"].as_array().into_iter().flatten().enumerate() {
        let key = m["id"].as_str().map(str::to_string).unwrap_or_else(|| i.to_string());
        if m["role"] == "user" {
            let text = super::text_of(&m["content"]);
            if !text.trim().is_empty() {
                turn = format!("cline:{stem}:{key}");
                out.turn(&turn).prompt(&text);
            }
            continue;
        }
        for b in m["content"].as_array().into_iter().flatten().filter(|b| b["type"] == "tool_use") {
            let a = &b["input"];
            let file = a["path"].as_str().or(a["file_path"].as_str());
            let cmd = super::command_text(&a["command"]).or_else(|| super::command_text(&a["commands"]));
            out.turn(&turn).tool(b["name"].as_str().unwrap_or(""), file, cmd.as_deref());
        }
        let n = |k: &str| m["metrics"][k].as_u64().unwrap_or(0);
        let (read, write) = (n("cacheReadTokens"), n("cacheWriteTokens"));
        let tokens = Tokens {
            input: n("inputTokens").saturating_sub(read + write),
            output: n("outputTokens"),
            cache_read: read,
            cache_write_5m: write,
            ..Default::default()
        };
        let Some(ts) = m["ts"].as_i64().filter(|_| tokens.total() > 0) else { continue };
        out.events.push(Event {
            key: format!("cline:{stem}:{key}"),
            ts,
            harness: Harness::Cline,
            model: m["modelInfo"]["id"].as_str().or(about["model"].as_str()).unwrap_or("unknown").to_string(),
            session_id: id.to_string(),
            turn_id: Some(turn.clone()),
            cwd: cwd.to_string(),
            branch: None,
            sidechain: stem != id,
            fast: false,
            tokens,
            cost_actual: m["metrics"]["cost"].as_f64(),
            account: None,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn say(ts: i64, say: &str, text: &str) -> Value {
        json!({ "ts": ts, "type": "say", "say": say, "text": text })
    }

    #[test]
    fn a_task_folder() {
        let root = std::env::temp_dir().join(format!("tr-cline-{}", std::process::id()));
        let dir = root.join("tasks").join("1700");
        std::fs::create_dir_all(&dir).unwrap();
        let usage = r#"{"request":"x","tokensIn":100,"tokensOut":20,"cacheWrites":30,"cacheReads":50,"cost":0.012}"#;
        let msgs = json!([
            say(1, "text", "add a feature"),
            say(2, "api_req_started", usage),
            { "ts": 3, "type": "ask", "ask": "tool", "text": r#"{"tool":"appliedDiff","path":"src/a.ts"}"# },
            { "ts": 4, "type": "ask", "ask": "command", "text": "npm test" },
            say(5, "text", "the assistant talks"),
            say(6, "user_feedback", "fix the bug"),
            say(7, "api_req_started", r#"{"request":"still running"}"#),
            say(8, "api_req_started", usage)
        ]);
        std::fs::write(dir.join(TASK_FILE), msgs.to_string()).unwrap();
        let env = "<environment_details>\n# Current Workspace Directory (/x/shop) Files\na\n<model>deepseek/deepseek-v4</model>\n</environment_details>";
        let api = json!([{ "role": "user", "ts": 1, "content": [{ "type": "text", "text": env }] }]);
        std::fs::write(dir.join("api_conversation_history.json"), api.to_string()).unwrap();

        // Roo Code: tokensIn is the whole prompt.
        let (b, ..) = read_roo(&dir.join(TASK_FILE), 0, "").unwrap();
        assert_eq!(b.events.len(), 2);
        let e = &b.events[0];
        assert_eq!((e.key.as_str(), e.model.as_str(), e.cwd.as_str()), ("roo:1700:2", "deepseek/deepseek-v4", "/x/shop"));
        assert_eq!(e.tokens, Tokens { input: 20, output: 20, cache_read: 50, cache_write_5m: 30, ..Default::default() });
        assert_eq!(e.cost_actual, Some(0.012));
        assert_eq!((b.turns["roo:1700:1"].edit_src, b.turns["roo:1700:1"].cmd_test), (1, 1));
        assert_eq!(b.events[1].turn_id.as_deref(), Some("roo:1700:6"));
        assert_eq!(b.turns.len(), 2, "what the assistant says isn't a prompt");
        // Cline: it's the uncached part.
        let (b, ..) = read_cline(&dir.join(TASK_FILE), 0, "").unwrap();
        assert_eq!((b.events[0].tokens.input, b.events[0].harness), (100, Harness::Cline));
        // Its folder and models from its own files, where it has them.
        std::fs::create_dir_all(root.join("state")).unwrap();
        std::fs::write(root.join("state/taskHistory.json"), r#"[{"id":"1700","cwdOnTaskInitialization":"/x/cline-app"}]"#).unwrap();
        std::fs::write(dir.join("task_metadata.json"), r#"{"model_usage":[{"ts":1,"model_id":"a"},{"ts":7,"model_id":"b"}]}"#).unwrap();
        let (b, ..) = read_cline(&dir.join(TASK_FILE), 0, "").unwrap();
        assert_eq!((b.events[0].cwd.as_str(), b.events[0].model.as_str(), b.events[1].model.as_str()), ("/x/cline-app", "a", "b"));
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn a_newer_session() {
        let v = json!({ "messages": [
            { "id": "m1", "role": "user", "content": "write tests" },
            { "id": "m2", "role": "assistant", "ts": 5, "content": [{ "type": "tool_use", "name": "editor", "input": { "path": "a_test.ts" } }],
              "modelInfo": { "id": "claude-sonnet-4-5", "provider": "anthropic" },
              "metrics": { "inputTokens": 100, "outputTokens": 7, "cacheReadTokens": 60, "cacheWriteTokens": 10, "cost": 0.5 } },
            { "id": "m3", "role": "user", "content": [{ "type": "tool_result", "content": "ok" }] }
        ]});
        let b = session(&v, "sess", "sess", &json!({ "cwd": "/x/app", "model": "m" }));
        assert_eq!(b.events.len(), 1);
        let e = &b.events[0];
        assert_eq!((e.tokens.input, e.tokens.cache_read, e.cwd.as_str(), e.sidechain), (30, 60, "/x/app", false));
        assert_eq!(b.turns["cline:sess:m1"].edit_test, 1);
        assert_eq!(b.turns.len(), 1, "a tool result isn't a prompt");
        assert_eq!(session_id(Path::new("/s/abc/abc.messages.json")), "abc");
    }
}
