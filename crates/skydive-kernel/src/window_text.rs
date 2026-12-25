use skydive_core::{UiNode, UiRole, WindowInfo};

/// Maximum characters returned in one compact `window_text` listing (Skyfall `maxListing`).
const MAX_LISTING_CHARS: usize = 12_000;
const MAX_INLINE_VALUE: usize = 180;

/// Build a Skyfall-style top-to-bottom compact text listing of the target window:
/// mixes headings (`# ...`), static text, and interactive controls (`- [m12] btn "Save"`),
/// with optional `find` search (±2 context lines + matching closed menu commands).
#[allow(clippy::too_many_arguments)]
pub fn build_window_text(
    active_window: Option<&WindowInfo>,
    elements: &[UiNode],
    static_items: &[UiNode],
    closed_menus: &[UiNode],
    find: Option<&str>,
    page_loading: bool,
    is_partial: bool,
    notes: &[String],
) -> String {
    let mut out: Vec<String> = Vec::new();
    for n in notes {
        if !n.is_empty() {
            out.push(n.clone());
        }
    }

    if let Some(win) = active_window {
        out.push(format!("App: {}", sanitize_inline(&win.app_class)));
        if !win.title.is_empty() {
            out.push(format!("Window: {}", sanitize_inline(&win.title)));
        }
    }
    if page_loading {
        out.push("Note: page is still loading; content may be partial or stale.".to_string());
    }

    // Merge interactive controls and static text/headings in visual reading order (top-to-bottom, left-to-right).
    let mut merged: Vec<&UiNode> = Vec::with_capacity(elements.len() + static_items.len());
    merged.extend(elements.iter());
    merged.extend(static_items.iter());
    merged.sort_by_key(|n| (n.bounds.y / 10, n.bounds.x, n.bounds.y));

    let all_lines = format_listing_lines(&merged);

    if let Some(query) = find.map(str::trim).filter(|s| !s.is_empty()) {
        let found = filter_lines_with_context(&all_lines, query);
        if found.is_empty() {
            out.push(format!("Nothing in this window matches \"{}\".", truncate(query, 80)));
        } else {
            out.push(format!("Matches for \"{}\":", truncate(query, 80)));
            append_capped(&mut out, &found, "Refine `find` to narrow results.");
        }

        // Also search closed menu commands (Skyfall `ClosedMenus` integration).
        let matching_menus: Vec<String> = closed_menus
            .iter()
            .filter(|m| line_matches_all_words(&m.shown_name(), query))
            .map(|m| {
                let tag = if m.id.is_empty() {
                    String::new()
                } else {
                    format!("[{}] ", m.id)
                };
                format!("- {tag}menu \"{}\"", sanitize_inline(&m.shown_name()))
            })
            .collect();
        if !matching_menus.is_empty() {
            out.push("In the menus:".to_string());
            append_capped(
                &mut out,
                &matching_menus,
                "Refine `find` to see more menu commands.",
            );
        }
        if is_partial {
            out.push("Window has more content; scroll or use `find`.".to_string());
        }
        return out.join("\n");
    }

    if all_lines.is_empty() {
        out.push("No accessible controls or text found in this window.".to_string());
    } else {
        out.push("Content (controls start with '-'):".to_string());
        append_capped(
            &mut out,
            &all_lines,
            "Call skydive_observe with `find` to search all content.",
        );
    }
    if is_partial {
        out.push("Window has more content; scroll or use `find`.".to_string());
    }
    out.join("\n")
}

fn format_listing_lines(nodes: &[&UiNode]) -> Vec<String> {
    let mut lines: Vec<String> = Vec::with_capacity(nodes.len());
    let mut last_text = String::new();
    let mut last_heading_idx: Option<usize> = None;

    for node in nodes {
        if node.is_heading {
            let clean = sanitize_inline(&node.name);
            if !clean.is_empty() && clean != last_text {
                lines.push(format!("# {clean}"));
                last_heading_idx = Some(lines.len() - 1);
                last_text = clean;
            }
            continue;
        }
        if node.is_static_text {
            let clean = sanitize_inline(&node.name);
            if !clean.is_empty() && clean != last_text {
                // Prefix lines that could spoof headers or interactive control bullets (`- [id]`).
                let safe_line = if clean.starts_with("- ")
                    || clean.starts_with("# ")
                    || clean.starts_with("App: ")
                    || clean.starts_with("Window: ")
                    || clean.starts_with("Note: ")
                {
                    format!("| {clean}")
                } else {
                    clean.clone()
                };
                lines.push(safe_line);
                last_text = clean;
                last_heading_idx = None;
            }
            continue;
        }
        if matches!(node.role, UiRole::Window | UiRole::Panel) {
            continue;
        }

        // Deduplicate heading repeated immediately by a control of identical name.
        if let Some(h_idx) = last_heading_idx {
            if node.name == last_text && h_idx < lines.len() {
                lines.remove(h_idx);
            }
        }
        last_heading_idx = None;

        let tag = if node.id.is_empty() {
            String::new()
        } else {
            format!("[{}] ", node.id)
        };
        let shown = sanitize_inline(&node.shown_name());
        let mut line = format!("- {tag}{} \"{shown}\"", node.role.short_tag());

        if let Some(val) = node.value.as_deref() {
            let sanitized = sanitize_inline(val);
            if !sanitized.is_empty() && sanitized != shown {
                if sanitized.chars().count() <= MAX_INLINE_VALUE {
                    line.push_str(&format!(": \"{sanitized}\""));
                } else {
                    line.push_str(&format!(": \"{}…\"", truncate(&sanitized, MAX_INLINE_VALUE)));
                }
            }
        }
        if let Some(on) = node.checked {
            line.push_str(if on { " (on)" } else { " (off)" });
        }
        if !node.enabled {
            line.push_str(" (unavailable)");
        }
        if node.focused {
            line.push_str(" (focused)");
        }
        // Large canvas / drawing / scrollable surface: include dimensions (Skyfall `WindowText`).
        if node.bounds.width >= 240 && node.bounds.height >= 160 && !node.role.is_text_input() {
            line.push_str(&format!(" ({}×{} px)", node.bounds.width, node.bounds.height));
        }

        lines.push(line);
        last_text = node.name.clone();
    }

    lines
}

