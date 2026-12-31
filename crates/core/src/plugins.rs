//! Plugins: external programs that drive custom bar islands and popup panels via JSON.
use crate::i18n::tr;
use serde::{Deserialize, Serialize};
use std::sync::Mutex;

/// Interned plugin folder names so `Id` stays `Copy` and as compact as a `u16`.
static NAMES: Mutex<Vec<&'static str>> = Mutex::new(vec![]);
/// Serialized prefix in `config.toml`: `plugin:<folder>`.
const PREFIX: &str = "plugin:";
const MAX_ACTIONS: usize = 4;
const MAX_ROWS: usize = 50;
/// Maximum chart samples kept per row.
const MAX_POINTS: usize = 120;

/// A plugin identified by its folder name under `%LOCALAPPDATA%\Smooth\plugins\`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Id(u16);

impl Id {
    /// Only ASCII letters, digits, `-` and `_`: the name maps directly to a folder name.
    pub fn new(folder: &str) -> Option<Id> {
        if !(1..=64).contains(&folder.len()) || !folder.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
            return None;
        }
        // Windows folder names are case-insensitive.
        let name = folder.to_ascii_lowercase();
        let mut all = NAMES.lock().unwrap();
        let n = all.iter().position(|x| **x == name).unwrap_or_else(|| {
            all.push(name.leak());
            all.len() - 1
        });
        Some(Id(n.try_into().ok()?))
    }
    pub fn name(self) -> &'static str {
        NAMES.lock().unwrap()[self.0 as usize]
    }
    pub fn number(self) -> usize {
        self.0 as usize
    }
    pub fn at(number: usize) -> Option<Id> {
        (number < NAMES.lock().unwrap().len()).then_some(Id(number as u16))
    }
}

impl From<Id> for String {
    fn from(i: Id) -> String {
        format!("{PREFIX}{}", i.name())
    }
}

impl TryFrom<String> for Id {
    type Error = &'static str;
    fn try_from(s: String) -> Result<Id, Self::Error> {
        s.strip_prefix(PREFIX).and_then(Id::new).ok_or("not a plugin")
    }
}

/// Parsed `plugin.toml` manifest.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct Manifest {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub about: String,
    /// Program and arguments to execute.
    #[serde(default)]
    pub command: Vec<String>,
    /// Optional polling interval in seconds. `0` (default) runs `command` as a streaming process
    /// printing JSON lines; `> 0` runs `command` periodically and parses its stdout JSON.
    #[serde(default)]
    pub interval: u64,
    /// Optional built-in widget island this plugin can merge into (e.g. `"github"`).
    #[serde(default)]
    pub merges: Option<crate::config::Island>,
}

/// Parse and validate `plugin.toml`.
pub fn manifest(id: Id, text: &str) -> Result<Manifest, String> {
    let mut m: Manifest = toml::from_str(text).map_err(|e| format!("plugin.toml: {}", e.message()))?;
    if m.command.first().is_none_or(|c| c.is_empty()) {
        return Err(tr("plugin.toml names no command").into());
    }
    if m.merges.is_some_and(|i| i.fixed() || matches!(i, crate::config::Island::Plugin(_) | crate::config::Island::Tray | crate::config::Island::ShowDesktop | crate::config::Island::Desktops)) {
        m.merges = None;
    }
    clean(&mut m.name, 40);
    clean(&mut m.about, 120);
    if m.name.trim().is_empty() {
        m.name = id.name().into();
    }
    Ok(m)
}

