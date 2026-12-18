//! Agent runway (SPEC.md §6.7): AI agents (Claude Code, Codex, …) ask Tokenrunway whether to keep
//! working, and pause until a limit resets when the allowance falls to the user's pause point.
//!
//! `tokenrunway --mcp` is a stdio MCP server (JSON-RPC 2.0, one message per line) with two
//! tools: `check_runway` (continue, pause or unknown, from the app's `status.json`) and
//! `wait_for_reset` (blocks until the pause is over, or up to a few minutes, so a long wait is a
//! few calls the agent repeats). Only windows that reset count: a balance with no reset never
//! pauses an agent. The tools only read the status file; they never see a login or a key.
//!
//! The skill (`skills/tokenrunway/SKILL.md`) and the server's instructions tell the agent when
//! to check and how to pause. Settings → Agents installs both (src-tauri/src/agents).

use crate::cli::{self, StatusFile};
use crate::forecast;
use serde::Serialize;
use serde_json::{json, Map, Value};
use std::io::{BufRead, Write};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub const SERVER_NAME: &str = "tokenrunway";
pub const SKILL: &str = include_str!("../../../skills/tokenrunway/SKILL.md");
/// Pause at this % left, unless the user picked another (Settings → Agents)
pub const DEFAULT_PAUSE_LEFT: f64 = 10.0;
/// How long one `wait_for_reset` call waits at most, unless the server was started with
/// `--wait-minutes`: under the 10 minutes some agent apps allow a tool call.
pub const DEFAULT_WAIT_MINUTES: u64 = 9;
pub const MAX_WAIT_MINUTES: u64 = 55;
/// How often a wait re-reads the status file.
const POLL: Duration = Duration::from_secs(60);

/// The versions that start with `initialize`, newest first (as Rattleboard's server).
pub const PROTOCOL_VERSIONS: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
/// The stateless versions: no `initialize`; each request names its version in `params._meta`.
pub const STATELESS_VERSIONS: [&str; 1] = ["2026-07-28"];
const META_VERSION: &str = "io.modelcontextprotocol/protocolVersion";

pub const INSTRUCTIONS: &str = "Tokenrunway watches the user's AI plan limits (5-hour, daily, weekly, monthly, credit caps). \
Call check_runway before a multi-step task and again between major steps (every 10-20 tool calls). If it says \"pause\": \
finish the edit in progress so nothing is left broken, tell the user in a line which limit is low and when it resets, \
then call wait_for_reset, again and again while it says \"pause\", and resume the task when it says \"continue\". \
\"unknown\" means keep working. If the user tells you to keep going or stop waiting, do what they say.";