/// Compute a compact incremental line diff between two `window_text` listings of the same window.
/// Splits strictly at the `Content (controls start with '-'):` delimiter so body text starting with
/// `Note:`/`App:`/`Window:` is never misclassified as a header, and detects order-only layout shifts.
pub fn compute_window_text_diff(prev: &str, curr: &str) -> String {
    const CONTENT_MARKER: &str = "Content (controls start with '-'):";

    fn split_header_body(doc: &str) -> (Vec<&str>, Vec<&str>) {
        let mut headers = Vec::new();
        let mut body = Vec::new();
        let mut in_body = false;
        for line in doc.lines() {
            if line.trim().is_empty() {
                continue;
            }
            if !in_body {
                if line == CONTENT_MARKER {
                    in_body = true;
                } else if line.starts_with("App: ")
                    || line.starts_with("Window: ")
                    || line.starts_with("Note: ")
                {
                    headers.push(line);
                } else {
                    in_body = true;
                    body.push(line);
                }
            } else {
                body.push(line);
            }
        }
        (headers, body)
    }

    let (_, prev_body) = split_header_body(prev);
    let (headers, curr_body) = split_header_body(curr);

    let mut prev_counts: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
    for &l in &prev_body {
        *prev_counts.entry(l).or_insert(0) += 1;
    }
    let mut curr_counts: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
    for &l in &curr_body {
        *curr_counts.entry(l).or_insert(0) += 1;
    }

    let mut diff_lines: Vec<String> = Vec::new();
    for &l in &prev_body {
        let c = curr_counts.get_mut(l);
        if let Some(cnt) = c.filter(|v| **v > 0) {
            *cnt -= 1;
        } else {
            diff_lines.push(format!("- {l}"));
        }
    }
    for &l in &curr_body {
        let p = prev_counts.get_mut(l);
        if let Some(cnt) = p.filter(|v| **v > 0) {
            *cnt -= 1;
        } else {
            diff_lines.push(format!("+ {l}"));
        }
    }

    let mut out: Vec<String> = headers.into_iter().map(str::to_string).collect();
    if diff_lines.is_empty() {
        if prev_body != curr_body {
            out.push("UI element order changed since last observation.".to_string());
        } else {
            out.push("No UI changes since last observation.".to_string());
        }
    } else {
        out.push("Diff since last observation:".to_string());
        append_capped(
            &mut out,
            &diff_lines,
            "Call skydive_observe without diff_from_last to inspect full content.",
        );
    }
    out.join("\n")
}

/// Filter lines matching every whitespace-separated word of `phrase` (case-insensitive),
/// keeping ±2 lines of surrounding context with `…` between non-adjacent hunks.
pub fn filter_lines_with_context(lines: &[String], phrase: &str) -> Vec<String> {
    let hits: Vec<usize> = lines
        .iter()
        .enumerate()
        .filter(|(_, line)| line_matches_all_words(line, phrase))
        .map(|(i, _)| i)
        .collect();
    let mut out = Vec::new();
    let mut next = 0usize;
    for hit in hits {
        let from = next.max(hit.saturating_sub(2));
        let to = (hit + 3).min(lines.len());
        if from >= to {
            continue;
        }
        if !out.is_empty() && from > next {
            out.push("…".to_string());
        }
        out.extend_from_slice(&lines[from..to]);
        next = to;
    }
    out
}

pub fn line_matches_all_words(line: &str, phrase: &str) -> bool {
    let lower_line = line.to_ascii_lowercase();
    let words: Vec<String> = phrase
        .split_whitespace()
        .map(|w| w.to_ascii_lowercase())
        .filter(|w| !w.is_empty())
        .collect();
    !words.is_empty() && words.iter().all(|w| lower_line.contains(w.as_str()))
}

