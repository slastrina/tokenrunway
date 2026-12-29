//! The agent apps Settings → Agents can connect, where each keeps its config, and the exact
//! edits each switch makes: connecting adds the `tokenrunway --mcp` server entry; the Tokenrunway
//! skill, where the app has skills, and Claude Code's hook that holds tool calls at the pause
//! point are each the user's own choice on top. Ported from Rattleboard's Settings → Agents
//! (same author).
//!
//! `plan` works out each file's text after a change without touching anything, so the popover
//! can show a preview first. Every edit is targeted (see `jsonc`; Codex's TOML goes through
//! toml_edit), so the rest of each file stays as it was, and disconnecting takes out exactly
//! what connecting put in, including any containers it had to create.
//!
//! Config formats (as Rattleboard, checked against each app's documentation):
//! - Claude Code: ~/.claude.json "mcpServers" (user scope); skills in ~/.claude/skills;
//!   hooks in ~/.claude/settings.json "hooks"."PreToolUse".
//! - Codex CLI: $CODEX_HOME/config.toml [mcp_servers.<name>] with `tool_timeout_sec`; skills in
//!   ~/.agents/skills.
//! - Gemini CLI: ~/.gemini/settings.json "mcpServers" with "timeout" (ms); ~/.gemini/skills.
//! - Cursor: ~/.cursor/mcp.json "mcpServers"; ~/.cursor/skills.
//! - VS Code: <user dir>/mcp.json "servers" {"type": "stdio"}; skills in ~/.copilot/skills.
//! - opencode: ~/.config/opencode/opencode.json(c) "mcp" {"type": "local", "command": [...]};
//!   skills in ~/.config/opencode/skills.
//!
//! Each entry passes `--provider` (the app's own plan, so Claude Code pauses for Claude's
//! windows and Codex for ChatGPT's) and `--wait-minutes` (how long one `wait_for_reset` may
//! block: long where the entry raises the app's tool timeout, short where it can't).

use super::jsonc::{self, path, J};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use tokenrunway_core::agent::{DEFAULT_WAIT_MINUTES, MAX_WAIT_MINUTES, SERVER_NAME as SERVER, SKILL};

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Os {
    Mac,
    Windows,
    Linux,
}

/// Where things are on this computer. Tests point it at a temporary folder.
#[derive(Clone, Debug)]
pub struct Env {
    pub os: Os,
    pub home: PathBuf,
    /// %APPDATA% (Windows)
    pub appdata: Option<PathBuf>,
    /// $XDG_CONFIG_HOME
    pub xdg_config: Option<PathBuf>,
    pub codex_home: Option<PathBuf>,
    pub claude_config_dir: Option<PathBuf>,
}

fn env_path(k: &str) -> Option<PathBuf> {
    std::env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from)
}

impl Env {
    pub fn system() -> Env {
        let os = if cfg!(target_os = "macos") {
            Os::Mac
        } else if cfg!(windows) {
            Os::Windows
        } else {
            Os::Linux
        };
        Env {
            os,
            home: env_path(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).or_else(dirs::home_dir).unwrap_or_default(),
            appdata: env_path("APPDATA").or_else(|| if cfg!(windows) { dirs::config_dir() } else { None }),
            xdg_config: env_path("XDG_CONFIG_HOME"),
            codex_home: env_path("CODEX_HOME"),
            claude_config_dir: env_path("CLAUDE_CONFIG_DIR"),
        }
    }

    fn dot_config(&self) -> PathBuf {
        self.xdg_config.clone().unwrap_or_else(|| self.home.join(".config"))
    }

    fn app_support(&self) -> PathBuf {
        match self.os {
            Os::Mac => self.home.join("Library/Application Support"),
            Os::Windows => self.appdata.clone().unwrap_or_else(|| self.home.join("AppData/Roaming")),
            Os::Linux => self.dot_config(),
        }
    }

    fn claude_dir(&self) -> PathBuf {
        self.claude_config_dir.clone().unwrap_or_else(|| self.home.join(".claude"))
    }

