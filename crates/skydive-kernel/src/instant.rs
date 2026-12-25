use serde::Deserialize;
use skydive_core::{
    ActionOp, ActionTarget, AppResolverPort, GuideSpecItem, IsolationHint, MouseButton, Rect,
    ScreenGeometry, UiNode, WindowInfo, WindowStateOp, BUILTIN_KEYMAP_TOML,
};
use std::collections::HashMap;

/// Per-application Linux shortcut map (ported from Skyfall `Keymap.swift`).
#[derive(Debug, Clone)]
pub struct LinuxKeymap {
    default_map: HashMap<String, String>,
    app_maps: Vec<(Vec<String>, HashMap<String, String>)>,
}

impl Default for LinuxKeymap {
    fn default() -> Self {
        Self::load_builtin()
    }
}

impl LinuxKeymap {
    pub fn load_builtin() -> Self {
        #[derive(Deserialize)]
        struct RawKeymap {
            #[serde(default)]
            default: HashMap<String, String>,
            #[serde(default)]
            apps: HashMap<String, toml::Table>,
        }
        let Ok(raw) = toml::from_str::<RawKeymap>(BUILTIN_KEYMAP_TOML) else {
            return Self {
                default_map: HashMap::new(),
                app_maps: Vec::new(),
            };
        };
        let mut app_maps = Vec::new();
        for (_group, table) in raw.apps {
            let classes: Vec<String> = table
                .get("classes")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(|s| s.to_ascii_lowercase()))
                        .collect()
                })
                .unwrap_or_default();
            let mut map = HashMap::new();
            for (k, v) in table {
                if k != "classes" {
                    if let Some(s) = v.as_str() {
                        map.insert(k, s.to_string());
                    }
                }
            }
            if !classes.is_empty() {
                app_maps.push((classes, map));
            }
        }
        Self {
            default_map: raw.default,
            app_maps,
        }
    }

    pub fn lookup(&self, app_class: Option<&str>, command: &str) -> Option<&str> {
        if let Some(cls) = app_class {
            let lower = cls.to_ascii_lowercase();
            for (classes, map) in &self.app_maps {
                if classes.iter().any(|c| lower.contains(c.as_str())) {
                    if let Some(combo) = map.get(command) {
                        return Some(combo.as_str());
                    }
                }
            }
        }
        self.default_map.get(command).map(|s| s.as_str())
    }
}

/// Result of Skyfall's sub-millisecond Instant Layer resolution.
#[derive(Debug, Clone)]
pub enum InstantResolution {
    Actions {
        stage: &'static str,
        summary: String,
        actions: Vec<ActionOp>,
    },
    WindowState {
        summary: String,
        window_id: u64,
        op: WindowOpKind,
    },
    Guidance {
        summary: String,
        items: Vec<GuideSpecItem>,
    },
    Unmatched {
        reason: String,
    },
}

#[derive(Debug, Clone)]
pub enum WindowOpKind {
    State(WindowStateOp),
    MoveResize(Rect),
    Close,
}

/// Strictly validate http/https URLs (Skyfall `validateHTTPURL` — rejects `file://`, `javascript:`, etc.).
pub fn validate_http_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_matches(|c| c == '"' || c == '\'' || c == '`' || c == '.');
    if trimmed.is_empty() || trimmed.chars().any(char::is_whitespace) {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        let host_part = trimmed.split("://").nth(1)?;
        if host_part.is_empty() || host_part.starts_with('/') {
            return None;
        }
        return Some(trimmed.to_string());
    }
    // Reject any other explicit scheme (file:, javascript:, data:, mailto:, etc.).
    if lower.contains("://") || lower.starts_with("javascript:") || lower.starts_with("file:") {
        return None;
    }
    // Domain shorthand like "github.com/rust-lang" -> "https://github.com/rust-lang"
    if trimmed.contains('.')
        && !trimmed.starts_with('.')
        && !trimmed.ends_with('.')
        && trimmed
            .split('/')
            .next()
            .map(|h| h.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == ':'))
            .unwrap_or(false)
    {
        return Some(format!("https://{trimmed}"));
    }
    None
}