/// The providers an agent app's own plan comes from, by its MCP client name ("claude-code").
/// Empty: any account counts (an app that can use any provider, or one we don't know).
pub fn providers_for_client(client: &str) -> Vec<String> {
    let c = client.trim().to_ascii_lowercase();
    let p: &[&str] = if c.starts_with("claude") {
        &["anthropic"]
    } else if c.starts_with("codex") {
        &["openai"]
    } else if c.starts_with("gemini") {
        &["gemini"]
    } else if c.starts_with("cursor") {
        &["cursor"]
    } else if c.contains("copilot") || c.contains("visual studio code") || c.starts_with("vscode") {
        &["copilot"]
    } else {
        &[]
    };
    p.iter().map(|s| s.to_string()).collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Action {
    Continue,
    Pause,
    Unknown,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RunwayWindow {
    pub account: String,
    pub provider: String,
    pub window: String,
    /// % left, 0–100
    pub left_pct: f64,
    pub resets_at: Option<i64>,
    /// "1h 12m"
    pub resets_in: Option<String>,
    /// At or under the pause point, and not reset yet
    pub pausing: bool,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Runway {
    pub action: Action,
    /// One plain sentence for the agent (and the user) to read
    pub message: String,
    /// The user's pause point, % left (0: never pause)
    pub pause_at_left_pct: f64,
    /// When every pausing window has reset (ms)
    pub resume_at: Option<i64>,
    pub resume_in: Option<String>,
    /// The windows it checked: those that reset, of the agent's own accounts
    pub windows: Vec<RunwayWindow>,
}

/// Whether to keep working: pause when any window that resets has `pause_left`% left or less.
/// `providers` narrows it to the agent's own accounts (empty: all of them).
pub fn check(status: Option<&StatusFile>, providers: &[String], now: i64) -> Runway {
    let pause_left = status.and_then(|s| s.agent_pause_left).unwrap_or(DEFAULT_PAUSE_LEFT).clamp(0.0, 100.0);
    let done = |action, message: String, windows: Vec<RunwayWindow>, resume_at: Option<i64>| Runway {
        action,
        message,
        pause_at_left_pct: pause_left,
        resume_at,
        resume_in: resume_at.map(|r| forecast::duration(r - now)),
        windows,
    };
    let s = match status {
        Some(s) if !s.is_stale(now) => s,
        _ => {
            let why = cli::freshness(status, now).unwrap_or_default();
            return done(Action::Unknown, format!("{why} Keep working."), vec![], None);
        }
    };
    let mine: Vec<_> =
        s.accounts.iter().filter(|a| providers.is_empty() || providers.iter().any(|p| a.provider.eq_ignore_ascii_case(p))).collect();
    if mine.is_empty() {
        return done(
            Action::Unknown,
            format!("Tokenrunway has no {} account, so it has nothing to pause for. Keep working.", providers.join(" or ")),
            vec![],
            None,
        );
    }
    let windows: Vec<RunwayWindow> = mine
        .iter()
        .flat_map(|a| {
            a.windows.iter().filter(|w| w.resets_at.is_some()).map(|w| {
                let left = (100.0 - w.pct).clamp(0.0, 100.0);
                // A reset time in the past means it has reset since the app last read it.
                let ahead = w.resets_at.filter(|r| *r > now);
                RunwayWindow {
                    account: a.name.clone(),
                    provider: a.provider.clone(),
                    window: w.label.clone(),
                    left_pct: (left * 10.0).round() / 10.0,
                    resets_at: w.resets_at,
                    resets_in: ahead.map(|r| forecast::duration(r - now)),
                    pausing: pause_left > 0.0 && left <= pause_left && ahead.is_some(),
                }
            })
        })
        .collect();
    if windows.is_empty() {
        return done(
            Action::Unknown,
            "None of these plans has a limit that resets, so there's nothing to pause for. Keep working.".into(),
            windows,
            None,
        );
    }
    let pausing: Vec<&RunwayWindow> = windows.iter().filter(|w| w.pausing).collect();
    if let Some(resume_at) = pausing.iter().filter_map(|w| w.resets_at).max() {
        let what = pausing
            .iter()
            .map(|w| {
                format!("{} {} has {:.0}% left (resets in {})", w.account, w.window, w.left_pct, w.resets_in.as_deref().unwrap_or("?"))
            })
            .collect::<Vec<_>>()
            .join("; ");
        let msg = format!(
            "Pause: {what}. The user pauses agents at {pause_left:.0}% left. Finish the current edit, tell the user, then call wait_for_reset until it says continue (about {}, at {}).",
            forecast::duration(resume_at - now),
            forecast::when(resume_at, now)
        );
        return done(Action::Pause, msg, windows, Some(resume_at));
    }
    let tight = windows.iter().min_by(|a, b| a.left_pct.total_cmp(&b.left_pct)).expect("not empty");
    let msg = if pause_left > 0.0 {
        format!(
            "Continue: the tightest is {} {} with {:.0}% left (pauses at {pause_left:.0}%).",
            tight.account, tight.window, tight.left_pct
        )
    } else {
        format!("Continue: pausing is off. The tightest is {} {} with {:.0}% left.", tight.account, tight.window, tight.left_pct)
    };
    done(Action::Continue, msg, windows, None)
}

/// `wait_for_reset`: re-reads the status every minute until the pause is over or `max` passes.
pub fn wait(
    read: &dyn Fn() -> Option<StatusFile>,
    providers: &[String],
    max: Duration,
    now: &dyn Fn() -> i64,
    sleep: &dyn Fn(Duration),
) -> Runway {
    let start = now();
    loop {
        let t = now();
        let mut r = check(read().as_ref(), providers, t);
        if r.action != Action::Pause {
            if t > start {
                r.message = format!("Resumed after {}. {}", forecast::duration(t - start), r.message);
            }
            return r;
        }
        let left = max.as_millis() as i64 - (t - start);
        if left <= 0 {
            r.message = format!(
                "Still paused: the limit resets in {}. Call wait_for_reset again (don't tell the user again).",
                r.resume_in.clone().unwrap_or_else(|| "a while".into())
            );
            return r;
        }
        // Wake a little after the reset, or at the next poll, whichever is first.
        let to_reset = r.resume_at.map(|ra| (ra - t + 5_000).max(1_000)).unwrap_or(i64::MAX);
        sleep(Duration::from_millis(left.min(to_reset).min(POLL.as_millis() as i64).max(1_000) as u64));
    }
}

// ---------------------------------------------------------------- MCP

pub fn tools() -> Value {
    json!([
        {
            "name": "check_runway",
            "title": "Check the AI allowance",
            "description": "Whether to keep working or pause until the user's plan limit resets. Returns action continue, pause or unknown, a one-line message, and the 5-hour, daily, weekly, monthly or credit windows checked with % left and reset times. Call it before a multi-step task and between major steps. On pause: finish the current edit, tell the user, then call wait_for_reset.",
            "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false },
            "annotations": { "readOnlyHint": true, "openWorldHint": false }
        },
        {
            "name": "wait_for_reset",
            "title": "Wait for the limit to reset",
            "description": "Pauses until the limit that check_runway said to pause for resets, then returns action continue. Waits at most max_minutes per call; if it returns pause again, call it again. Use only after check_runway said pause.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "max_minutes": { "type": "integer", "minimum": 1, "maximum": MAX_WAIT_MINUTES, "description": "Longest this call waits before returning (the default suits this app)." }
                },
                "additionalProperties": false
            },
            "annotations": { "readOnlyHint": true, "openWorldHint": false }
        }
    ])
}

/// How the server was started: `--provider anthropic` (repeatable) and `--wait-minutes 55`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ServeOpts {
    pub providers: Vec<String>,
    pub wait_minutes: Option<u64>,
}