    fn codex_dir(&self) -> PathBuf {
        self.codex_home.clone().unwrap_or_else(|| self.home.join(".codex"))
    }
}

/// How agent apps start Tokenrunway: this executable.
#[derive(Clone, Debug, Default)]
pub struct Launch {
    pub exe: String,
}

/// `--mcp --provider <p> --wait-minutes <n>`
fn mcp_args(provider: Option<&str>, wait: u64) -> Vec<String> {
    let mut a = vec!["--mcp".to_string()];
    if let Some(p) = provider {
        a.extend(["--provider".to_string(), p.to_string()]);
    }
    a.extend(["--wait-minutes".to_string(), wait.to_string()]);
    a
}

#[derive(Clone, Debug)]
enum Piece {
    /// Object member `key` of the object at `at`
    Member { at: Vec<String>, key: String, value: J },
    /// An item of the array at `at`, recognised by `is_ours`
    Item { at: Vec<String>, value: J },
    /// [mcp_servers.tokenrunway] in Codex's config.toml
    TomlServer { argv: Vec<String>, tool_timeout_sec: i64 },
    /// A file of our own (the skill)
    Own { contents: String },
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Part {
    Mcp,
    Skill,
    /// Claude Code's hook that refuses tool calls at the pause point (agent.rs `hook`)
    Enforce,
}

/// What each part should be: there, gone, or (None) left as it is.
#[derive(Clone, Copy, Debug, Default)]
pub struct Want {
    pub mcp: Option<bool>,
    pub skill: Option<bool>,
    pub enforce: Option<bool>,
}

impl Want {
    /// One switch. Disconnecting takes the skill and the hook out too: without the tools, the first
    /// has nothing to call and the second would leave the agent stuck.
    pub fn switch(part: Part, on: bool) -> Self {
        match (part, on) {
            (Part::Mcp, false) => Self::all(false),
            (Part::Mcp, true) => Self { mcp: Some(true), ..Default::default() },
            (Part::Skill, _) => Self { skill: Some(on), ..Default::default() },
            (Part::Enforce, true) => Self { mcp: Some(true), enforce: Some(true), ..Default::default() },
            (Part::Enforce, false) => Self { enforce: Some(false), ..Default::default() },
        }
    }

    pub fn all(on: bool) -> Self {
        Self { mcp: Some(on), skill: Some(on), enforce: Some(on) }
    }