/// Stage 1 of Skyfall's sub-millisecond Instant Layer: resolves commands that need ZERO
/// AT-SPI2 accessibility tree walk (typing, scrolling, per-app shortcuts, find, window tiling,
/// press key, open URL / focus running window / launch `.desktop` app). Typical latency < 0.01 ms.
pub fn resolve_instant_fast(
    task: &str,
    windows: &[WindowInfo],
    screen: &ScreenGeometry,
    keymap: &LinuxKeymap,
    app_resolver: Option<&dyn AppResolverPort>,
) -> InstantResolution {
    let prefix_stripped = strip_polite_prefix(task.trim());
    let prefix_lower = prefix_stripped.to_ascii_lowercase();
    let trimmed = strip_polite_edges(prefix_stripped);
    if trimmed.is_empty() {
        return InstantResolution::Unmatched {
            reason: "empty task".into(),
        };
    }
    let lower = trimmed.to_ascii_lowercase();
    let active_win = windows.iter().find(|w| w.focused && !w.minimized);
    let active_class = active_win.map(|w| w.app_class.as_str());

    // 0. Type text FIRST on prefix-only stripped text so trailing punctuation / "now" / "please"
    // inside the user's payload (e.g. "type What is Rust?", "Please type Hello!") is preserved verbatim!
    if let Some(text) = parse_type_text(&prefix_lower, prefix_stripped) {
        return InstantResolution::Actions {
            stage: "instant:grammar",
            summary: format!("Type \"{text}\""),
            actions: vec![ActionOp::TypeText {
                text,
                target: None,
                clear_first: false,
                prefer_semantic: false,
                input_mode: skydive_core::TypeInputMode::Auto,
            }],
        };
    }

    // 1. Scroll (English + Chinese)
    if let Some((dy, label)) = parse_scroll(&lower, trimmed) {
        return InstantResolution::Actions {
            stage: "instant:grammar",
            summary: label,
            actions: vec![ActionOp::Scroll {
                target: None,
                dx: 0,
                dy,
            }],
        };
    }

    // 2. Keymap shortcuts (tabs, navigation, zoom, edit, find)
    if let Some((cmd_name, summary)) = parse_keymap_phrase(&lower, trimmed) {
        if let Some(combo) = keymap.lookup(active_class, cmd_name) {
            return InstantResolution::Actions {
                stage: "instant:keymap",
                summary: format!("{summary} ({combo})"),
                actions: vec![ActionOp::Key {
                    combo: combo.to_string(),
                }],
            };
        }
    }

    // 3. Find with query ("find rust", "查找 设置")
    if let Some(query) = parse_find_query(&lower, trimmed) {
        if let Some(combo) = keymap.lookup(active_class, "find") {
            return InstantResolution::Actions {
                stage: "instant:keymap",
                summary: format!("Find \"{query}\""),
                actions: vec![
                    ActionOp::Key {
                        combo: combo.to_string(),
                    },
                    ActionOp::TypeText {
                        text: query,
                        target: None,
                        clear_first: true,
                        prefer_semantic: false,
                        input_mode: skydive_core::TypeInputMode::Auto,
                    },
                ],
            };
        }
    }

    // 4. Window tiling & state ("maximize", "left half", "窗口放左边", "最小化", "居中")
    if let Some(win) = active_win {
        if let Some((summary, op)) = parse_window_tiling(&lower, trimmed, screen) {
            return InstantResolution::WindowState {
                summary,
                window_id: win.id,
                op,
            };
        }
    }

    // 5. Press key ("press return", "press ctrl+t", "按 回车")
    if let Some(combo) = parse_press_key(&lower, trimmed) {
        return InstantResolution::Actions {
            stage: "instant:grammar",
            summary: format!("Press {combo}"),
            actions: vec![ActionOp::Key { combo }],
        };
    }

    // 6. Open URL or Open/Switch App ("open https://...", "open chrome", "打开 浏览器")
    if let Some(arg) = parse_open_arg(&lower, trimmed) {
        let arg_l = arg.to_ascii_lowercase();
        // Explicit http(s) URLs always open in browser immediately.
        if arg_l.starts_with("http://") || arg_l.starts_with("https://") {
            if let Some(url) = validate_http_url(&arg) {
                return InstantResolution::Actions {
                    stage: "instant:url",
                    summary: format!("Open URL {url}"),
                    actions: vec![ActionOp::OpenUrl { url, browser: None }],
                };
            }
        }
        // Check running windows first (instant focus without launching duplicate instance!).
        if let Some(win) = windows.iter().find(|w| {
            w.app_class.to_ascii_lowercase().contains(&arg_l)
                || w.title.to_ascii_lowercase().contains(&arg_l)
        }) {
            return InstantResolution::Actions {
                stage: "instant:window",
                summary: format!("Focus window \"{}\" ({})", win.title, win.app_class),
                actions: vec![ActionOp::FocusWindow {
                    window_id: Some(win.id),
                    title_contains: None,
                }],
            };
        }
        // Check Linux .desktop AppIndex BEFORE bare-domain URL fallback so desktop IDs like
        // `org.kde.dolphin` launch the app instead of opening `https://org.kde.dolphin`!
        if let Some(resolver) = app_resolver {
            if let Some(app) = resolver.resolve_app(&arg) {
                if let Some(wm) = app.wm_class.as_deref() {
                    let wm_l = wm.to_ascii_lowercase();
                    if let Some(win) = windows
                        .iter()
                        .find(|w| w.app_class.to_ascii_lowercase().contains(&wm_l))
                    {
                        return InstantResolution::Actions {
                            stage: "instant:window",
                            summary: format!("Focus {} ({})", app.name, win.title),
                            actions: vec![ActionOp::FocusWindow {
                                window_id: Some(win.id),
                                title_contains: None,
                            }],
                        };
                    }
                }
                return InstantResolution::Actions {
                    stage: "instant:app_index",
                    summary: format!("Launch {}", app.name),
                    actions: vec![ActionOp::LaunchApp {
                        command: app.exec,
                        args: app.args,
                        isolation_hint: IsolationHint::Auto,
                    }],
                };
            }
        }
        // Bare domain fallback (e.g. "open github.com/rust-lang").
        if let Some(url) = validate_http_url(&arg) {
            return InstantResolution::Actions {
                stage: "instant:url",
                summary: format!("Open URL {url}"),
                actions: vec![ActionOp::OpenUrl { url, browser: None }],
            };
        }
    }

    InstantResolution::Unmatched {
        reason: format!("no fast instant rule matched \"{trimmed}\""),
    }
}

