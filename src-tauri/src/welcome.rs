//! The welcome guide (SPEC.md §6.8): a window for a new user, with the choices worth making first
//! and iokig's other apps on its last page. It opens by itself until it's finished or closed, and
//! from Settings and the tray menu after that.

use crate::AppState;
use std::sync::Mutex;
use tauri::{AppHandle, Emitter, Manager, WebviewUrl, WebviewWindowBuilder};
use tokenrunway_core::more_apps::{self, OtherApp};

pub const LABEL: &str = "welcome";

/// The page a new window should start on ("apps" for the last one).
static PAGE: Mutex<Option<String>> = Mutex::new(None);
/// The fetched list, so the page is only asked for once.
static APPS: Mutex<Option<Vec<OtherApp>>> = Mutex::new(None);

/// At launch: only for someone new. Whoever updates with accounts set up isn't interrupted.
pub fn startup(app: &AppHandle) {
    let st = app.state::<AppState>();
    let seen = st.settings.lock().unwrap().welcomed;
    let new = st.accounts.lock().unwrap().list.is_empty();
    if !seen && new {
        open_welcome(app.clone(), None);
    }
}

#[tauri::command]
pub fn open_welcome(app: AppHandle, page: Option<String>) {
    if let Some(p) = app.get_webview_window("popover") {
        let _ = p.hide();
    }
    if let Some(w) = app.get_webview_window(LABEL) {
        let _ = app.emit_to(LABEL, "tr://welcome-page", page);
        let _ = w.show();
        let _ = w.unminimize();
        let _ = w.set_focus();
        return;
    }
    *PAGE.lock().unwrap() = page;
    let built = WebviewWindowBuilder::new(&app, LABEL, WebviewUrl::App("welcome.html".into()))
        .title("Welcome to Tokenrunway")
        .inner_size(560.0, 652.0)
        .resizable(false)
        .maximizable(false)
        .center()
        .focused(true)
        .build();
    if let Err(e) = built {
        crate::debug(&format!("welcome window: {e}"));
    }
}

#[tauri::command]
pub fn take_welcome_page() -> Option<String> {
    PAGE.lock().unwrap().take()
}

/// Closing it early counts as done; quitting the app with it open doesn't.
pub fn closed(app: &AppHandle) {
    let st = app.state::<AppState>();
    let first = !std::mem::replace(&mut st.settings.lock().unwrap().welcomed, true);
    if first {
        st.save_settings();
    }
}

#[tauri::command]
pub fn close_welcome(app: AppHandle) {
    if let Some(w) = app.get_webview_window(LABEL) {
        let _ = w.close();
    }
}

/// Add account, in the popover: providers the guide has no button for.
#[tauri::command]
pub fn open_add_account(app: AppHandle) {
    crate::open_view(&app, "add");
}

/// iokig's other apps for this system: the bundled list, or with `fresh` the present one.
#[tauri::command]
pub async fn more_apps(fresh: bool) -> Vec<OtherApp> {
    let known = || APPS.lock().unwrap().clone();
    if fresh && known().is_none() {
        if let Some(now) = more_apps::fetch(&tokenrunway_core::update::client()).await {
            *APPS.lock().unwrap() = Some(now);
        }
    }
    known().unwrap_or_else(more_apps::bundled)
}

/// Opens one of those apps' pages, by its id: the window can't name any other address.
#[tauri::command]
pub fn open_more_app(app: AppHandle, id: String) {
    use tauri_plugin_opener::OpenerExt;
    let apps = APPS.lock().unwrap().clone().unwrap_or_else(more_apps::bundled);
    if let Some(a) = apps.iter().find(|a| a.id == id) {
        let _ = app.opener().open_url(&a.homepage, None::<&str>);
    }
}