    fn of(&self, p: Part) -> Option<bool> {
        match p {
            Part::Mcp => self.mcp,
            Part::Skill => self.skill,
            Part::Enforce => self.enforce,
        }
    }
}

/// The hook entry that's ours: it runs this app's `hook` command.
fn is_ours(v: &serde_json::Value) -> bool {
    let s = v.to_string().to_lowercase();
    s.contains("tokenrunway") && (s.contains(" hook --provider") || s.contains("\"hook\""))
}

/// Claude Code's PreToolUse entry. On macOS and Linux the command is a shell line, which every
/// version runs; on Windows, where which shell runs it varies, the program and its arguments go
/// separately so none does.
fn enforce_hook(l: &Launch, os: Os) -> J {
    let run = if os == Os::Windows {
        vec![("command", J::s(l.exe.clone())), ("args", J::strs(&["hook", "--provider", "anthropic"]))]
    } else {
        let exe = l.exe.replace('\'', "'\\''");
        vec![("command", J::s(format!("'{exe}' hook --provider anthropic")))]
    };
    let mut h = vec![("type", J::s("command"))];
    h.extend(run);
    h.push(("timeout", J::N(10)));
    J::o(vec![("matcher", J::s("*")), ("hooks", J::A(vec![J::o(h)]))])
}

pub struct Harness {
    pub id: &'static str,
    pub name: &'static str,
    /// Any of these existing means the app is installed
    detect: Vec<PathBuf>,
    pub mcp_file: PathBuf,
    pieces: Vec<(Part, PathBuf, Piece)>,
    /// Which plan it pauses for, in words ("Claude", "any plan")
    pub watches: &'static str,
    pub note: &'static str,
}

impl Harness {
    pub fn has(&self, part: Part) -> bool {
        self.pieces.iter().any(|p| p.0 == part)
    }
    pub fn installed(&self) -> bool {
        self.detect.iter().any(|p| p.exists())
    }
    pub fn files(&self) -> Vec<PathBuf> {
        let mut v: Vec<PathBuf> = vec![];
        for (_, f, _) in &self.pieces {
            if !v.contains(f) {
                v.push(f.clone());
            }
        }
        v
    }
}

/// A stdio server entry; `extra` adds members such as Gemini's "timeout".
fn stdio_server(l: &Launch, with_type: bool, args: Vec<String>, extra: Vec<(&str, J)>) -> J {
    let mut o = vec![];
    if with_type {
        o.push(("type".to_string(), J::s("stdio")));
    }
    o.push(("command".to_string(), J::s(l.exe.clone())));
    o.push(("args".to_string(), J::A(args.into_iter().map(J::S).collect())));
    o.extend(extra.into_iter().map(|(k, v)| (k.to_string(), v)));
    J::O(o)
}

fn skill(dir: PathBuf) -> (Part, PathBuf, Piece) {
    (Part::Skill, dir.join(SERVER).join("SKILL.md"), Piece::Own { contents: SKILL.replace("\r\n", "\n") })
}

/// Brings the Tokenrunway skill installed by an earlier version up to date with this one. Only
/// an existing SKILL.md that is ours (name: tokenrunway) and differs is rewritten; nothing is
/// created, so a skill the user disconnected stays gone. Returns what changed.
pub fn refresh_skills(hs: &[Harness]) -> Vec<PathBuf> {
    let mut done = vec![];
    for (_, f, piece) in hs.iter().flat_map(|h| h.pieces.iter().filter(|p| p.0 == Part::Skill)) {
        let Piece::Own { contents } = piece else { continue };
        let Ok(cur) = std::fs::read_to_string(f) else { continue };
        if cur.replace("\r\n", "\n").starts_with("---\nname: tokenrunway\n")
            && cur != *contents
            && !done.contains(f)
            && std::fs::write(f, contents).is_ok()
        {
            done.push(f.clone());
        }
    }
    done
}

/// Every harness, with its files and edits for this computer.
pub fn all(env: &Env, l: &Launch) -> Vec<Harness> {
    let h = &env.home;
    let claude_json = match &env.claude_config_dir {
        Some(d) => d.join(".claude.json"),
        None => h.join(".claude.json"),
    };
    let oc_dir = env.dot_config().join("opencode");
    let oc_file = if oc_dir.join("opencode.jsonc").exists() && !oc_dir.join("opencode.json").exists() {
        oc_dir.join("opencode.jsonc")
    } else {
        oc_dir.join("opencode.json")
    };
    let codex = env.codex_dir();
    let gemini = h.join(".gemini");
    let code_user = env.app_support().join("Code").join("User");
    let cursor = h.join(".cursor");
    let copilot = h.join(".copilot");
    let mcp = |at: &str, value: J| Piece::Member { at: path(&[at]), key: SERVER.into(), value };
    let long = MAX_WAIT_MINUTES;
    // A tool call may run this long where the entry can say so (a minute more than a wait).
    let timeout_s = (long as i64 + 1) * 60;
    vec![
        Harness {
            id: "claude-code",
            name: "Claude Code",
            detect: vec![claude_json.clone(), env.claude_dir()],
            mcp_file: claude_json.clone(),
            pieces: vec![
                (
                    Part::Mcp,
                    claude_json,
                    mcp("mcpServers", stdio_server(l, true, mcp_args(Some("anthropic"), DEFAULT_WAIT_MINUTES), vec![])),
                ),
                skill(env.claude_dir().join("skills")),
                (
                    Part::Enforce,
                    env.claude_dir().join("settings.json"),
                    Piece::Item { at: path(&["hooks", "PreToolUse"]), value: enforce_hook(l, env.os) },
                ),
            ],
            watches: "Claude",
            note: "Start a new Claude Code session to pick it up.",
        },
        Harness {
            id: "codex",
            name: "Codex CLI",
            detect: vec![codex.clone()],
            mcp_file: codex.join("config.toml"),
            pieces: vec![
                (
                    Part::Mcp,
                    codex.join("config.toml"),
                    Piece::TomlServer {
                        argv: std::iter::once(l.exe.clone()).chain(mcp_args(Some("openai"), long)).collect(),
                        tool_timeout_sec: timeout_s,
                    },
                ),
                skill(h.join(".agents").join("skills")),
            ],
            watches: "ChatGPT",
            note: "Start a new Codex session to pick it up.",
        },
        Harness {
            id: "gemini",
            name: "Gemini CLI",
            detect: vec![gemini.clone()],
            mcp_file: gemini.join("settings.json"),
            pieces: vec![
                (
                    Part::Mcp,
                    gemini.join("settings.json"),
                    mcp("mcpServers", stdio_server(l, false, mcp_args(Some("gemini"), long), vec![("timeout", J::N(timeout_s * 1000))])),
                ),
                skill(gemini.join("skills")),
            ],
            watches: "Gemini",
            note: "Restart Gemini CLI to pick it up.",
        },
        Harness {
            id: "cursor",
            name: "Cursor",
            detect: vec![cursor.clone()],
            mcp_file: cursor.join("mcp.json"),
            pieces: vec![
                (
                    Part::Mcp,
                    cursor.join("mcp.json"),
                    mcp("mcpServers", stdio_server(l, true, mcp_args(Some("cursor"), DEFAULT_WAIT_MINUTES), vec![])),
                ),
                skill(cursor.join("skills")),
            ],
            watches: "Cursor",
            note: "Cursor picks it up in a new chat; check Settings → MCP if it doesn't.",
        },
        Harness {
            id: "vscode",
            name: "VS Code",
            detect: vec![code_user.clone()],
            mcp_file: code_user.join("mcp.json"),
            pieces: vec![
                (
                    Part::Mcp,
                    code_user.join("mcp.json"),
                    mcp("servers", stdio_server(l, true, mcp_args(Some("copilot"), DEFAULT_WAIT_MINUTES), vec![])),
                ),
                skill(copilot.join("skills")),
            ],
            watches: "Copilot",
            note: "VS Code asks to start the server the first time.",
        },
        Harness {
            id: "opencode",
            name: "opencode",
            detect: vec![oc_dir.clone(), h.join(".opencode")],
            mcp_file: oc_file.clone(),
            pieces: vec![
                (
                    Part::Mcp,
                    oc_file,
                    mcp(
                        "mcp",
                        J::o(vec![
                            ("type", J::s("local")),
                            (
                                "command",
                                J::A(std::iter::once(l.exe.clone()).chain(mcp_args(None, DEFAULT_WAIT_MINUTES)).map(J::S).collect()),
                            ),
                            ("enabled", J::B(true)),
                        ]),
                    ),
                ),
                skill(oc_dir.join("skills")),
            ],
            watches: "any plan",
            note: "Restart opencode to pick it up.",
        },
    ]
}

// ---------------------------------------------------------------- planning

/// What this app created in a file, so disconnecting can take exactly that out again.
#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct FileState {
    #[serde(default)]
    pub created_file: bool,
    #[serde(default)]
    pub containers: Vec<Vec<String>>,
}