/// Stage 2 of Skyfall's Instant Layer: resolves UI-dependent commands using the active window's
/// accessibility elements and closed menus (pointing, switches, exact clicks, closed menu commands).
pub fn resolve_instant_with_ui(
    task: &str,
    elements: &[UiNode],
    closed_menus: &[UiNode],
) -> InstantResolution {
    let prefix_stripped = strip_polite_prefix(task.trim());
    let trimmed = strip_polite_edges(prefix_stripped);
    if trimmed.is_empty() {
        return InstantResolution::Unmatched {
            reason: "empty task".into(),
        };
    }
    let lower = trimmed.to_ascii_lowercase();

    // 1. Guidance / Pointing ("where is X", "point at X", "X 在哪里", "指出 X")
    if let Some(target_name) = parse_point_query(&lower, trimmed) {
        if let Some(el) = find_unique_label_match(elements, &target_name) {
            return InstantResolution::Guidance {
                summary: format!("Point at \"{}\"", el.name),
                items: vec![
                    GuideSpecItem::Box {
                        element_id: Some(el.id.clone()),
                        rect: Some(el.bounds),
                        label: Some(el.name.clone()),
                        color: None,
                        pulse: true,
                    },
                    GuideSpecItem::Cursor {
                        point: Some(el.bounds.center()),
                        element_id: Some(el.id.clone()),
                        label: el.name.clone(),
                        style: skydive_core::CursorStyle::Tag,
                        color: None,
                        glide: true,
                    },
                ],
            };
        }
    }

    // 2. Switch state ("turn on dark mode", "turn off wifi", "开启 深色模式", "关闭 蓝牙")
    if let Some((name, on)) = parse_switch_request(&lower, trimmed) {
        if let Some(el) = find_switch_match(elements, &name) {
            return InstantResolution::Actions {
                stage: "instant:switch",
                summary: format!(
                    "Turn {} \"{}\"",
                    if on { "on" } else { "off" },
                    el.name
                ),
                actions: vec![ActionOp::SetSwitch {
                    target: ActionTarget::ElementId {
                        element_id: el.id.clone(),
                    },
                    on,
                }],
            };
        }
    }

    // 3. Exact on-screen element label match ("click Save", "点击 发送", "Archive")
    let click_phrase = strip_click_verb(trimmed);
    if !click_phrase.is_empty() {
        if let Some(el) = find_unique_label_match(elements, &click_phrase) {
            return InstantResolution::Actions {
                stage: "instant:rule_match",
                summary: format!("Click \"{}\"", el.name),
                actions: vec![ActionOp::Click {
                    target: ActionTarget::ElementId {
                        element_id: el.id.clone(),
                    },
                    button: MouseButton::Left,
                    prefer_semantic: true,
                }],
            };
        }

        // 4. Closed menu exact match (Skyfall `ClosedMenus.swift`: e.g. "export as PDF")
        if let Some(menu) = find_unique_menu_match(closed_menus, &click_phrase) {
            return InstantResolution::Actions {
                stage: "instant:closed_menu",
                summary: format!("Choose menu \"{}\"", menu.shown_name()),
                actions: vec![ActionOp::ChooseMenu {
                    command: menu.shown_name(),
                }],
            };
        }
    }

    InstantResolution::Unmatched {
        reason: format!("no instant rule matched \"{trimmed}\"; use skydive_observe + skydive_act"),
    }
}