impl ServeOpts {
    pub fn parse<'a>(args: impl IntoIterator<Item = &'a str>) -> Result<Self, String> {
        let mut o = Self::default();
        let mut it = args.into_iter();
        while let Some(a) = it.next() {
            let (flag, inline) = match a.split_once('=') {
                Some((f, v)) if f.starts_with("--") => (f, Some(v.to_string())),
                _ => (a, None),
            };
            let mut value = |name: &str| inline.clone().or_else(|| it.next().map(str::to_string)).ok_or(format!("{name} needs a value"));
            match flag {
                "--mcp" => {}
                "--provider" => {
                    o.providers.extend(value("--provider")?.split(',').map(|p| p.trim().to_ascii_lowercase()).filter(|p| !p.is_empty()))
                }
                "--wait-minutes" => {
                    let v = value("--wait-minutes")?;
                    o.wait_minutes = Some(
                        v.parse::<u64>()
                            .ok()
                            .filter(|m| (1..=MAX_WAIT_MINUTES).contains(m))
                            .ok_or(format!("--wait-minutes {v} isn't 1 to {MAX_WAIT_MINUTES}"))?,
                    );
                }
                _ => return Err(format!("unknown option {a}")),
            }
        }
        Ok(o)
    }
}

/// Where the server reads the status, the time and how it sleeps (tests replace them).
pub struct Env {
    pub read: Box<dyn Fn() -> Option<StatusFile> + Send + Sync>,
    pub now: Box<dyn Fn() -> i64 + Send + Sync>,
    pub sleep: Box<dyn Fn(Duration) + Send + Sync>,
}

impl Env {
    pub fn system() -> Self {
        Self {
            read: Box::new(|| {
                let dir = cli::data_dir()?;
                serde_json::from_str(&std::fs::read_to_string(dir.join(cli::STATUS_FILE)).ok()?).ok()
            }),
            now: Box::new(crate::now_ms),
            sleep: Box::new(std::thread::sleep),
        }
    }
}

/// One stdio connection: who the client is, from `initialize`.
pub struct Server {
    opts: ServeOpts,
    env: Env,
    client: Mutex<Option<String>>,
}

