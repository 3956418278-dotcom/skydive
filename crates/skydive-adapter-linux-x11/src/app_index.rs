use skydive_core::{AppEntry, AppResolverPort};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// Linux `.desktop` application resolver (ported from Skyfall's `AppIndex.swift`).
/// Scans standard XDG application directories once lazily and resolves human names
/// and bilingual English/Chinese aliases to launchable commands.
pub struct LinuxAppIndex {
    entries: OnceLock<Vec<AppEntry>>,
}

impl Default for LinuxAppIndex {
    fn default() -> Self {
        Self::new()
    }
}

impl LinuxAppIndex {
    pub fn new() -> Self {
        Self {
            entries: OnceLock::new(),
        }
    }

    fn all(&self) -> &[AppEntry] {
        self.entries.get_or_init(scan_desktop_entries)
    }
}

impl AppResolverPort for LinuxAppIndex {
    fn resolve_app(&self, query: &str) -> Option<AppEntry> {
        let q = query.trim().to_ascii_lowercase();
        if q.is_empty() {
            return None;
        }
        let apps = self.all();

        // 1. Expand bilingual aliases to preferred search candidates.
        let candidates: Vec<&str> = match q.as_str() {
            "browser" | "web" | "chrome" | "浏览器" | "谷歌浏览器" => {
                vec!["google-chrome", "google chrome", "chromium", "firefox", "brave"]
            }
            "firefox" | "火狐" | "火狐浏览器" => vec!["firefox"],
            "calculator" | "calc" | "计算器" => {
                vec!["kcalc", "gnome-calculator", "qalculate", "galculator", "xcalc"]
            }
            "terminal" | "shell" | "终端" | "命令行" => vec![
                "terminator",
                "konsole",
                "gnome-terminal",
                "kitty",
                "alacritty",
                "wezterm",
                "xfce4-terminal",
            ],
            "files" | "file manager" | "finder" | "文件" | "文件管理器" => {
                vec!["dolphin", "nautilus", "thunar", "nemo", "pcmanfm"]
            }
            "settings" | "system settings" | "preferences" | "设置" | "系统设置" => {
                vec!["systemsettings", "system settings", "gnome-control-center"]
            }
            "editor" | "vscode" | "vs code" | "code" => {
                vec!["visual studio code", "code", "codium", "cursor", "kate"]
            }
            "mail" | "email" | "邮件" | "邮箱" => vec!["thunderbird", "kmail", "geary", "evolution"],
            "notes" | "notepad" | "记事本" | "笔记" => vec!["kwrite", "kate", "gedit", "obsidian"],
            "music" | "音乐" => vec!["spotify", "elisa", "rhythmbox", "vlc"],
            _ => vec![q.as_str()],
        };

        for cand in &candidates {
            if let Some(hit) = match_best(apps, cand) {
                return Some(hit.clone());
            }
        }
        None
    }

    fn list_apps(&self) -> Vec<AppEntry> {
        self.all().to_vec()
    }
}

fn match_best<'a>(apps: &'a [AppEntry], needle: &str) -> Option<&'a AppEntry> {
    let n = needle.to_ascii_lowercase();
    let mut best: Option<(i32, &'a AppEntry)> = None;
    for app in apps {
        let mut score = 0i32;
        let name_l = app.name.to_ascii_lowercase();
        let id_l = app.id.to_ascii_lowercase();
        let exec_base = Path::new(&app.exec)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(&app.exec)
            .to_ascii_lowercase();
        let wm_l = app
            .wm_class
            .as_deref()
            .unwrap_or("")
            .to_ascii_lowercase();
        let loc_l = app
            .localized_name
            .as_deref()
            .unwrap_or("")
            .to_ascii_lowercase();

        if name_l == n || loc_l == n || exec_base == n || wm_l == n || id_l == n {
            score = 100;
        } else if name_l.starts_with(&n) || loc_l.starts_with(&n) || exec_base.starts_with(&n) {
            score = 75;
        } else if name_l.contains(&n)
            || loc_l.contains(&n)
            || wm_l.contains(&n)
            || id_l.contains(&n)
        {
            score = 50;
        } else if app.keywords.iter().any(|k| k.to_ascii_lowercase() == n) {
            score = 35;
        }

        if score > 0 {
            if best.map_or(true, |(bs, _)| score > bs) {
                best = Some((score, app));
            }
        }
    }
    best.map(|(_, a)| a)
}