pub type State = BTreeMap<String, FileState>;

/// One file's change: its text before and after (None: no file).
#[derive(Clone, Debug, PartialEq)]
pub struct Change {
    pub path: PathBuf,
    pub before: Option<String>,
    pub after: Option<String>,
    pub state: FileState,
    /// One of our own files (the skill): no backup needed
    pub own: bool,
}

pub fn read(p: &Path) -> Option<String> {
    std::fs::read_to_string(p).ok()
}

fn toml_doc(text: &str, file: &Path) -> Result<toml_edit::DocumentMut, String> {
    text.parse::<toml_edit::DocumentMut>()
        .map_err(|e| format!("{} isn't valid TOML ({}); fix it, or add Tokenrunway by hand", file.display(), e.message()))
}

fn apply_toml(text: &str, file: &Path, piece: &Piece, want: bool, st: &mut FileState) -> Result<String, String> {
    let mut doc = toml_doc(text, file)?;
    let Piece::TomlServer { argv, tool_timeout_sec } = piece else { unreachable!() };
    let mut t = toml_edit::Table::new();
    t.insert("command", toml_edit::value(argv[0].as_str()));
    t.insert("args", toml_edit::value(argv[1..].iter().map(String::as_str).collect::<toml_edit::Array>()));
    t.insert("tool_timeout_sec", toml_edit::value(*tool_timeout_sec));
    let same = |cur: &toml_edit::Item| cur.to_string().trim() == toml_edit::Item::Table(t.clone()).to_string().trim();
    if want {
        if doc.get("mcp_servers").is_none() {
            let mut servers = toml_edit::Table::new();
            servers.set_implicit(true);
            doc.insert("mcp_servers", toml_edit::Item::Table(servers));
            st.containers.push(vec!["mcp_servers".into()]);
        }
        let servers = doc["mcp_servers"].as_table_mut().ok_or("mcp_servers in config.toml isn't a table")?;
        if servers.get(SERVER).is_some_and(same) {
            return Ok(text.to_string());
        }
        servers.insert(SERVER, toml_edit::Item::Table(t));
    } else {
        let Some(servers) = doc.get_mut("mcp_servers").and_then(|s| s.as_table_mut()) else { return Ok(text.to_string()) };
        if servers.remove(SERVER).is_none() {
            return Ok(text.to_string());
        }
        if servers.is_empty() && st.containers.contains(&vec!["mcp_servers".to_string()]) {
            doc.remove("mcp_servers");
        }
    }
    Ok(doc.to_string())
}