/// Resolve a natural-language task (English or Chinese) purely locally in < 0.2 ms
/// without needing any LLM call (ported from Skyfall `Grammar.swift` + `Cascade.swift`).
#[allow(clippy::too_many_arguments)]
pub fn resolve_instant(
    task: &str,
    windows: &[WindowInfo],
    elements: &[UiNode],
    closed_menus: &[UiNode],
    screen: &ScreenGeometry,
    keymap: &LinuxKeymap,
    app_resolver: Option<&dyn AppResolverPort>,
) -> InstantResolution {
    let fast = resolve_instant_fast(task, windows, screen, keymap, app_resolver);
    if !matches!(fast, InstantResolution::Unmatched { .. }) {
        return fast;
    }
    resolve_instant_with_ui(task, elements, closed_menus)
}

fn strip_polite_prefix(s: &str) -> &str {
    let mut t = s.trim();
    loop {
        let mut changed = false;
        let tl = t.to_ascii_lowercase();
        for prefix in ["please ", "can you ", "could you "] {
            if tl.starts_with(prefix) {
                t = t[prefix.len()..].trim_start();
                changed = true;
                break;
            }
        }
        if !changed {
            for prefix in ["请", "帮我", "麻烦"] {
                if let Some(rest) = t.strip_prefix(prefix) {
                    t = rest.trim_start();
                    changed = true;
                    break;
                }
            }
        }
        if !changed {
            break;
        }
    }
    t
}

fn strip_polite_edges(s: &str) -> &str {
    let mut t = s.trim().trim_end_matches(['.', '!', '?', '。', '！', '？']).trim();
    loop {
        let mut changed = false;
        let tl = t.to_ascii_lowercase();
        for suffix in [" please", " now"] {
            if tl.ends_with(suffix) {
                t = t[..t.len() - suffix.len()].trim_end();
                changed = true;
                break;
            }
        }
        if !changed {
            for suffix in [" 一下", "一下"] {
                if let Some(rest) = t.strip_suffix(suffix) {
                    t = rest.trim_end();
                    changed = true;
                    break;
                }
            }
        }
        if !changed {
            break;
        }
    }
    t
}

fn parse_scroll(lower: &str, orig: &str) -> Option<(i32, String)> {
    let (dir, amount) = match lower {
        "scroll down" | "scroll" | "page down" => (-5, 1),
        "scroll down a bit" | "scroll down slightly" => (-3, 1),
        "scroll down a lot" | "scroll way down" => (-12, 1),
        "scroll up" | "page up" => (5, 1),
        "scroll up a bit" | "scroll up slightly" => (3, 1),
        "scroll up a lot" | "scroll way up" => (12, 1),
        _ => {
            if orig.contains("向下滚") || orig.contains("往下滚") || orig.contains("往下滑") || orig.contains("下翻") {
                if orig.contains("多") || orig.contains("大幅") {
                    (-12, 1)
                } else {
                    (-5, 1)
                }
            } else if orig.contains("向上滚") || orig.contains("往上滚") || orig.contains("往上滑") || orig.contains("上翻") {
                if orig.contains("多") || orig.contains("大幅") {
                    (12, 1)
                } else {
                    (5, 1)
                }
            } else {
                return None;
            }
        }
    };
    let dy = dir * amount;
    let label = if dy < 0 {
        "Scroll down".to_string()
    } else {
        "Scroll up".to_string()
    };
    Some((dy, label))
}