fn rpc_error(id: Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

fn rpc_result(id: Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

fn all_versions() -> Vec<&'static str> {
    STATELESS_VERSIONS.iter().chain(PROTOCOL_VERSIONS.iter()).copied().collect()
}

fn server_info() -> Value {
    json!({ "name": SERVER_NAME, "title": "Tokenrunway", "version": env!("CARGO_PKG_VERSION") })
}

impl Server {
    pub fn new(opts: ServeOpts, env: Env) -> Self {
        Self { opts, env, client: Mutex::new(None) }
    }

    /// The agent's providers: from `--provider`, else from who the client says it is.
    fn providers(&self, params: &Value) -> Vec<String> {
        if !self.opts.providers.is_empty() {
            return self.opts.providers.clone();
        }
        let per_call = params
            .get("_meta")
            .and_then(|m| m.get("io.modelcontextprotocol/clientInfo"))
            .and_then(|c| c.get("name"))
            .and_then(Value::as_str);
        let known = self.client.lock().unwrap().clone();
        per_call.or(known.as_deref()).map(providers_for_client).unwrap_or_default()
    }

    fn call(&self, name: &str, args: &Map<String, Value>, params: &Value) -> Result<Runway, String> {
        let providers = self.providers(params);
        match name {
            "check_runway" => Ok(check((self.env.read)().as_ref(), &providers, (self.env.now)())),
            "wait_for_reset" => {
                let minutes = match args.get("max_minutes") {
                    None | Some(Value::Null) => self.opts.wait_minutes.unwrap_or(DEFAULT_WAIT_MINUTES),
                    Some(v) => v
                        .as_f64()
                        .filter(|m| *m >= 1.0)
                        .ok_or("max_minutes must be a whole number of minutes")?
                        .min(MAX_WAIT_MINUTES as f64) as u64,
                };
                Ok(wait(&*self.env.read, &providers, Duration::from_secs(minutes * 60), &*self.env.now, &*self.env.sleep))
            }
            _ => Err(format!("Unknown tool {name}")),
        }
    }

    /// Answers one message; None for notifications and responses.
    pub fn handle(&self, msg: Value) -> Option<Value> {
        if let Value::Array(items) = msg {
            if items.is_empty() {
                return Some(rpc_error(Value::Null, -32600, "Empty batch"));
            }
            let out: Vec<Value> = items.into_iter().filter_map(|m| self.handle(m)).collect();
            return (!out.is_empty()).then_some(Value::Array(out));
        }
        let Some(o) = msg.as_object() else { return Some(rpc_error(Value::Null, -32600, "Invalid request")) };
        let method = o.get("method").and_then(Value::as_str);
        let (Some(method), Some(id)) = (method, o.get("id").cloned()) else {
            return if method.is_none() && o.get("id").is_none() { Some(rpc_error(Value::Null, -32600, "Invalid request")) } else { None };
        };
        if o.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
            return Some(rpc_error(id, -32600, "jsonrpc must be \"2.0\""));
        }
        let params = o.get("params").cloned().unwrap_or(json!({}));
        let stateless = match params.get("_meta").and_then(|m| m.get(META_VERSION)).and_then(Value::as_str) {
            Some(v) if !all_versions().contains(&v) => {
                let mut e = rpc_error(id, -32022, "Unsupported protocol version");
                e["error"]["data"] = json!({ "supported": all_versions(), "requested": v });
                return Some(e);
            }
            Some(v) => STATELESS_VERSIONS.contains(&v),
            None => false,
        };
        let mut answer = self.method(method, id, &params);
        if stateless && answer.get("result").is_some_and(Value::is_object) {
            answer["result"]["resultType"] = json!("complete");
            if method.ends_with("/list") {
                answer["result"]["ttlMs"] = json!(300_000);
                answer["result"]["cacheScope"] = json!("public");
            }
        }
        Some(answer)
    }

    fn method(&self, method: &str, id: Value, params: &Value) -> Value {
        match method {
            "initialize" => {
                if let Some(n) = params.get("clientInfo").and_then(|c| c.get("name")).and_then(Value::as_str) {
                    *self.client.lock().unwrap() = Some(n.to_string());
                }
                let asked = params.get("protocolVersion").and_then(Value::as_str);
                let version = asked.and_then(|r| PROTOCOL_VERSIONS.iter().find(|v| **v == r).copied()).unwrap_or(PROTOCOL_VERSIONS[0]);
                rpc_result(
                    id,
                    json!({ "protocolVersion": version, "capabilities": { "tools": { "listChanged": false } }, "serverInfo": server_info(), "instructions": INSTRUCTIONS }),
                )
            }
            "server/discover" => rpc_result(
                id,
                json!({
                    "supportedVersions": all_versions(),
                    "capabilities": { "tools": { "listChanged": false } },
                    "_meta": { "io.modelcontextprotocol/serverInfo": server_info() },
                    "instructions": INSTRUCTIONS
                }),
            ),
            "ping" => rpc_result(id, json!({})),
            "tools/list" => rpc_result(id, json!({ "tools": tools() })),
            "tools/call" => {
                let Some(name) = params.get("name").and_then(Value::as_str) else {
                    return rpc_error(id, -32602, "tools/call needs a tool name");
                };
                if !tools().as_array().unwrap().iter().any(|t| t["name"] == name) {
                    return rpc_error(id, -32602, &format!("Unknown tool: {name}"));
                }
                let empty = Map::new();
                let args = match params.get("arguments") {
                    None | Some(Value::Null) => &empty,
                    Some(Value::Object(a)) => a,
                    Some(_) => return rpc_error(id, -32602, "arguments must be an object"),
                };
                let result = match self.call(name, args, params) {
                    Ok(r) => {
                        let structured = serde_json::to_value(&r).unwrap_or_default();
                        let text = format!("{}\n\n{}", r.message, serde_json::to_string_pretty(&structured).unwrap_or_default());
                        json!({ "content": [{ "type": "text", "text": text }], "structuredContent": structured, "isError": false })
                    }
                    Err(e) => json!({ "content": [{ "type": "text", "text": e }], "isError": true }),
                };
                rpc_result(id, result)
            }
            "resources/list" => rpc_result(id, json!({ "resources": [] })),
            "prompts/list" => rpc_result(id, json!({ "prompts": [] })),
            _ => rpc_error(id, -32601, &format!("Method not found: {method}")),
        }
    }

    fn handle_text(&self, text: &str) -> Option<Value> {
        match serde_json::from_str::<Value>(text) {
            Ok(v) => self.handle(v),
            Err(_) => Some(rpc_error(Value::Null, -32700, "Parse error")),
        }
    }
}