/// What a plugin currently displays on the bar and in its popup panel.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct Face {
    /// An emoji, short symbol, or a single Segoe Fluent Icons glyph (`\u{E000}`..=`\u{F8FF}`).
    pub icon: String,
    pub text: String,
    /// Optional hover tooltip shown on the bar island.
    pub tooltip: String,
    /// Optional amber attention dot on the bar island (e.g. unread items).
    pub badge: bool,
    /// Optional quick-action buttons pinned at the top of the popup panel.
    pub actions: Vec<Action>,
    #[serde(rename = "panel")]
    pub rows: Vec<Row>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct Action {
    /// Optional single Segoe Fluent Icons glyph (`\u{E000}`..=`\u{F8FF}`).
    pub icon: String,
    pub label: String,
    /// `http://` or `https://` URL opened on click.
    pub url: String,
    /// Action identifier sent back to the plugin on click.
    pub id: String,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct Row {
    pub title: String,
    pub sub: String,
    /// `http://` or `https://` URL opened on click.
    pub url: String,
    /// Action identifier sent back to the plugin on click.
    pub id: String,
    /// Values in `0.0..=1.0`: 1 value draws a progress bar, 2+ values draw a sparkline.
    pub chart: Vec<f32>,
}

/// Parse one JSON line from a plugin into a sanitized `Face`.
pub fn face(line: &str) -> Option<Face> {
    let mut f: Face = serde_json::from_str(line.trim_start_matches('\u{feff}')).ok()?;
    clean(&mut f.icon, 4);
    clean(&mut f.text, 40);
    clean(&mut f.tooltip, 160);
    f.actions.truncate(MAX_ACTIONS);
    for a in &mut f.actions {
        clean(&mut a.icon, 4);
        clean(&mut a.label, 24);
        clean(&mut a.id, 64);
        if !safe_url(&a.url) {
            a.url.clear();
        }
    }
    f.actions.retain(|a| (!a.label.is_empty() || !a.icon.is_empty()) && (!a.url.is_empty() || !a.id.is_empty()));
    f.rows.truncate(MAX_ROWS);
    for r in &mut f.rows {
        clean(&mut r.title, 80);
        clean(&mut r.sub, 120);
        clean(&mut r.id, 64);
        if !safe_url(&r.url) {
            r.url.clear();
        }
        if r.chart.len() > MAX_POINTS {
            r.chart.drain(..r.chart.len() - MAX_POINTS);
        }
        for v in &mut r.chart {
            *v = if v.is_finite() { v.clamp(0.0, 1.0) } else { 0.0 };
        }
    }
    Some(f)
}

/// Encode a row click event as one JSON line for plugin stdin.
pub fn click(id: &str) -> String {
    format!("{{\"click\":{}}}\n", serde_json::to_string(id).unwrap_or_else(|_| "\"\"".into()))
}

fn clean(s: &mut String, limit: usize) {
    let out: String = s.chars().map(|c| if c.is_control() { ' ' } else { c }).take(limit).collect();
    *s = out.trim().to_string();
}

fn safe_url(u: &str) -> bool {
    (u.starts_with("https://") || u.starts_with("http://")) && !u.chars().any(|c| c.is_whitespace() || c.is_control())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_interned_and_validated() {
        assert_eq!(Id::new(""), None);
        assert_eq!(Id::new("../bad"), None);
        assert_eq!(Id::new("a b"), None);
        assert_eq!(Id::new(&"a".repeat(65)), None);
        let a = Id::new("GitHub-Notif_1").unwrap();
        let b = Id::new("github-notif_1").unwrap();
        assert_eq!(a, b);
        assert_eq!(a.name(), "github-notif_1");
        assert_eq!(Id::at(a.number()), Some(a));
        assert_eq!(String::from(a), "plugin:github-notif_1");
        assert_eq!(Id::try_from("plugin:github-notif_1".to_string()), Ok(a));
        assert!(Id::try_from("other:foo".to_string()).is_err());
    }

    #[test]
    fn manifests_require_a_command() {
        let id = Id::new("builds").unwrap();
        let m = manifest(id, "command = [\"python\", \"main.py\"]").unwrap();
        assert_eq!((m.name.as_str(), m.command.len(), m.interval), ("builds", 2, 0));
        let m2 = manifest(id, "name = \"CI\"\nabout = \"Watch builds\"\ninterval = 30\ncommand = [\"x\"]").unwrap();
        assert_eq!((m2.name.as_str(), m2.about.as_str(), m2.interval), ("CI", "Watch builds", 30));
        for bad in ["", "name = \"x\"", "command = []", "command = [\"\"]", "command = \"x\"", "not toml ["] {
            assert!(manifest(id, bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn parses_face_and_sanitizes_urls_and_charts() {
        let line = "\u{feff}{\"icon\":\"🔔\",\"text\":\"3\\nunread\",\"badge\":true,\"tooltip\":\"GitHub\",\"actions\":[{\"icon\":\"\\uE73E\",\"label\":\"Read all\",\"id\":\"read\"},{\"label\":\"Bad\",\"url\":\"javascript:1\"}],\"panel\":[{\"title\":\"PR #1\",\"sub\":\"open\",\"url\":\"https://github.com/a/b\"},{\"title\":\"Refresh\",\"id\":\"refresh\",\"chart\":[-1.0,0.5,2.0]}]}";
        let f = face(line).unwrap();
        assert_eq!((f.icon.as_str(), f.text.as_str(), f.badge, f.tooltip.as_str()), ("🔔", "3 unread", true, "GitHub"));
        assert_eq!(f.actions.len(), 1);
        assert_eq!((f.actions[0].label.as_str(), f.actions[0].id.as_str()), ("Read all", "read"));
        assert_eq!(f.rows.len(), 2);
        assert_eq!(f.rows[0].url, "https://github.com/a/b");
        assert_eq!(f.rows[1].id, "refresh");
        assert_eq!(f.rows[1].chart, vec![0.0, 0.5, 1.0]);
        assert_eq!(face("not json"), None);
        assert_eq!(face("{\"text\": 3}"), None);
        for bad in ["C:\\\\Windows\\\\System32\\\\calc.exe", "file:///c:/x.exe", "ms-settings:", "javascript:1", "https://a b"] {
            assert_eq!(face(&format!("{{\"panel\":[{{\"url\":\"{bad}\"}}]}}")).unwrap().rows[0].url, "", "{bad}");
        }
    }

    #[test]
    fn click_is_one_json_line() {
        assert_eq!(click("a\"\nb"), "{\"click\":\"a\\\"\\nb\"}\n");
    }
}