fn parse_keymap_phrase(lower: &str, orig: &str) -> Option<(&'static str, &'static str)> {
    match lower {
        "new tab" | "open new tab" | "open a new tab" => Some(("new_tab", "New tab")),
        "close tab" | "close this tab" | "close the tab" => Some(("close_tab", "Close tab")),
        "reopen tab" | "reopen closed tab" | "restore tab" => Some(("reopen_tab", "Reopen tab")),
        "next tab" | "switch to next tab" => Some(("next_tab", "Next tab")),
        "prev tab" | "previous tab" | "switch to previous tab" => {
            Some(("prev_tab", "Previous tab"))
        }
        "back" | "go back" | "previous page" => Some(("back", "Go back")),
        "forward" | "go forward" | "next page" => Some(("forward", "Go forward")),
        "reload" | "refresh" | "reload page" | "refresh page" => Some(("reload", "Reload")),
        "zoom in" | "bigger" | "make it bigger" => Some(("zoom_in", "Zoom in")),
        "zoom out" | "smaller" | "make it smaller" => Some(("zoom_out", "Zoom out")),
        "actual size" | "reset zoom" | "100%" => Some(("actual_size", "Actual size")),
        "undo" | "undo that" => Some(("undo", "Undo")),
        "redo" | "redo that" => Some(("redo", "Redo")),
        "copy" | "copy that" => Some(("copy", "Copy")),
        "paste" | "paste that" => Some(("paste", "Paste")),
        "cut" | "cut that" => Some(("cut", "Cut")),
        "select all" | "select everything" => Some(("select_all", "Select all")),
        "save" | "save file" | "save this" => Some(("save", "Save")),
        "print" | "print page" => Some(("print", "Print")),
        "find" => Some(("find", "Open find")),
        "new window" | "open new window" => Some(("new_window", "New window")),
        "address bar" | "focus address bar" => Some(("address_bar", "Focus address bar")),
        _ => match orig {
            "新建标签页" | "新标签页" | "打开新标签页" => Some(("new_tab", "New tab")),
            "关闭标签页" | "关掉标签页" => Some(("close_tab", "Close tab")),
            "恢复标签页" | "重新打开标签页" => Some(("reopen_tab", "Reopen tab")),
            "下一个标签页" | "切到下一个标签页" => Some(("next_tab", "Next tab")),
            "上一个标签页" | "切到上一个标签页" => Some(("prev_tab", "Previous tab")),
            "后退" | "返回上一页" => Some(("back", "Go back")),
            "前进" | "下一页" => Some(("forward", "Go forward")),
            "刷新" | "刷新页面" => Some(("reload", "Reload")),
            "放大" => Some(("zoom_in", "Zoom in")),
            "缩小" => Some(("zoom_out", "Zoom out")),
            "原始大小" | "重置缩放" => Some(("actual_size", "Actual size")),
            "撤销" => Some(("undo", "Undo")),
            "重做" => Some(("redo", "Redo")),
            "复制" => Some(("copy", "Copy")),
            "粘贴" => Some(("paste", "Paste")),
            "剪切" => Some(("cut", "Cut")),
            "全选" => Some(("select_all", "Select all")),
            "保存" => Some(("save", "Save")),
            "打印" => Some(("print", "Print")),
            "查找" | "搜索" => Some(("find", "Open find")),
            "新建窗口" => Some(("new_window", "New window")),
            _ => None,
        },
    }
}

fn parse_find_query(lower: &str, orig: &str) -> Option<String> {
    // Do not hijack multi-clause agent tasks like "find the Export button and click it" into Ctrl+F!
    let looks_like_compound_task = lower.contains(" and ")
        || lower.contains(" then ")
        || lower.contains(" button")
        || lower.contains(" click")
        || orig.contains("并点击")
        || orig.contains("然后");
    if looks_like_compound_task {
        return None;
    }
    if let Some(rest) = lower.strip_prefix("find ") {
        let off = orig.len().saturating_sub(rest.len());
        let q = orig[off..].trim();
        if !q.is_empty() && q.split_whitespace().count() <= 5 {
            return Some(q.to_string());
        }
    }
    for prefix in ["查找 ", "查找", "页面查找 ", "页面搜索 "] {
        if let Some(rest) = orig.strip_prefix(prefix) {
            let q = rest.trim();
            if !q.is_empty() && q.chars().count() <= 32 {
                return Some(q.to_string());
            }
        }
    }
    None
}