/// The changes that give `h` the parts `w` wants. Files that wouldn't change are left out.
pub fn plan(h: &Harness, w: Want, state: &State) -> Result<Vec<Change>, String> {
    let mut out = vec![];
    for file in h.files() {
        let key = file.to_string_lossy().to_string();
        let before = read(&file);
        let mut st = state.get(&key).cloned().unwrap_or_default();
        let pieces: Vec<(bool, &Piece)> = h.pieces.iter().filter(|p| p.1 == file).filter_map(|p| Some((w.of(p.0)?, &p.2))).collect();
        if pieces.is_empty() {
            continue;
        }
        let want = pieces.iter().any(|p| p.0);
        if let Some((_, Piece::Own { contents })) = pieces.first() {
            let after = want.then(|| contents.clone());
            if after != before && !(after.is_none() && before.is_none()) {
                out.push(Change { path: file.clone(), before, after, state: FileState::default(), own: true });
            }
            continue;
        }
        let mut text = before.clone().unwrap_or_default();
        let toml = file.extension().is_some_and(|e| e == "toml");
        for (want, piece) in pieces {
            let ctx = |e: String| format!("{}: {e}", file.display());
            text = match piece {
                Piece::TomlServer { .. } => apply_toml(&text, &file, piece, want, &mut st)?,
                Piece::Member { at, key, value } => {
                    if want {
                        let (t, created) = jsonc::set_member(&text, at, key, value).map_err(ctx)?;
                        st.containers.extend(created);
                        t
                    } else {
                        jsonc::remove_member(&text, at, key, &st.containers).map_err(ctx)?
                    }
                }
                Piece::Item { at, value } => {
                    if want {
                        let (t, created) = jsonc::add_item(&text, at, value, &is_ours).map_err(ctx)?;
                        st.containers.extend(created);
                        t
                    } else {
                        jsonc::remove_items(&text, at, &is_ours, &st.containers).map_err(ctx)?
                    }
                }
                Piece::Own { .. } => unreachable!(),
            };
        }
        let mut seen = vec![];
        st.containers.retain(|c| {
            if seen.contains(c) {
                false
            } else {
                seen.push(c.clone());
                true
            }
        });
        if before.is_none() {
            st.created_file = true;
        }
        // A file this app created goes again once nothing of the user's is in it.
        let gone = text.trim().is_empty() || (!toml && jsonc::is_empty_object(&text));
        let after = if !want && (before.is_none() || (st.created_file && gone)) { None } else { Some(text) };
        if after != before {
            if !toml {
                if let Some(a) = &after {
                    jsonc::parse(a)
                        .map_err(|e| format!("{}: the edit didn't come out as valid JSON ({e}); nothing was changed", file.display()))?;
                }
            }
            let state = if after.is_none() { FileState::default() } else { st };
            out.push(Change { path: file, before, after, state, own: false });
        }
    }
    Ok(out)
}