/// MCP over stdio until the input closes. Tool calls run on their own threads, so a long
/// `wait_for_reset` doesn't hold up pings or a second call.
pub fn serve(server: Server, input: impl BufRead, output: impl Write + Send + 'static) {
    let server = Arc::new(server);
    let out = Arc::new(Mutex::new(output));
    let send = |out: &Arc<Mutex<dyn Write + Send>>, v: Value| {
        let mut o = out.lock().unwrap();
        let _ = writeln!(o, "{v}");
        let _ = o.flush();
    };
    let out: Arc<Mutex<dyn Write + Send>> = out;
    let mut workers = vec![];
    for line in input.lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let slow = line.contains("\"tools/call\"");
        if slow {
            let (s, o) = (server.clone(), out.clone());
            workers.push(std::thread::spawn(move || {
                if let Some(v) = s.handle_text(&line) {
                    send(&o, v);
                }
            }));
        } else if let Some(v) = server.handle_text(&line) {
            send(&out, v);
        }
    }
    for w in workers {
        let _ = w.join();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::{StatusAccount, StatusWindow};
    use std::sync::atomic::{AtomicI64, Ordering};

    const NOW: i64 = 1_792_807_612_967;
    const H: i64 = 3_600_000;

    fn status(pause: Option<f64>, claude_5h: f64, written: i64) -> StatusFile {
        let w = |id: &str, pct: f64, resets: Option<i64>| StatusWindow {
            id: id.into(),
            label: id.into(),
            pct,
            resets_at: resets,
            ..Default::default()
        };
        StatusFile {
            written_at: written,
            agent_pause_left: pause,
            accounts: vec![
                StatusAccount {
                    name: "Claude — work".into(),
                    provider: "anthropic".into(),
                    windows: vec![w("5-hour", claude_5h, Some(NOW + H)), w("Weekly", 40.0, Some(NOW + 50 * H))],
                    ..Default::default()
                },
                StatusAccount {
                    name: "OpenRouter".into(),
                    provider: "openrouter".into(),
                    windows: vec![w("Credits", 99.0, None)],
                    ..Default::default()
                },
            ],
            ..Default::default()
        }
    }

    #[test]
    fn decides() {
        let anth = vec!["anthropic".to_string()];
        let r = check(Some(&status(None, 50.0, NOW)), &anth, NOW);
        assert_eq!((r.action, r.windows.len(), r.pause_at_left_pct), (Action::Continue, 2, 10.0));
        let r = check(Some(&status(None, 92.0, NOW)), &anth, NOW);
        assert_eq!((r.action, r.resume_at), (Action::Pause, Some(NOW + H)));
        assert!(r.message.starts_with("Pause: Claude — work 5-hour has 8% left (resets in 1h 0m)"), "{}", r.message);
        // The user's own pause point; 0 turns pausing off.
        assert_eq!(check(Some(&status(Some(5.0), 92.0, NOW)), &anth, NOW).action, Action::Continue);
        assert_eq!(check(Some(&status(Some(0.0), 100.0, NOW)), &anth, NOW).action, Action::Continue);
        // A window with no reset never pauses (OpenRouter credits at 99%).
        let r = check(Some(&status(None, 50.0, NOW)), &[], NOW);
        assert_eq!((r.action, r.windows.len()), (Action::Continue, 2));
        let r = check(Some(&status(None, 50.0, NOW)), &["openrouter".to_string()], NOW);
        assert_eq!(r.action, Action::Unknown);
        // Past its reset time: it has reset since the app read it.
        assert_eq!(check(Some(&status(None, 95.0, NOW + H + 1)), &anth, NOW + H + 1).action, Action::Continue);
        // No app, or a stale file, or no such account: keep working.
        assert_eq!(check(None, &anth, NOW).action, Action::Unknown);
        assert_eq!(check(Some(&status(None, 95.0, NOW - H)), &anth, NOW).action, Action::Unknown);
        assert_eq!(check(Some(&status(None, 95.0, NOW)), &["openai".to_string()], NOW).action, Action::Unknown);
    }

    #[test]
    fn waits_for_the_reset() {
        let clock = Arc::new(AtomicI64::new(NOW));
        let (c1, c2, c3) = (clock.clone(), clock.clone(), clock.clone());
        let read = move || {
            let t = c1.load(Ordering::SeqCst);
            Some(status(None, if t < NOW + H { 95.0 } else { 3.0 }, t))
        };
        let now = move || c2.load(Ordering::SeqCst);
        let sleep = move |d: Duration| {
            c3.fetch_add(d.as_millis() as i64, Ordering::SeqCst);
        };
        let anth = vec!["anthropic".to_string()];
        // Not long enough: still paused.
        let r = wait(&read, &anth, Duration::from_secs(9 * 60), &now, &sleep);
        assert_eq!(r.action, Action::Pause);
        assert!(r.message.starts_with("Still paused"), "{}", r.message);
        // Long enough: resumes just after the reset.
        let r = wait(&read, &anth, Duration::from_secs(55 * 60), &now, &sleep);
        assert_eq!(r.action, Action::Continue, "{}", r.message);
        let t = clock.load(Ordering::SeqCst);
        assert!((NOW + H..NOW + H + 2 * 60_000).contains(&t));
    }

    #[test]
    fn speaks_mcp() {
        let env = Env { read: Box::new(|| Some(status(None, 95.0, NOW))), now: Box::new(|| NOW), sleep: Box::new(|_| {}) };
        let s = Server::new(ServeOpts::default(), env);
        let r = s.handle(json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18", "clientInfo": {"name": "claude-code"}}})).unwrap();
        assert_eq!(r["result"]["protocolVersion"], "2025-06-18");
        assert!(s.handle(json!({"jsonrpc": "2.0", "method": "notifications/initialized"})).is_none());
        let r = s.handle(json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"})).unwrap();
        assert_eq!(r["result"]["tools"].as_array().unwrap().len(), 2);
        // Claude Code's own accounts: Anthropic.
        let r = s.handle(json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "check_runway"}})).unwrap();
        assert_eq!(r["result"]["structuredContent"]["action"], "pause");
        assert_eq!(r["result"]["structuredContent"]["windows"].as_array().unwrap().len(), 2);
        let r = s.handle(json!({"jsonrpc": "2.0", "id": 4, "method": "nope"})).unwrap();
        assert_eq!(r["error"]["code"], -32601);
        assert_eq!(s.handle_text("{not json").unwrap()["error"]["code"], -32700);
    }

    #[test]
    fn serve_options_and_clients() {
        let o = ServeOpts::parse(["--mcp", "--provider", "openai", "--wait-minutes=55"]).unwrap();
        assert_eq!(o, ServeOpts { providers: vec!["openai".into()], wait_minutes: Some(55) });
        assert!(ServeOpts::parse(["--wait-minutes", "90"]).is_err());
        assert_eq!(providers_for_client("codex-mcp-client"), vec!["openai"]);
        assert_eq!(providers_for_client("claude-code"), vec!["anthropic"]);
        assert!(providers_for_client("opencode").is_empty());
        assert!(SKILL.replace("\r\n", "\n").starts_with("---\nname: tokenrunway\n"));
    }
}