fn parse_window_tiling(
    lower: &str,
    orig: &str,
    screen: &ScreenGeometry,
) -> Option<(String, WindowOpKind)> {
    let w = screen.width;
    let h = screen.height;
    match lower {
        "maximize" | "maximize window" | "maximize this window" => {
            return Some(("Maximize window".into(), WindowOpKind::State(WindowStateOp::Maximize)));
        }
        "minimize" | "minimize window" | "minimize this window" => {
            return Some(("Minimize window".into(), WindowOpKind::State(WindowStateOp::Minimize)));
        }
        "restore" | "restore window" | "unmaximize" => {
            return Some(("Restore window".into(), WindowOpKind::State(WindowStateOp::Restore)));
        }
        "close window" | "close this window" => {
            return Some(("Close window".into(), WindowOpKind::Close));
        }
        "left half" | "snap left" | "tile left" | "put window left" | "put this window on the left"
        | "put this window on the left half" => {
            return Some((
                "Tile window left half".into(),
                WindowOpKind::MoveResize(Rect {
                    x: 0,
                    y: 0,
                    width: w / 2,
                    height: h,
                }),
            ));
        }
        "right half" | "snap right" | "tile right" | "put window right"
        | "put this window on the right" | "put this window on the right half" => {
            return Some((
                "Tile window right half".into(),
                WindowOpKind::MoveResize(Rect {
                    x: (w / 2) as i32,
                    y: 0,
                    width: w - (w / 2),
                    height: h,
                }),
            ));
        }
        "center window" | "center this window" => {
            let cw = (w * 3) / 4;
            let ch = (h * 3) / 4;
            return Some((
                "Center window".into(),
                WindowOpKind::MoveResize(Rect {
                    x: ((w - cw) / 2) as i32,
                    y: ((h - ch) / 2) as i32,
                    width: cw,
                    height: ch,
                }),
            ));
        }
        _ => {}
    }

    match orig {
        "最大化" | "最大化窗口" | "窗口最大化" => {
            Some(("Maximize window".into(), WindowOpKind::State(WindowStateOp::Maximize)))
        }
        "最小化" | "最小化窗口" | "窗口最小化" => {
            Some(("Minimize window".into(), WindowOpKind::State(WindowStateOp::Minimize)))
        }
        "还原窗口" | "恢复窗口" => {
            Some(("Restore window".into(), WindowOpKind::State(WindowStateOp::Restore)))
        }
        "关闭窗口" | "关闭当前窗口" => Some(("Close window".into(), WindowOpKind::Close)),
        "左半屏" | "窗口放左边" | "窗口靠左" => Some((
            "Tile window left half".into(),
            WindowOpKind::MoveResize(Rect {
                x: 0,
                y: 0,
                width: w / 2,
                height: h,
            }),
        )),
        "右半屏" | "窗口放右边" | "窗口靠右" => Some((
            "Tile window right half".into(),
            WindowOpKind::MoveResize(Rect {
                x: (w / 2) as i32,
                y: 0,
                width: w - (w / 2),
                height: h,
            }),
        )),
        "窗口居中" | "居中窗口" => {
            let cw = (w * 3) / 4;
            let ch = (h * 3) / 4;
            Some((
                "Center window".into(),
                WindowOpKind::MoveResize(Rect {
                    x: ((w - cw) / 2) as i32,
                    y: ((h - ch) / 2) as i32,
                    width: cw,
                    height: ch,
                }),
            ))
        }
        _ => None,
    }
}

fn parse_switch_request(lower: &str, orig: &str) -> Option<(String, bool)> {
    for (prefix, on) in [
        ("turn on ", true),
        ("switch on ", true),
        ("enable ", true),
        ("turn off ", false),
        ("switch off ", false),
        ("disable ", false),
    ] {
        if let Some(rest) = lower.strip_prefix(prefix) {
            let name = rest.trim();
            if !name.is_empty() {
                return Some((name.to_string(), on));
            }
        }
    }
    for (prefix, on) in [
        ("开启", true),
        ("启用", true),
        ("打开开关", true),
        ("关闭开关", false),
        ("关闭 ", false),
        ("关闭", false),
        ("禁用", false),
        ("停用", false),
    ] {
        if let Some(rest) = orig.strip_prefix(prefix) {
            let name = rest.trim();
            if !name.is_empty() {
                return Some((name.to_string(), on));
            }
        }
    }
    None
}

fn parse_press_key(lower: &str, orig: &str) -> Option<String> {
    let raw = lower
        .strip_prefix("press ")
        .or_else(|| lower.strip_prefix("hit "))
        .or_else(|| orig.strip_prefix("按 "))
        .or_else(|| orig.strip_prefix("按下 "))
        .or_else(|| orig.strip_prefix("按下"))?;
    let key_l = raw
        .trim()
        .to_ascii_lowercase();
    let key = key_l
        .trim_start_matches("the ")
        .trim_end_matches(" key")
        .trim();
    if key.is_empty() {
        return None;
    }
    let mapped = match key {
        "enter" | "return" | "回车" => "Return",
        "esc" | "escape" | "退出键" => "Escape",
        "space" | "spacebar" | "空格" => "space",
        "tab" => "Tab",
        "backspace" | "退格" => "BackSpace",
        "delete" | "del" => "Delete",
        "up" | "上" => "Up",
        "down" | "下" => "Down",
        "left" | "左" => "Left",
        "right" | "右" => "Right",
        other
            if !other.chars().any(char::is_whitespace)
                && (other.len() == 1
                    || (other.starts_with('f')
                        && other.len() >= 2
                        && other[1..].chars().all(|c| c.is_ascii_digit()))
                    || (other.contains('+')
                        && skydive_core::normalize_key_combo(other)
                            .map(|n| n.ctrl || n.alt || n.shift || n.super_key)
                            .unwrap_or(false))) =>
        {
            return Some(other.to_string());
        }
        _ => return None,
    };
    Some(mapped.to_string())
}

