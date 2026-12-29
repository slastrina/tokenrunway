//! Settings → Agents: connects AI agent apps (Claude Code, Codex, …) to `tokenrunway --mcp`, so
//! they check the allowance and pause until the reset at the user's pause point (agent.rs in
//! the core crate). Every change is previewed first and needs Confirm; a backup of each edited
//! file is kept next to it. The config edits themselves are in `harness` (with `jsonc`).

pub mod harness;
// Shared with Rattleboard as is.
#[allow(dead_code)]
pub mod jsonc;

use crate::state::AppState;
use harness::{Change, Env, Launch, Part, State, Want};
use serde::Serialize;
use std::path::PathBuf;
use tauri::{AppHandle, Manager};

fn launch() -> Launch {
    let exe = std::env::current_exe().ok().and_then(|p| p.canonicalize().ok().or(Some(p))).unwrap_or_default();
    let mut exe = exe.to_string_lossy().to_string();
    // canonicalize() on Windows gives a \\?\ path, which some apps can't start.
    if let Some(s) = exe.strip_prefix(r"\\?\") {
        exe = s.to_string();
    }
    Launch { exe }
}

/// At launch: skills installed by an earlier version get this version's text. Release builds
/// only, so a debug build never touches the user's agent apps.
pub fn refresh_skills() {
    if cfg!(debug_assertions) {
        return;
    }
    for f in harness::refresh_skills(&harness::all(&Env::system(), &launch())) {
        crate::debug(&format!("updated the agent skill at {}", f.display()));
    }
}

fn state_path(app: &AppHandle) -> PathBuf {
    app.state::<AppState>().data_dir.join("agents.json")
}

fn load_state(app: &AppHandle) -> State {
    std::fs::read_to_string(state_path(app)).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
}

fn save_state(app: &AppHandle, st: &State) {
    if let Ok(s) = serde_json::to_string_pretty(st) {
        let _ = tokenrunway_core::allowance::accounts::write_atomic(&state_path(app), &s);
    }
}

/// Where this copy is started from, if that's somewhere it won't stay.
fn exe_warning(exe: &str) -> Option<&'static str> {
    if exe.contains("/AppTranslocation/") || exe.starts_with("/Volumes/") {
        Some("Tokenrunway is running from the disk image or Downloads. Move it to Applications and open it from there first, so agent apps can find it later.")
    } else {
        None
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HarnessView {
    id: &'static str,
    name: &'static str,
    installed: bool,
    connected: bool,
    /// It has skills, and ours is installed
    skill: bool,
    skill_on: bool,
    /// It can be held to the pause point (Claude Code's hook), and is
    enforce: bool,
    enforce_on: bool,
    watches: &'static str,
    config: String,
    note: &'static str,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentsView {
    harnesses: Vec<HarnessView>,
    exe: String,
    warning: Option<&'static str>,
}

#[tauri::command]
pub fn agents_list() -> AgentsView {
    let l = launch();
    let harnesses = harness::all(&Env::system(), &l)
        .iter()
        .map(|h| HarnessView {
            id: h.id,
            name: h.name,
            installed: h.installed(),
            connected: harness::connected(h),
            skill: h.has(Part::Skill),
            skill_on: harness::on(h, Part::Skill),
            enforce: h.has(Part::Enforce),
            enforce_on: harness::on(h, Part::Enforce),
            watches: h.watches,
            config: h.mcp_file.to_string_lossy().to_string(),
            note: h.note,
        })
        .collect();
    AgentsView { harnesses, warning: exe_warning(&l.exe), exe: l.exe }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FilePreview {
    path: String,
    /// "create" | "edit" | "delete"
    action: &'static str,
    diff: Vec<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Preview {
    files: Vec<FilePreview>,
    /// Ties Confirm to exactly these files' contents
    token: String,
}

fn fingerprint(changes: &[Change]) -> String {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    for c in changes {
        (&c.path, &c.before, &c.after).hash(&mut h);
    }
    format!("{:016x}", h.finish())
}

fn plan_for(app: &AppHandle, id: &str, part: Part, on: bool) -> Result<Vec<Change>, String> {
    let hs = harness::all(&Env::system(), &launch());
    let h = hs.iter().find(|h| h.id == id).ok_or("Unknown agent app")?;
    harness::plan(h, Want::switch(part, on), &load_state(app))
}

/// What a switch would change, file by file. `part`: "mcp" (connect or disconnect), "skill" or
/// "enforce".
#[tauri::command]
pub fn agents_preview(app: AppHandle, id: String, part: Part, on: bool) -> Result<Preview, String> {
    let changes = plan_for(&app, &id, part, on)?;
    let files = changes
        .iter()
        .map(|c| FilePreview {
            path: c.path.to_string_lossy().to_string(),
            action: match (&c.before, &c.after) {
                (None, _) => "create",
                (_, None) => "delete",
                _ => "edit",
            },
            diff: harness::diff(c.before.as_deref().unwrap_or(""), c.after.as_deref().unwrap_or("")),
        })
        .collect();
    Ok(Preview { token: fingerprint(&changes), files })
}

/// A copy of `path` next to it, named with the time, before it's changed.
fn backup(path: &std::path::Path) -> Result<(), String> {
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
    let name = format!("{}.tokenrunway-backup-{stamp}", path.file_name().unwrap_or_default().to_string_lossy());
    std::fs::copy(path, path.with_file_name(name)).map(|_| ()).map_err(|e| format!("Couldn't back up {}: {e}", path.display()))
}

/// Makes the changes the preview showed, after backing up each file it edits. If any file
/// changed since the preview, nothing is written and the preview has to be looked at again.
#[tauri::command]
pub fn agents_apply(app: AppHandle, id: String, part: Part, on: bool, token: String) -> Result<AgentsView, String> {
    let changes = plan_for(&app, &id, part, on)?;
    if fingerprint(&changes) != token {
        return Err("A file changed since the preview. Look it over again, then confirm.".into());
    }
    for c in changes.iter().filter(|c| c.before.is_some() && !c.own) {
        backup(&c.path)?;
    }
    let mut st = load_state(&app);
    for c in &changes {
        let key = c.path.to_string_lossy().to_string();
        match &c.after {
            Some(text) => {
                if let Some(d) = c.path.parent() {
                    std::fs::create_dir_all(d).map_err(|e| format!("{}: {e}", d.display()))?;
                }
                std::fs::write(&c.path, text).map_err(|e| format!("Couldn't write {}: {e}", c.path.display()))?;
            }
            None => {
                let _ = std::fs::remove_file(&c.path);
                // The skill's own folder goes with it.
                if let Some(d) = c.path.parent().filter(|d| d.file_name().is_some_and(|n| n == tokenrunway_core::agent::SERVER_NAME)) {
                    let _ = std::fs::remove_dir(d);
                }
            }
        }
        if c.state == harness::FileState::default() {
            st.remove(&key);
        } else {
            st.insert(key, c.state.clone());
        }
    }
    save_state(&app, &st);
    Ok(agents_list())
}