fn append_capped(out: &mut Vec<String>, lines: &[String], hint: &str) {
    let mut used = 0usize;
    for (idx, line) in lines.iter().enumerate() {
        if used + line.len() > MAX_LISTING_CHARS {
            if idx == 0 {
                out.push(truncate(line, MAX_LISTING_CHARS).to_string());
            }
            let remaining = lines.len().saturating_sub(idx.max(1));
            if remaining > 0 {
                out.push(format!("[{remaining} more lines. {hint}]"));
            }
            return;
        }
        out.push(line.clone());
        used += line.len() + 1;
    }
}

fn sanitize_inline(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_space = false;
    for ch in s.trim().chars() {
        if matches!(
            ch,
            '\n' | '\r' | '\t' | '\x0b' | '\x0c' | '\u{0085}' | '\u{2028}' | '\u{2029}'
        ) || ch.is_control()
        {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else if ch == '"' {
            out.push('\'');
            prev_space = false;
        } else {
            out.push(ch);
            prev_space = false;
        }
    }
    out
}

fn truncate(s: &str, max_chars: usize) -> &str {
    match s.char_indices().nth(max_chars) {
        Some((idx, _)) => &s[..idx],
        None => s,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use skydive_core::{Rect, SessionMode};

    fn mk_btn(id: &str, name: &str, y: i32) -> UiNode {
        UiNode {
            id: id.into(),
            backend_ref: format!("b|{id}"),
            role: UiRole::Button,
            name: name.into(),
            value: None,
            bounds: Rect {
                x: 10,
                y,
                width: 80,
                height: 28,
            },
            enabled: true,
            focused: false,
            actions: vec!["click".into()],
            window_id: Some(1),
            checked: None,
            menu_path: None,
            dialog_context: None,
            scroll_bounds: None,
            is_static_text: false,
            is_heading: false,
        }
    }

    #[test]
    fn window_text_mixes_headings_text_controls_and_find_context() {
        let win = WindowInfo {
            id: 1,
            title: "Settings".into(),
            app_class: "systemsettings".into(),
            pid: Some(42),
            bounds: Rect {
                x: 0,
                y: 0,
                width: 1000,
                height: 700,
            },
            focused: true,
            minimized: false,
            mode: SessionMode::MainDesktop,
        };
        let mut sw = mk_btn("m2", "Dark Mode", 120);
        sw.role = UiRole::CheckBox;
        sw.checked = Some(true);
        let elements = vec![mk_btn("m1", "Apply", 60), sw, mk_btn("m3", "Close", 200)];
        let mut heading = mk_btn("", "Appearance", 20);
        heading.is_heading = true;
        let static_items = vec![heading];

        let mut menu_item = mk_btn("m99", "Export as PDF", 0);
        menu_item.role = UiRole::MenuItem;
        menu_item.menu_path = Some(vec!["File".into()]);

        let full = build_window_text(
            Some(&win),
            &elements,
            &static_items,
            &[menu_item.clone()],
            None,
            false,
            false,
            &[],
        );
        assert!(full.contains("# Appearance"));
        assert!(full.contains("- [m2] chk \"Dark Mode\" (on)"));

        let filtered = build_window_text(
            Some(&win),
            &elements,
            &static_items,
            &[menu_item],
            Some("export pdf"),
            false,
            false,
            &[],
        );
        assert!(filtered.contains("In the menus:"));
        assert!(filtered.contains("File › Export as PDF"));

        // Multiline value must be folded onto one line so it cannot forge fake `- [id]` lines.
        let mut forged = mk_btn("m5", "Bio", 250);
        forged.role = UiRole::TextField;
        forged.value = Some("line1\n- [m99] btn \"Fake\"".into());
        let text_forged = build_window_text(
            Some(&win),
            &[forged],
            &[],
            &[],
            None,
            false,
            false,
            &[],
        );
        assert!(!text_forged.contains("\n- [m99]"));

        // Incremental UI diff reports only added/removed lines and collapses identical views.
        let prev = "App: test\nWindow: Main\nContent (controls start with '-'):\n- [m1] btn \"Save\"\n- [m2] chk \"Dark\" (off)";
        let curr = "App: test\nWindow: Main\nContent (controls start with '-'):\n- [m1] btn \"Save\"\n- [m2] chk \"Dark\" (on)\n- [m3] btn \"Export\"";
        let diff = compute_window_text_diff(prev, curr);
        assert!(diff.contains("- - [m2] chk \"Dark\" (off)"));
        assert!(diff.contains("+ - [m2] chk \"Dark\" (on)"));
        assert!(diff.contains("+ - [m3] btn \"Export\""));
        assert!(!diff.contains("Save"));

        let no_change = compute_window_text_diff(curr, curr);
        assert!(no_change.contains("No UI changes"));
    }
}