fn parse_type_text(lower: &str, orig: &str) -> Option<String> {
    let raw = if let Some(rest) = lower.strip_prefix("type ") {
        let off = orig.len().saturating_sub(rest.len());
        orig[off..].trim()
    } else if let Some(rest) = orig.strip_prefix("输入 ") {
        rest.trim()
    } else if let Some(rest) = orig.strip_prefix("输入") {
        rest.trim()
    } else {
        return None;
    };
    if raw.is_empty() {
        return None;
    }
    let unquoted = raw
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .or_else(|| raw.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')))
        .or_else(|| raw.strip_prefix('“').and_then(|s| s.strip_suffix('”')))
        .unwrap_or(raw);
    Some(unquoted.to_string())
}

fn parse_open_arg(lower: &str, orig: &str) -> Option<String> {
    for prefix in ["open ", "launch ", "switch to ", "start ", "go to "] {
        if let Some(rest) = lower.strip_prefix(prefix) {
            let off = orig.len().saturating_sub(rest.len());
            let arg = orig[off..].trim();
            if !arg.is_empty() {
                return Some(arg.to_string());
            }
        }
    }
    for prefix in ["打开 ", "打开", "启动 ", "启动", "切换到 ", "切换到"] {
        if let Some(rest) = orig.strip_prefix(prefix) {
            let arg = rest.trim();
            if !arg.is_empty() {
                return Some(arg.to_string());
            }
        }
    }
    None
}

fn parse_point_query(lower: &str, orig: &str) -> Option<String> {
    for prefix in ["where is ", "point at ", "point to ", "show me where ", "circle "] {
        if let Some(rest) = lower.strip_prefix(prefix) {
            let target = rest.trim().trim_start_matches("the ").trim();
            if !target.is_empty() {
                return Some(target.to_string());
            }
        }
    }
    if let Some(rest) = orig.strip_suffix("在哪里").or_else(|| orig.strip_suffix("在哪")) {
        let target = rest.trim();
        if !target.is_empty() {
            return Some(target.to_string());
        }
    }
    for prefix in ["指出", "标出", "高亮"] {
        if let Some(rest) = orig.strip_prefix(prefix) {
            let target = rest.trim();
            if !target.is_empty() {
                return Some(target.to_string());
            }
        }
    }
    None
}

fn strip_click_verb(orig: &str) -> String {
    let lower = orig.to_ascii_lowercase();
    for prefix in ["click ", "press ", "tap ", "select ", "choose "] {
        if let Some(rest) = lower.strip_prefix(prefix) {
            let off = orig.len().saturating_sub(rest.len());
            return orig[off..]
                .trim()
                .trim_start_matches("the ")
                .trim_end_matches(" button")
                .trim_end_matches(" link")
                .trim()
                .to_string();
        }
    }
    for prefix in ["点击 ", "点击", "点一下", "选择 ", "选择"] {
        if let Some(rest) = orig.strip_prefix(prefix) {
            return rest.trim().trim_end_matches("按钮").trim().to_string();
        }
    }
    orig.trim().to_string()
}

fn find_unique_label_match<'a>(elements: &'a [UiNode], phrase: &str) -> Option<&'a UiNode> {
    let needle = phrase.trim().to_ascii_lowercase();
    if needle.is_empty() {
        return None;
    }
    let exact: Vec<&UiNode> = elements
        .iter()
        .filter(|e| e.enabled && e.name.trim().to_ascii_lowercase() == needle)
        .collect();
    if exact.len() == 1 {
        return Some(exact[0]);
    }
    None
}

fn find_switch_match<'a>(elements: &'a [UiNode], phrase: &str) -> Option<&'a UiNode> {
    let needle = phrase.trim().to_ascii_lowercase();
    let hits: Vec<&UiNode> = elements
        .iter()
        .filter(|e| {
            e.enabled
                && (e.checked.is_some() || e.role.is_switch_like())
                && e.name.to_ascii_lowercase().contains(&needle)
        })
        .collect();
    if hits.len() == 1 {
        return Some(hits[0]);
    }
    None
}