/// Whether the MCP entry is in place now.
pub fn connected(h: &Harness) -> bool {
    on(h, Part::Mcp)
}

/// Whether a part is in place now.
pub fn on(h: &Harness, part: Part) -> bool {
    h.pieces.iter().filter(|p| p.0 == part).any(|(_, file, piece)| {
        let Some(text) = read(file) else { return false };
        match piece {
            Piece::Member { at, key, .. } => jsonc::parse(&text)
                .ok()
                .map(|n| jsonc::value_of(&text, &n))
                .is_some_and(|v| at.iter().try_fold(&v, |v, k| v.get(k)).and_then(|o| o.get(key)).is_some()),
            Piece::TomlServer { .. } => {
                toml_doc(&text, file).ok().is_some_and(|d| d.get("mcp_servers").and_then(|s| s.get(SERVER)).is_some())
            }
            Piece::Item { at, .. } => jsonc::parse(&text)
                .ok()
                .map(|n| jsonc::value_of(&text, &n))
                .and_then(|v| at.iter().try_fold(&v, |v, k| v.get(k)).and_then(|a| a.as_array()).map(|a| a.iter().any(is_ours)))
                .unwrap_or(false),
            Piece::Own { .. } => text.replace("\r\n", "\n").starts_with("---\nname: tokenrunway\n"),
        }
    })
}