fn scan_desktop_entries() -> Vec<AppEntry> {
    let mut dirs = Vec::new();
    if let Some(xdg_data) = std::env::var_os("XDG_DATA_HOME") {
        if !xdg_data.is_empty() {
            dirs.push(PathBuf::from(xdg_data).join("applications"));
        }
    } else if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        dirs.push(home.join(".local/share/applications"));
    }
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        dirs.push(home.join(".local/share/flatpak/exports/share/applications"));
    }
    if let Ok(xdg_dirs) = std::env::var("XDG_DATA_DIRS") {
        for d in xdg_dirs.split(':').filter(|s| !s.is_empty()) {
            dirs.push(PathBuf::from(d).join("applications"));
        }
    }
    dirs.push(PathBuf::from("/usr/local/share/applications"));
    dirs.push(PathBuf::from("/usr/share/applications"));
    dirs.push(PathBuf::from("/var/lib/flatpak/exports/share/applications"));
    dirs.push(PathBuf::from("/var/lib/snapd/desktop/applications"));

    let mut seen_ids = HashSet::new();
    let mut out = Vec::new();
    for dir in dirs {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("desktop") {
                continue;
            }
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            if !seen_ids.insert(stem.to_string()) {
                continue;
            }
            if let Some(app) = parse_desktop_file(stem, &path) {
                out.push(app);
            }
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

fn parse_desktop_file(id: &str, path: &Path) -> Option<AppEntry> {
    let content = fs::read_to_string(path).ok()?;
    let mut in_desktop_entry = false;
    let mut app_type = String::new();
    let mut name = String::new();
    let mut localized_name: Option<String> = None;
    let mut exec_raw = String::new();
    let mut wm_class: Option<String> = None;
    let mut keywords: Vec<String> = Vec::new();
    let mut no_display = false;
    let mut hidden = false;

    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            in_desktop_entry = line == "[Desktop Entry]";
            continue;
        }
        if !in_desktop_entry {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let key = k.trim();
        let val = v.trim();
        match key {
            "Type" => app_type = val.to_string(),
            "Name" => name = val.to_string(),
            "Name[zh_CN]" | "Name[zh]" if localized_name.is_none() => {
                localized_name = Some(val.to_string());
            }
            "Exec" => exec_raw = val.to_string(),
            "StartupWMClass" => wm_class = Some(val.to_string()),
            "Keywords" | "GenericName" | "GenericName[zh_CN]" => {
                for kw in val.split(';').map(str::trim).filter(|s| !s.is_empty()) {
                    keywords.push(kw.to_string());
                }
            }
            "NoDisplay" => no_display = val.eq_ignore_ascii_case("true"),
            "Hidden" => hidden = val.eq_ignore_ascii_case("true"),
            _ => {}
        }
    }

    if app_type != "Application" || no_display || hidden || name.is_empty() || exec_raw.is_empty() {
        return None;
    }

    let (exec, args) = parse_exec_field(&exec_raw)?;
    Some(AppEntry {
        id: id.to_string(),
        name,
        localized_name,
        exec,
        args,
        wm_class,
        keywords,
    })
}

/// Tokenize a `.desktop` Exec= line, stripping Freedesktop field codes (`%u`, `%U`, `%f`, `%F`, etc.).
fn parse_exec_field(raw: &str) -> Option<(String, Vec<String>)> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut in_quotes: Option<char> = None;
    let mut escaped = false;

    for ch in raw.chars() {
        if escaped {
            cur.push(ch);
            escaped = false;
            continue;
        }
        if ch == '\\' && in_quotes != Some('\'') {
            escaped = true;
            continue;
        }
        if let Some(q) = in_quotes {
            if ch == q {
                in_quotes = None;
            } else {
                cur.push(ch);
            }
            continue;
        }
        if ch == '"' || ch == '\'' {
            in_quotes = Some(ch);
            continue;
        }
        if ch.is_whitespace() {
            if !cur.is_empty() {
                tokens.push(std::mem::take(&mut cur));
            }
        } else {
            cur.push(ch);
        }
    }
    if !cur.is_empty() {
        tokens.push(cur);
    }

    // Strip Freedesktop Exec field codes (`%u`, `%U`, `%f`, `%F`, `%i`, `%c`, `%k`, etc.)
    // both standalone and embedded (e.g. `--url=%u`), while unescaping `%%` -> `%`.
    let mut cleaned: Vec<String> = Vec::with_capacity(tokens.len());
    for tok in tokens {
        let mut out = String::with_capacity(tok.len());
        let mut chars = tok.chars().peekable();
        while let Some(ch) = chars.next() {
            if ch == '%' {
                match chars.peek().copied() {
                    Some('%') => {
                        chars.next();
                        out.push('%');
                    }
                    Some(c) if c.is_ascii_alphabetic() => {
                        chars.next();
                    }
                    _ => out.push('%'),
                }
            } else {
                out.push(ch);
            }
        }
        if !out.is_empty() && !out.ends_with('=') {
            cleaned.push(out);
        }
    }
    let mut iter = cleaned.into_iter();
    let cmd = iter.next()?;
    let args: Vec<String> = iter.collect();
    Some((cmd, args))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_exec_strips_field_codes_and_quotes() {
        let (cmd, args) =
            parse_exec_field(r#""/usr/bin/google-chrome-stable" --new-window %U"#).unwrap();
        assert_eq!(cmd, "/usr/bin/google-chrome-stable");
        assert_eq!(args, vec!["--new-window"]);
    }
}