fn find_unique_menu_match<'a>(menus: &'a [UiNode], phrase: &str) -> Option<&'a UiNode> {
    let needle = phrase.trim().to_ascii_lowercase();
    if needle.is_empty() {
        return None;
    }
    let hits: Vec<&UiNode> = menus
        .iter()
        .filter(|m| {
            m.enabled
                && (m.name.to_ascii_lowercase() == needle
                    || m.shown_name().to_ascii_lowercase() == needle
                    || m.shown_name()
                        .replace(" › ", " ")
                        .to_ascii_lowercase()
                        == needle)
        })
        .collect();
    if hits.len() == 1 {
        return Some(hits[0]);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use skydive_core::SessionMode;

    #[test]
    fn url_validation_rejects_dangerous_schemes() {
        assert_eq!(
            validate_http_url("https://github.com/PycKamil/skyfall"),
            Some("https://github.com/PycKamil/skyfall".into())
        );
        assert_eq!(
            validate_http_url("example.com/docs"),
            Some("https://example.com/docs".into())
        );
        assert_eq!(validate_http_url("file:///etc/passwd"), None);
        assert_eq!(validate_http_url("javascript:alert(1)"), None);
    }

    #[test]
    fn bilingual_instant_layer_resolves_scroll_keymap_and_tiling() {
        let km = LinuxKeymap::load_builtin();
        let screen = ScreenGeometry {
            width: 1920,
            height: 1080,
            scale_factor: 1.0,
        };
        let win = WindowInfo {
            id: 42,
            title: "Bash".into(),
            app_class: "terminator".into(),
            pid: Some(100),
            bounds: Rect {
                x: 0,
                y: 0,
                width: 800,
                height: 600,
            },
            focused: true,
            minimized: false,
            mode: SessionMode::MainDesktop,
        };

        // Terminal copy maps to Ctrl+Shift+c!
        match resolve_instant("复制", &[win.clone()], &[], &[], &screen, &km, None) {
            InstantResolution::Actions { actions, .. } => {
                assert!(matches!(&actions[0], ActionOp::Key { combo } if combo == "Ctrl+Shift+c"));
            }
            other => panic!("unexpected: {other:?}"),
        }

        // Scroll down in Chinese
        match resolve_instant("往下滑一下", &[win.clone()], &[], &[], &screen, &km, None) {
            InstantResolution::Actions { actions, .. } => {
                assert!(matches!(&actions[0], ActionOp::Scroll { dy, .. } if *dy < 0));
            }
            other => panic!("unexpected: {other:?}"),
        }

        // Window left half
        match resolve_instant("窗口放左边", &[win.clone()], &[], &[], &screen, &km, None) {
            InstantResolution::WindowState {
                window_id,
                op: WindowOpKind::MoveResize(r),
                ..
            } => {
                assert_eq!(window_id, 42);
                assert_eq!(r.width, 960);
            }
            other => panic!("unexpected: {other:?}"),
        }

        // Case-insensitive polite prefix + preserved trailing punctuation in type_text!
        match resolve_instant(
            "Please type What is Rust?",
            &[win.clone()],
            &[],
            &[],
            &screen,
            &km,
            None,
        ) {
            InstantResolution::Actions { actions, .. } => {
                assert!(matches!(&actions[0], ActionOp::TypeText { text, .. } if text == "What is Rust?"));
            }
            other => panic!("unexpected: {other:?}"),
        }

        // Mixed-case Chinese press key ("按 Enter")
        match resolve_instant("按 Enter", &[win.clone()], &[], &[], &screen, &km, None) {
            InstantResolution::Actions { actions, .. } => {
                assert!(matches!(&actions[0], ActionOp::Key { combo } if combo == "Return"));
            }
            other => panic!("unexpected: {other:?}"),
        }

        // Dotted desktop ID resolves via AppResolverPort before bare-domain URL fallback!
        struct FakeResolver;
        impl AppResolverPort for FakeResolver {
            fn resolve_app(&self, query: &str) -> Option<skydive_core::AppEntry> {
                if query == "org.kde.dolphin" {
                    Some(skydive_core::AppEntry {
                        id: "org.kde.dolphin".into(),
                        name: "Dolphin".into(),
                        localized_name: None,
                        exec: "dolphin".into(),
                        args: vec![],
                        wm_class: Some("dolphin".into()),
                        keywords: vec![],
                    })
                } else {
                    None
                }
            }
            fn list_apps(&self) -> Vec<skydive_core::AppEntry> {
                vec![]
            }
        }
        match resolve_instant(
            "open org.kde.dolphin",
            &[win],
            &[],
            &[],
            &screen,
            &km,
            Some(&FakeResolver),
        ) {
            InstantResolution::Actions { actions, .. } => {
                assert!(matches!(&actions[0], ActionOp::LaunchApp { command, .. } if command == "dolphin"));
            }
            other => panic!("unexpected: {other:?}"),
        }
    }
}
