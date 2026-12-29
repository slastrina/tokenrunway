//! iokig's other apps, on the last page of the welcome guide (SPEC.md §6.8): the list Pakyard
//! shows (`catalog/lists/iokig.json` in its repository). iokig.json here is a copy of it, shown at
//! once; the present one is fetched only when that page is opened.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;

const BUNDLED: &str = include_str!("iokig.json");
const LIST: &str = "https://raw.githubusercontent.com/slastrina/pakyard/main/catalog/lists/iokig.json";
/// The list is a few kB; anything much larger isn't it.
const MAX_BYTES: usize = 256 * 1024;

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct OtherApp {
    pub id: String,
    pub name: String,
    pub description: String,
    pub homepage: String,
}

#[derive(Deserialize)]
struct List {
    apps: Vec<Entry>,
}

#[derive(Deserialize)]
struct Entry {
    id: String,
    name: String,
    description: String,
    homepage: Option<String>,
    /// Left out means all of them
    platforms: Option<Vec<String>>,
    #[serde(default)]
    sources: HashMap<String, serde_json::Value>,
}

impl Entry {
    /// A desktop app for `os` ("macos", "windows", "linux"), which leaves out phone games and
    /// browser extensions.
    fn is_for(&self, os: &str) -> bool {
        let source = if os == "macos" { "brew" } else { "release" };
        self.id != "tokenrunway" && self.platforms.as_ref().is_none_or(|p| p.iter().any(|x| x == os)) && self.sources.contains_key(source)
    }
}

/// The others for this system, in the list's order. None when the text isn't such a list.
fn parse(raw: &str, os: &str) -> Option<Vec<OtherApp>> {
    let l: List = serde_json::from_str(raw).ok()?;
    let apps: Vec<_> = l
        .apps
        .into_iter()
        .filter(|a| a.is_for(os))
        // Only a web page: the list comes from the internet.
        .filter_map(|a| {
            let homepage = a.homepage.filter(|h| reqwest::Url::parse(h).is_ok_and(|u| u.scheme() == "https" && u.host_str().is_some()))?;
            Some(OtherApp { id: a.id, name: a.name, description: a.description, homepage })
        })
        .collect();
    (!apps.is_empty()).then_some(apps)
}

/// The list as it was when this version was made.
pub fn bundled() -> Vec<OtherApp> {
    parse(BUNDLED, std::env::consts::OS).unwrap_or_default()
}

/// The present list, or None when it can't be had.
pub async fn fetch(c: &reqwest::Client) -> Option<Vec<OtherApp>> {
    let res = c.get(LIST).send().await.ok()?.error_for_status().ok()?;
    let raw = res.bytes().await.ok()?;
    if raw.len() > MAX_BYTES {
        return None;
    }
    parse(std::str::from_utf8(&raw).ok()?, std::env::consts::OS)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(os: &str) -> Vec<String> {
        parse(BUNDLED, os).unwrap().into_iter().map(|a| a.id).collect()
    }

    #[test]
    fn only_desktop_apps_for_this_system() {
        assert_eq!(ids("macos"), ["pakyard", "rattleboard", "slotload", "undernotch", "third-eye", "caffeinate-menubar"]);
        assert_eq!(ids("windows"), ["pakyard", "rattleboard", "slotload"]);
        assert_eq!(ids("linux"), ids("windows"));
    }

    #[test]
    fn a_strange_list_is_refused() {
        assert_eq!(parse("<html>", "macos"), None);
        assert_eq!(parse(r#"{"apps":[]}"#, "macos"), None);
        // Only https pages can be opened from it.
        for page in ["file:///etc/passwd", "http://x.test", "javascript:alert(1)", ""] {
            let raw = format!(r#"{{"apps":[{{"id":"a","name":"A","description":"","homepage":"{page}","sources":{{"brew":"a"}}}}]}}"#);
            assert_eq!(parse(&raw, "macos"), None, "{page}");
        }
    }
}