/// A unified-style diff of two texts, for the preview: lines with "+", "-" or " ", around each
/// change with a little context.
pub fn diff(before: &str, after: &str) -> Vec<String> {
    let a: Vec<&str> = before.lines().collect();
    let b: Vec<&str> = after.lines().collect();
    let pre = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
    let suf = a[pre..].iter().rev().zip(b[pre..].iter().rev()).take_while(|(x, y)| x == y).count();
    let (am, bm) = (&a[pre..a.len() - suf], &b[pre..b.len() - suf]);
    let mut ops: Vec<(char, &str)> = vec![];
    if am.len() * bm.len() <= 4_000_000 {
        let (n, m) = (am.len(), bm.len());
        let mut t = vec![vec![0u32; m + 1]; n + 1];
        for i in (0..n).rev() {
            for j in (0..m).rev() {
                t[i][j] = if am[i] == bm[j] { t[i + 1][j + 1] + 1 } else { t[i + 1][j].max(t[i][j + 1]) };
            }
        }
        let (mut i, mut j) = (0, 0);
        while i < n || j < m {
            if i < n && j < m && am[i] == bm[j] {
                ops.push((' ', am[i]));
                i += 1;
                j += 1;
            } else if j < m && (i == n || t[i][j + 1] >= t[i + 1][j]) {
                ops.push(('+', bm[j]));
                j += 1;
            } else {
                ops.push(('-', am[i]));
                i += 1;
            }
        }
    } else {
        ops.extend(am.iter().map(|l| ('-', *l)));
        ops.extend(bm.iter().map(|l| ('+', *l)));
    }
    let all: Vec<(char, &str)> =
        a[..pre].iter().map(|l| (' ', *l)).chain(ops).chain(a[a.len() - suf..].iter().map(|l| (' ', *l))).collect();
    const CTX: usize = 3;
    let near = |i: usize| all[i.saturating_sub(CTX)..(i + CTX + 1).min(all.len())].iter().any(|o| o.0 != ' ');
    let mut out = vec![];
    let mut gap = false;
    for (i, (c, l)) in all.iter().enumerate() {
        if near(i) {
            if gap && !out.is_empty() {
                out.push("…".to_string());
            }
            gap = false;
            out.push(format!("{c} {l}"));
        } else {
            gap = true;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    struct Tmp(PathBuf);
    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn tmp(name: &str) -> (Tmp, Env) {
        let d = std::env::temp_dir().join(format!("tr-agents-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let env = Env { os: Os::Mac, home: d.clone(), appdata: None, xdg_config: None, codex_home: None, claude_config_dir: None };
        (Tmp(d), env)
    }

    fn launch() -> Launch {
        Launch { exe: "/Applications/Tokenrunway.app/Contents/MacOS/tokenrunway".into() }
    }

    fn write(c: &[Change], st: &mut State) {
        for ch in c {
            match &ch.after {
                Some(t) => {
                    std::fs::create_dir_all(ch.path.parent().unwrap()).unwrap();
                    std::fs::write(&ch.path, t).unwrap();
                }
                None => {
                    let _ = std::fs::remove_file(&ch.path);
                }
            }
            st.insert(ch.path.to_string_lossy().to_string(), ch.state.clone());
        }
    }

    /// Connect, connect again (nothing changes), disconnect: every file is as it was, and files
    /// that didn't exist are gone again. Returns the connected files.
    fn cycle(env: &Env, id: &str, fixtures: &[(&str, &str)]) -> Vec<(PathBuf, String)> {
        for (rel, text) in fixtures {
            let p = env.home.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, text).unwrap();
        }
        let hs = all(env, &launch());
        let h = hs.iter().find(|h| h.id == id).unwrap();
        let mut st = State::new();
        let c = plan(h, Want::all(true), &st).unwrap();
        assert!(!c.is_empty());
        write(&c, &mut st);
        let on: Vec<(PathBuf, String)> = c.iter().filter_map(|ch| ch.after.clone().map(|a| (ch.path.clone(), a))).collect();
        assert!(connected(h), "{id} connected");
        assert!(plan(h, Want::all(true), &st).unwrap().is_empty(), "{id}: connecting twice changes nothing");
        let c = plan(h, Want::all(false), &st).unwrap();
        write(&c, &mut st);
        assert!(!connected(h));
        for (rel, text) in fixtures {
            assert_eq!(std::fs::read_to_string(env.home.join(rel)).unwrap(), *text, "{id}: {rel} restored");
        }
        for f in h.files() {
            if !fixtures.iter().any(|(rel, _)| env.home.join(rel) == f) {
                assert!(!f.exists(), "{id}: {} removed", f.display());
            }
        }
        on
    }

    #[test]
    fn claude_code() {
        let (_t, env) = tmp("claude");
        let cj = "{\n  \"numStartups\": 12,\n  \"mcpServers\": {\n    \"github\": {\n      \"type\": \"http\",\n      \"url\": \"https://example.com/mcp\"\n    }\n  },\n  \"projects\": {}\n}\n";
        let on = cycle(&env, "claude-code", &[(".claude.json", cj)]);
        let get = |name: &str| on.iter().find(|(p, _)| p.ends_with(name)).unwrap().1.clone();
        let v: Value = serde_json::from_str(&get(".claude.json")).unwrap();
        assert_eq!(
            v["mcpServers"]["tokenrunway"],
            serde_json::json!({"type": "stdio", "command": launch().exe, "args": ["--mcp", "--provider", "anthropic", "--wait-minutes", "9"]})
        );
        assert_eq!(v["mcpServers"]["github"]["type"], "http");
        assert!(get("SKILL.md").starts_with("---\nname: tokenrunway\n"));
    }

    #[test]
    fn each_part_is_its_own_choice() {
        let (_t, env) = tmp("parts");
        let mine = "{\n  \"model\": \"opus\",\n  \"hooks\": {\n    \"PreToolUse\": [\n      { \"matcher\": \"Bash\", \"hooks\": [{ \"type\": \"command\", \"command\": \"check.sh\" }] }\n    ]\n  }\n}\n";
        std::fs::create_dir_all(env.home.join(".claude")).unwrap();
        let settings = env.home.join(".claude/settings.json");
        std::fs::write(&settings, mine).unwrap();
        let hs = all(&env, &launch());
        let h = &hs[0];
        let mut st = State::new();
        let mut switch = |part, to| write(&plan(h, Want::switch(part, to), &st.clone()).unwrap(), &mut st);
        let parts = || (on(h, Part::Mcp), on(h, Part::Skill), on(h, Part::Enforce));
        switch(Part::Mcp, true);
        assert_eq!(parts(), (true, false, false), "connecting adds only the server");
        switch(Part::Skill, true);
        switch(Part::Enforce, true);
        assert_eq!(parts(), (true, true, true));
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&settings).unwrap()).unwrap();
        let pre = v["hooks"]["PreToolUse"].as_array().unwrap();
        assert_eq!((pre.len(), &pre[0]["matcher"]), (2, &serde_json::json!("Bash")));
        assert_eq!(pre[1]["hooks"][0]["command"], format!("'{}' hook --provider anthropic", launch().exe));
        switch(Part::Skill, false);
        assert_eq!(parts(), (true, false, true));
        switch(Part::Mcp, false);
        assert_eq!(parts(), (false, false, false), "disconnecting takes the hook out too");
        assert_eq!(std::fs::read_to_string(&settings).unwrap(), mine);
        // Windows: no shell in between.
        assert!(is_ours(&enforce_hook(&Launch { exe: r"C:\Apps\Tokenrunway\tokenrunway.exe".into() }, Os::Windows).to_value()));
    }

    #[test]
    fn fresh_files_come_and_go() {
        let (_t, env) = tmp("fresh");
        std::fs::create_dir_all(env.home.join(".gemini")).unwrap();
        std::fs::create_dir_all(env.home.join(".cursor")).unwrap();
        for id in ["claude-code", "gemini", "cursor", "vscode", "opencode"] {
            cycle(&env, id, &[]);
        }
        let on = cycle(&env, "gemini", &[(".gemini/settings.json", "{\n  // mine\n  \"theme\": \"x\"\n}\n")]);
        let g = &on.iter().find(|(p, _)| p.ends_with("settings.json")).unwrap().1;
        assert!(g.contains("\"timeout\": 3360000") && g.contains("// mine"), "{g}");
    }

    #[test]
    fn codex_toml() {
        let (_t, env) = tmp("codex");
        let cfg = "model = \"gpt-6.2-sol\"\n\n[mcp_servers.other]\ncommand = \"x\"\n";
        let on = cycle(&env, "codex", &[(".codex/config.toml", cfg)]);
        let t = &on.iter().find(|(p, _)| p.ends_with("config.toml")).unwrap().1;
        assert!(
            t.contains("[mcp_servers.tokenrunway]") && t.contains("tool_timeout_sec = 3360") && t.contains("\"--provider\", \"openai\""),
            "{t}"
        );
        assert!(t.starts_with(cfg), "the rest stays as it was: {t}");
        let (_t2, env) = tmp("codex-fresh");
        std::fs::create_dir_all(env.home.join(".codex")).unwrap();
        cycle(&env, "codex", &[]);
    }

    #[test]
    fn broken_files_are_left_alone() {
        let (_t, env) = tmp("broken");
        std::fs::write(env.home.join(".claude.json"), "{ not json").unwrap();
        let hs = all(&env, &launch());
        assert!(plan(hs.iter().find(|h| h.id == "claude-code").unwrap(), Want::all(true), &State::new()).is_err());
    }

    #[test]
    fn skills_refreshed() {
        let (_t, env) = tmp("skills");
        let f = env.home.join(".claude/skills/tokenrunway/SKILL.md");
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(&f, "---\nname: tokenrunway\nold").unwrap();
        let hs = all(&env, &launch());
        assert_eq!(refresh_skills(&hs), vec![f.clone()]);
        // Git may check SKILL.md out with CRLF on Windows; it's always written with LF.
        assert_eq!(std::fs::read_to_string(&f).unwrap(), SKILL.replace("\r\n", "\n"));
        assert!(!env.home.join(".cursor/skills/tokenrunway/SKILL.md").exists(), "nothing new is created");
    }

    #[test]
    fn diffs() {
        assert_eq!(diff("a\nb\n", "a\nc\n"), vec!["  a", "+ c", "- b"]);
    }
}
