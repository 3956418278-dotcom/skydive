use chrono::Utc;
use regex::Regex;
use sha2::{Digest, Sha256};
use skydive_core::{
    normalize_key_combo, ActingPolicy, ActionOp, ActionTarget, AuditEntry, ConfirmationRequest,
    PolicyVerdict, Rect, RiskLevel, SafetyConfig, SessionMode, SkydiveError, UiNode, UiRole,
    WindowInfo,
};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::Mutex as StdMutex;
use std::time::{SystemTime, UNIX_EPOCH};
use uuid::Uuid;

/// Strict allowlist of browser binaries accepted by `ActionOp::OpenUrl { browser: Some(...) }`.
/// Prevents arbitrary binary execution (e.g. `sh`, `bash`, `python3`) via the `browser` field.
pub fn is_allowed_browser_binary(browser: &str) -> bool {
    let trimmed = browser.trim();
    if trimmed.is_empty()
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.chars().any(char::is_whitespace)
    {
        return false;
    }
    matches!(
        trimmed.to_ascii_lowercase().as_str(),
        "xdg-open"
            | "google-chrome"
            | "google-chrome-stable"
            | "chromium"
            | "chromium-browser"
            | "firefox"
            | "firefox-esr"
            | "brave-browser"
            | "brave"
            | "microsoft-edge"
            | "microsoft-edge-stable"
            | "vivaldi"
            | "vivaldi-stable"
            | "opera"
            | "zen-browser"
            | "zen"
            | "epiphany"
            | "falkon"
            | "qutebrowser"
    )
}

#[derive(Debug, Clone)]
struct IssuedToken {
    batch_hash: String,
    expires_at_ms: u64,
    app_to_approve: Option<String>,
}

/// Pre-flight policy gate + Skyfall-ported safety checks + single-use action-hash-bound approval tokens:
/// - System auth/polkit prompt check across ALL visible windows (`SystemPrompts`)
/// - Secret app read/write protection (`keepsSecrets`)
/// - Dialog-aware confirmation (`agreesToRiskyDialog`: "OK"/Return in a destructive dialog!)
/// - Permission-grant button confirmation (`givesPermission`: "Allow"/"Authorize"/"Trust")
/// - Context-aware keystrokes (`Ctrl+q`, `Alt+F4`, `Shift+Delete`, Enter in chat/mail/terminal)
/// - Optional code-editor & per-app acting policy (`ActingPolicy`)
pub struct PolicyEngine {
    cfg: SafetyConfig,
    command_regexes: Vec<(String, Regex)>,
    label_regexes: Vec<(String, Regex)>,
    permission_regexes: Vec<(String, Regex)>,
    dialog_risk_regexes: Vec<(String, Regex)>,
    tokens: HashMap<String, IssuedToken>,
    session_allowed_apps: HashSet<String>,
}

impl PolicyEngine {
    pub fn new(cfg: SafetyConfig) -> Result<Self, SkydiveError> {
        let compile_all = |patterns: &[String], kind: &str| -> Result<Vec<(String, Regex)>, SkydiveError> {
            let mut out = Vec::with_capacity(patterns.len());
            for pat in patterns {
                let re = Regex::new(pat).map_err(|e| {
                    SkydiveError::InvalidInput(format!("invalid {kind} regex '{pat}': {e}"))
                })?;
                out.push((pat.clone(), re));
            }
            Ok(out)
        };

        let command_regexes = compile_all(&cfg.dangerous_command_patterns, "command")?;
        let label_regexes = compile_all(&cfg.dangerous_label_patterns, "label")?;
        let permission_regexes = compile_all(&cfg.permission_label_patterns, "permission")?;
        let dialog_risk_regexes = compile_all(&cfg.dialog_risk_patterns, "dialog_risk")?;

        Ok(Self {
            cfg,
            command_regexes,
            label_regexes,
            permission_regexes,
            dialog_risk_regexes,
            tokens: HashMap::new(),
            session_allowed_apps: HashSet::new(),
        })
    }

    pub fn config(&self) -> &SafetyConfig {
        &self.cfg
    }

    /// Skyfall `keepsSecrets`: true for password managers that must never be read or clicked unapproved.
    pub fn is_secret_app(&self, app_class: &str, title: &str) -> bool {
        let cls = app_class.to_ascii_lowercase();
        let ttl = title.to_ascii_lowercase();
        self.cfg.secret_app_classes.iter().any(|p| {
            let pl = p.to_ascii_lowercase();
            cls.contains(&pl) || ttl.contains(&pl)
        })
    }

    /// Skyfall `SystemPrompts.isShowing`: checks ALL visible windows for polkit/pinentry/gcr prompts!
    pub fn visible_system_prompt<'a>(&self, windows: &'a [WindowInfo]) -> Option<&'a WindowInfo> {
        windows.iter().find(|w| {
            !w.minimized
                && w.bounds.width >= 100
                && w.bounds.height >= 60
                && self.is_system_prompt_class(&w.app_class)
        })
    }

    pub fn compute_batch_hash(mode: SessionMode, actions: &[ActionOp]) -> String {
        let payload = serde_json::json!({
            "mode": mode,
            "actions": actions,
        });
        let bytes = serde_json::to_vec(&payload).unwrap_or_default();
        let mut hasher = Sha256::new();
        hasher.update(bytes);
        format!("{:x}", hasher.finalize())
    }

    /// Evaluate an entire action batch BEFORE step 0 runs.
    pub fn evaluate_batch(
        &self,
        mode: SessionMode,
        actions: &[ActionOp],
        windows: &[WindowInfo],
        elements: &[UiNode],
        active_dialog_text: Option<&str>,
    ) -> PolicyVerdict {
        // 0. System auth/permission prompt visible ANYWHERE on screen -> hard block (Skyfall `SystemPrompts`).
        if let Some(prompt_win) = self.visible_system_prompt(windows) {
            return PolicyVerdict {
                risk_level: RiskLevel::Blocked,
                requires_confirmation: true,
                reason: Some(format!(
                    "system authentication/permission prompt '{}' ({}) is visible on screen; only the user may answer it",
                    prompt_win.title, prompt_win.app_class
                )),
                matched_rule: Some(format!("system_prompt:{}", prompt_win.app_class)),
                action_index: Some(0),
                preview_target: Some(prompt_win.bounds),
            };
        }

        // ActingPolicy::ShowOnly -> hard block mutating actions consistently across act & windows.
        if self.cfg.acting_policy == ActingPolicy::ShowOnly {
            return PolicyVerdict {
                risk_level: RiskLevel::Blocked,
                requires_confirmation: true,
                reason: Some("acting_policy is set to show_only (preview mode)".into()),
                matched_rule: Some("acting_policy:show_only".into()),
                action_index: Some(0),
                preview_target: None,
            };
        }

        let mut active_window = windows.iter().find(|w| w.focused);
        let mut active_class = active_window
            .map(|w| w.app_class.clone())
            .unwrap_or_default();
        let mut in_terminal = self.is_terminal_class(&active_class);
        let mut in_chat_mail = self.is_chat_mail_class(&active_class);
        let mut in_code_editor = self.is_code_editor_class(&active_class);
        let risky_dialog = active_dialog_text.and_then(|t| self.match_dialog_risk(t));

        // 1. Secret app & protected window check (active window).
        if let Some(win) = active_window {
            if self.is_secret_app(&win.app_class, &win.title) {
                return PolicyVerdict {
                    risk_level: RiskLevel::Blocked,
                    requires_confirmation: true,
                    reason: Some(format!(
                        "focused window '{}' ({}) is a password/secret manager",
                        win.title, win.app_class
                    )),
                    matched_rule: Some(format!("secret_app:{}", win.app_class)),
                    action_index: Some(0),
                    preview_target: Some(win.bounds),
                };
            }
            if self.is_protected_window(&win.app_class) {
                return PolicyVerdict {
                    risk_level: RiskLevel::High,
                    requires_confirmation: true,
                    reason: Some(format!(
                        "focused window '{}' ({}) is a protected credential/auth window",
                        win.title, win.app_class
                    )),
                    matched_rule: Some(format!("protected_window:{}", win.app_class)),
                    action_index: Some(0),
                    preview_target: Some(win.bounds),
                };
            }
        }

        // Always block disallowed browser binaries even under NeverAsk (prevents arbitrary binary exec).
        for (idx, op) in actions.iter().enumerate() {
            if let ActionOp::OpenUrl {
                browser: Some(b), ..
            } = op
            {
                if !is_allowed_browser_binary(b) {
                    return PolicyVerdict {
                        risk_level: RiskLevel::Blocked,
                        requires_confirmation: true,
                        reason: Some(format!(
                            "step {idx}: browser '{b}' is not in the allowed browser binary list"
                        )),
                        matched_rule: Some(format!("open_url_browser:{b}")),
                        action_index: Some(idx),
                        preview_target: None,
                    };
                }
            }
        }

        if self.cfg.acting_policy == ActingPolicy::NeverAsk {
            return PolicyVerdict {
                risk_level: RiskLevel::Low,
                requires_confirmation: false,
                reason: None,
                matched_rule: None,
                action_index: None,
                preview_target: None,
            };
        }

        // ActingPolicy::AskPerApp: require one-time approval per application class.
        if self.cfg.acting_policy == ActingPolicy::AskPerApp && !active_class.is_empty() {
            let app_key = active_class.to_ascii_lowercase();
            if !self.session_allowed_apps.contains(&app_key) {
                return PolicyVerdict {
                    risk_level: RiskLevel::Medium,
                    requires_confirmation: true,
                    reason: Some(format!(
                        "acting_policy is ask_per_app: approve acting in '{active_class}' for this session"
                    )),
                    matched_rule: Some(format!("ask_per_app:{app_key}")),
                    action_index: Some(0),
                    preview_target: active_window.map(|w| w.bounds),
                };
            }
        }

        let mut typed_buffer = String::new();
        let focused_password_node = elements
            .iter()
            .find(|n| n.focused && n.role == UiRole::PasswordField);

        for (idx, op) in actions.iter().enumerate() {
            // Optional code-editor guardrail (Skyfall `runsCode`).
            if self.cfg.confirm_code_editor_steps
                && in_code_editor
                && matches!(
                    op,
                    ActionOp::Click { .. }
                        | ActionOp::DoubleClick { .. }
                        | ActionOp::TypeText { .. }
                        | ActionOp::Key { .. }
                        | ActionOp::Drag { .. }
                )
            {
                return PolicyVerdict {
                    risk_level: RiskLevel::Medium,
                    requires_confirmation: true,
                    reason: Some(format!(
                        "step {idx}: acting in code editor '{active_class}' requires confirmation"
                    )),
                    matched_rule: Some(format!("code_editor:{active_class}")),
                    action_index: Some(idx),
                    preview_target: active_window.map(|w| w.bounds),
                };
            }

            if !matches!(op, ActionOp::TypeText { .. }) {
                typed_buffer.clear();
            }

            match op {
                ActionOp::TypeText { text, target, .. } => {
                    typed_buffer.push_str(text);
                    if let Some(rule) = self
                        .match_command(text)
                        .or_else(|| self.match_command(&typed_buffer))
                    {
                        let rect = target
                            .as_ref()
                            .and_then(|t| resolve_preview_rect(t, elements));
                        return PolicyVerdict {
                            risk_level: RiskLevel::High,
                            requires_confirmation: true,
                            reason: Some(format!(
                                "step {idx}: text matches dangerous command pattern"
                            )),
                            matched_rule: Some(format!("command:{rule}")),
                            action_index: Some(idx),
                            preview_target: rect,
                        };
                    }
                    // Newline/CR inside terminal or chat/mail can execute/send immediately (Skyfall `AgentSteps`).
                    if (in_terminal || in_chat_mail) && (text.contains('\n') || text.contains('\r'))
                    {
                        return PolicyVerdict {
                            risk_level: RiskLevel::High,
                            requires_confirmation: true,
                            reason: Some(format!(
                                "step {idx}: typing newline into {} ('{active_class}') executes/sends immediately",
                                if in_terminal { "terminal" } else { "chat/mail app" }
                            )),
                            matched_rule: Some("newline_in_active_app".into()),
                            action_index: Some(idx),
                            preview_target: target
                                .as_ref()
                                .and_then(|t| resolve_preview_rect(t, elements)),
                        };
                    }
                    if let Some(t) = target {
                        if let Some(node) = resolve_node_for_policy(t, elements) {
                            if let Some(v) = self.check_target_window_risk(idx, node, windows) {
                                return v;
                            }
                            if let Some(wid) = node.window_id {
                                if let Some(win) = windows.iter().find(|w| w.id == wid) {
                                    active_window = Some(win);
                                    active_class = win.app_class.clone();
                                    in_terminal = self.is_terminal_class(&active_class);
                                    in_chat_mail = self.is_chat_mail_class(&active_class);
                                    in_code_editor = self.is_code_editor_class(&active_class);
                                    if (in_terminal || in_chat_mail)
                                        && (text.contains('\n') || text.contains('\r'))
                                    {
                                        return PolicyVerdict {
                                            risk_level: RiskLevel::High,
                                            requires_confirmation: true,
                                            reason: Some(format!(
                                                "step {idx}: typing newline into {} ('{active_class}') executes/sends immediately",
                                                if in_terminal { "terminal" } else { "chat/mail app" }
                                            )),
                                            matched_rule: Some("newline_in_active_app".into()),
                                            action_index: Some(idx),
                                            preview_target: Some(node.bounds),
                                        };
                                    }
                                }
                            }
                            if node.role == UiRole::PasswordField {
                                return PolicyVerdict {
                                    risk_level: RiskLevel::High,
                                    requires_confirmation: true,
                                    reason: Some(format!(
                                        "step {idx}: typing into password field '{}'",
                                        node.name
                                    )),
                                    matched_rule: Some("password_field".to_string()),
                                    action_index: Some(idx),
                                    preview_target: Some(node.bounds),
                                };
                            }
                        } else if let ActionTarget::Query {
                            role: Some(UiRole::PasswordField),
                            name_contains,
                            ..
                        } = t
                        {
                            return PolicyVerdict {
                                risk_level: RiskLevel::High,
                                requires_confirmation: true,
                                reason: Some(format!(
                                    "step {idx}: typing into password field query '{name_contains}'"
                                )),
                                matched_rule: Some("password_field".to_string()),
                                action_index: Some(idx),
                                preview_target: None,
                            };
                        }
                    } else if let Some(pw) = focused_password_node {
                        return PolicyVerdict {
                            risk_level: RiskLevel::High,
                            requires_confirmation: true,
                            reason: Some(format!(
                                "step {idx}: typing into focused password field '{}'",
                                pw.name
                            )),
                            matched_rule: Some("password_field".to_string()),
                            action_index: Some(idx),
                            preview_target: Some(pw.bounds),
                        };
                    }
                }
                ActionOp::Key { combo } => {
                    if let Some(reason) = self.check_risky_key_combo(
                        combo,
                        in_terminal,
                        in_chat_mail,
                        risky_dialog.is_some(),
                    ) {
                        return PolicyVerdict {
                            risk_level: RiskLevel::High,
                            requires_confirmation: true,
                            reason: Some(format!("step {idx}: {reason}")),
                            matched_rule: Some(format!("key:{combo}")),
                            action_index: Some(idx),
                            preview_target: active_window.map(|w| w.bounds),
                        };
                    }
                }
                ActionOp::LaunchApp { command, args, .. } => {
                    let full_cmd = if args.is_empty() {
                        command.clone()
                    } else {
                        format!("{command} {}", args.join(" "))
                    };
                    if let Some(rule) = self.match_command(&full_cmd) {
                        return PolicyVerdict {
                            risk_level: RiskLevel::High,
                            requires_confirmation: true,
                            reason: Some(format!(
                                "step {idx}: launching app matches dangerous command pattern"
                            )),
                            matched_rule: Some(format!("launch:{rule}")),
                            action_index: Some(idx),
                            preview_target: None,
                        };
                    }
                    let cmd_base = std::path::Path::new(command)
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or(command.as_str());
                    if self.is_secret_app(cmd_base, &full_cmd) {
                        return PolicyVerdict {
                            risk_level: RiskLevel::Blocked,
                            requires_confirmation: true,
                            reason: Some(format!(
                                "step {idx}: launching password/secret manager '{cmd_base}' is blocked"
                            )),
                            matched_rule: Some(format!("secret_app:{cmd_base}")),
                            action_index: Some(idx),
                            preview_target: None,
                        };
                    }
                    if is_shell_or_interpreter(cmd_base) {
                        return PolicyVerdict {
                            risk_level: RiskLevel::High,
                            requires_confirmation: true,
                            reason: Some(format!(
                                "step {idx}: launching shell/interpreter '{cmd_base}' requires confirmation"
                            )),
                            matched_rule: Some(format!("shell_launch:{cmd_base}")),
                            action_index: Some(idx),
                            preview_target: None,
                        };
                    }
                    if self.is_protected_window(cmd_base) {
                        return PolicyVerdict {
                            risk_level: RiskLevel::High,
                            requires_confirmation: true,
                            reason: Some(format!(
                                "step {idx}: launching protected credential/auth app '{cmd_base}'"
                            )),
                            matched_rule: Some(format!("protected_window:{cmd_base}")),
                            action_index: Some(idx),
                            preview_target: None,
                        };
                    }
                    if self.cfg.acting_policy == ActingPolicy::AskPerApp && !cmd_base.is_empty() {
                        let app_key = cmd_base.to_ascii_lowercase();
                        if !self.session_allowed_apps.contains(&app_key) {
                            return PolicyVerdict {
                                risk_level: RiskLevel::Medium,
                                requires_confirmation: true,
                                reason: Some(format!(
                                    "step {idx}: acting_policy is ask_per_app: approve launching '{cmd_base}'"
                                )),
                                matched_rule: Some(format!("ask_per_app:{app_key}")),
                                action_index: Some(idx),
                                preview_target: None,
                            };
                        }
                    }
                    // Update simulated active context for subsequent steps in `[LaunchApp, WaitSettled, TypeText]`.
                    active_window = None;
                    active_class = cmd_base.to_string();
                    in_terminal = self.is_terminal_class(&active_class);
                    in_chat_mail = self.is_chat_mail_class(&active_class);
                    in_code_editor = self.is_code_editor_class(&active_class);
                }
                ActionOp::Click { target, .. }
                | ActionOp::DoubleClick { target }
                | ActionOp::TripleClick { target }
                | ActionOp::RightClick { target }
                | ActionOp::SetSwitch { target, .. } => {
                    // Worst-case evaluation across ALL matching candidates for Query targets, AND
                    // always run `check_query_target_risk` on the query text itself!
                    if let ActionTarget::Query {
                        role,
                        name_contains,
                        ..
                    } = target
                    {
                        if let Some(v) = self.check_query_target_risk(
                            idx,
                            role.as_ref(),
                            name_contains,
                            risky_dialog,
                            in_chat_mail,
                        ) {
                            return v;
                        }
                        let needle = name_contains.to_ascii_lowercase();
                        for cand in elements.iter().filter(|n| {
                            role.as_ref().map_or(true, |r| *r == n.role)
                                && n.name.to_ascii_lowercase().contains(&needle)
                        }) {
                            if let Some(v) = self.check_target_window_risk(idx, cand, windows) {
                                return v;
                            }
                            if let Some(v) =
                                self.check_node_risk(idx, cand, risky_dialog, in_chat_mail)
                            {
                                return v;
                            }
                        }
                    } else if let Some(node) = resolve_node_for_policy(target, elements) {
                        if let Some(v) = self.check_target_window_risk(idx, node, windows) {
                            return v;
                        }
                        if let Some(wid) = node.window_id {
                            if let Some(win) = windows.iter().find(|w| w.id == wid) {
                                active_window = Some(win);
                                active_class = win.app_class.clone();
                                in_terminal = self.is_terminal_class(&active_class);
                                in_chat_mail = self.is_chat_mail_class(&active_class);
                                in_code_editor = self.is_code_editor_class(&active_class);
                            }
                        }
                        if let Some(v) = self.check_node_risk(idx, node, risky_dialog, in_chat_mail)
                        {
                            return v;
                        }
                    }
                }
                ActionOp::ChooseMenu { command } => {
                    if let Some(rule) = self.match_label(command) {
                        return PolicyVerdict {
                            risk_level: RiskLevel::High,
                            requires_confirmation: true,
                            reason: Some(format!(
                                "step {idx}: menu command '{command}' matches high-risk rule"
                            )),
                            matched_rule: Some(format!("label:{rule}")),
                            action_index: Some(idx),
                            preview_target: None,
                        };
                    }
                }
                ActionOp::A11yAction { element_id, .. } => {
                    if let Some(node) = elements.iter().find(|n| n.id == *element_id) {
                        if let Some(v) = self.check_target_window_risk(idx, node, windows) {
                            return v;
                        }
                        if let Some(v) = self.check_node_risk(idx, node, risky_dialog, in_chat_mail)
                        {
                            return v;
                        }
                    }
                }
                ActionOp::FocusWindow {
                    window_id,
                    title_contains,
                } => {
                    let matched_win = if let Some(wid) = window_id {
                        windows.iter().find(|w| w.id == *wid)
                    } else if let Some(needle) = title_contains {
                        let nl = needle.to_ascii_lowercase();
                        if self.is_secret_app(&nl, &nl) {
                            return PolicyVerdict {
                                risk_level: RiskLevel::Blocked,
                                requires_confirmation: true,
                                reason: Some(format!(
                                    "step {idx}: focusing password/secret manager matching '{needle}' is blocked"
                                )),
                                matched_rule: Some(format!("secret_app:{needle}")),
                                action_index: Some(idx),
                                preview_target: None,
                            };
                        }
                        if self.is_protected_window(&nl) {
                            return PolicyVerdict {
                                risk_level: RiskLevel::High,
                                requires_confirmation: true,
                                reason: Some(format!(
                                    "step {idx}: focusing protected window matching '{needle}'"
                                )),
                                matched_rule: Some(format!("protected_window:{needle}")),
                                action_index: Some(idx),
                                preview_target: None,
                            };
                        }
                        windows.iter().find(|w| {
                            w.title.to_ascii_lowercase().contains(&nl)
                                || w.app_class.to_ascii_lowercase().contains(&nl)
                        })
                    } else {
                        None
                    };
                    if let Some(win) = matched_win {
                        if self.is_secret_app(&win.app_class, &win.title) {
                            return PolicyVerdict {
                                risk_level: RiskLevel::Blocked,
                                requires_confirmation: true,
                                reason: Some(format!(
                                    "step {idx}: focusing password/secret manager '{}' ({}) is blocked",
                                    win.title, win.app_class
                                )),
                                matched_rule: Some(format!("secret_app:{}", win.app_class)),
                                action_index: Some(idx),
                                preview_target: Some(win.bounds),
                            };
                        }
                        if self.is_protected_window(&win.app_class) {
                            return PolicyVerdict {
                                risk_level: RiskLevel::High,
                                requires_confirmation: true,
                                reason: Some(format!(
                                    "step {idx}: focusing protected window '{}' ({})",
                                    win.title, win.app_class
                                )),
                                matched_rule: Some(format!("protected_window:{}", win.app_class)),
                                action_index: Some(idx),
                                preview_target: Some(win.bounds),
                            };
                        }
                        // Update simulated active context for all subsequent steps in this batch!
                        active_window = Some(win);
                        active_class = win.app_class.clone();
                        in_terminal = self.is_terminal_class(&active_class);
                        in_chat_mail = self.is_chat_mail_class(&active_class);
                        in_code_editor = self.is_code_editor_class(&active_class);
                        if self.cfg.acting_policy == ActingPolicy::AskPerApp
                            && !active_class.is_empty()
                        {
                            let app_key = active_class.to_ascii_lowercase();
                            if !self.session_allowed_apps.contains(&app_key) {
                                return PolicyVerdict {
                                    risk_level: RiskLevel::Medium,
                                    requires_confirmation: true,
                                    reason: Some(format!(
                                        "step {idx}: acting_policy is ask_per_app: approve acting in '{active_class}'"
                                    )),
                                    matched_rule: Some(format!("ask_per_app:{app_key}")),
                                    action_index: Some(idx),
                                    preview_target: Some(win.bounds),
                                };
                            }
                        }
                    }
                }
                _ => {}
            }
        }

        let _ = mode;
        PolicyVerdict {
            risk_level: RiskLevel::Low,
            requires_confirmation: false,
            reason: None,
            matched_rule: None,
            action_index: None,
            preview_target: None,
        }
    }

    fn check_target_window_risk(
        &self,
        idx: usize,
        node: &UiNode,
        windows: &[WindowInfo],
    ) -> Option<PolicyVerdict> {
        let wid = node.window_id?;
        let win = windows.iter().find(|w| w.id == wid)?;
        if self.is_secret_app(&win.app_class, &win.title) {
            return Some(PolicyVerdict {
                risk_level: RiskLevel::Blocked,
                requires_confirmation: true,
                reason: Some(format!(
                    "step {idx}: target '{}' belongs to password/secret manager '{}' ({})",
                    node.name, win.title, win.app_class
                )),
                matched_rule: Some(format!("secret_app:{}", win.app_class)),
                action_index: Some(idx),
                preview_target: Some(node.bounds),
            });
        }
        if self.is_protected_window(&win.app_class) {
            return Some(PolicyVerdict {
                risk_level: RiskLevel::High,
                requires_confirmation: true,
                reason: Some(format!(
                    "step {idx}: target '{}' belongs to protected credential/auth window '{}' ({})",
                    node.name, win.title, win.app_class
                )),
                matched_rule: Some(format!("protected_window:{}", win.app_class)),
                action_index: Some(idx),
                preview_target: Some(node.bounds),
            });
        }
        if self.cfg.acting_policy == ActingPolicy::AskPerApp && !win.app_class.is_empty() {
            let app_key = win.app_class.to_ascii_lowercase();
            if !self.session_allowed_apps.contains(&app_key) {
                return Some(PolicyVerdict {
                    risk_level: RiskLevel::Medium,
                    requires_confirmation: true,
                    reason: Some(format!(
                        "step {idx}: acting_policy is ask_per_app: approve acting in '{}'",
                        win.app_class
                    )),
                    matched_rule: Some(format!("ask_per_app:{app_key}")),
                    action_index: Some(idx),
                    preview_target: Some(node.bounds),
                });
            }
        }
        None
    }

    fn check_node_risk(
        &self,
        idx: usize,
        node: &UiNode,
        active_risky_dialog: Option<&str>,
        in_chat_mail: bool,
    ) -> Option<PolicyVerdict> {
        if node.role == UiRole::PasswordField {
            return Some(PolicyVerdict {
                risk_level: RiskLevel::High,
                requires_confirmation: true,
                reason: Some(format!(
                    "step {idx}: interacting with password field '{}'",
                    node.name
                )),
                matched_rule: Some("password_field".to_string()),
                action_index: Some(idx),
                preview_target: Some(node.bounds),
            });
        }
        if in_chat_mail && is_chat_send_label(&node.name) {
            return Some(PolicyVerdict {
                risk_level: RiskLevel::High,
                requires_confirmation: true,
                reason: Some(format!(
                    "step {idx}: clicking '{}' sends a message/email",
                    node.name
                )),
                matched_rule: Some("chat_send_button".to_string()),
                action_index: Some(idx),
                preview_target: Some(node.bounds),
            });
        }
        if let Some(rule) = self.match_label(&node.name) {
            return Some(PolicyVerdict {
                risk_level: RiskLevel::High,
                requires_confirmation: true,
                reason: Some(format!(
                    "step {idx}: target '{}' matches destructive/payment/send rule",
                    node.name
                )),
                matched_rule: Some(format!("label:{rule}")),
                action_index: Some(idx),
                preview_target: Some(node.bounds),
            });
        }
        // Skyfall `givesPermission`: buttons that grant permissions ("Allow", "Authorize", "Trust")
        if matches!(
            node.role,
            UiRole::Button | UiRole::MenuItem | UiRole::Link
        ) && !is_refusal_label(&node.name)
        {
            if let Some(rule) = self.match_permission_label(&node.name) {
                return Some(PolicyVerdict {
                    risk_level: RiskLevel::High,
                    requires_confirmation: true,
                    reason: Some(format!(
                        "step {idx}: target '{}' grants a permission or approval",
                        node.name
                    )),
                    matched_rule: Some(format!("permission:{rule}")),
                    action_index: Some(idx),
                    preview_target: Some(node.bounds),
                });
            }
        }
        // Skyfall `agreesToRiskyDialog`: clicking "OK"/"Yes"/"Don't Save" inside a destructive dialog!
        let node_dialog_risk = node
            .dialog_context
            .as_deref()
            .and_then(|d| self.match_dialog_risk(d))
            .or(active_risky_dialog);
        if node.role == UiRole::Button {
            if let Some(rule) = node_dialog_risk {
                if !is_safe_cancel_label(&node.name) {
                    return Some(PolicyVerdict {
                        risk_level: RiskLevel::High,
                        requires_confirmation: true,
                        reason: Some(format!(
                            "step {idx}: clicking '{}' agrees to a high-risk confirmation dialog",
                            node.name
                        )),
                        matched_rule: Some(format!("risky_dialog:{rule}")),
                        action_index: Some(idx),
                        preview_target: Some(node.bounds),
                    });
                }
            }
        }
        None
    }

    fn check_query_target_risk(
        &self,
        idx: usize,
        role: Option<&UiRole>,
        name_contains: &str,
        active_risky_dialog: Option<&str>,
        in_chat_mail: bool,
    ) -> Option<PolicyVerdict> {
        if role == Some(&UiRole::PasswordField) {
            return Some(PolicyVerdict {
                risk_level: RiskLevel::High,
                requires_confirmation: true,
                reason: Some(format!(
                    "step {idx}: interacting with password field query '{name_contains}'"
                )),
                matched_rule: Some("password_field".to_string()),
                action_index: Some(idx),
                preview_target: None,
            });
        }
        if in_chat_mail && is_chat_send_label(name_contains) {
            return Some(PolicyVerdict {
                risk_level: RiskLevel::High,
                requires_confirmation: true,
                reason: Some(format!(
                    "step {idx}: query '{name_contains}' sends a message/email"
                )),
                matched_rule: Some("chat_send_button".to_string()),
                action_index: Some(idx),
                preview_target: None,
            });
        }
        if let Some(rule) = self.match_label(name_contains) {
            return Some(PolicyVerdict {
                risk_level: RiskLevel::High,
                requires_confirmation: true,
                reason: Some(format!(
                    "step {idx}: query '{name_contains}' matches destructive/payment/send rule"
                )),
                matched_rule: Some(format!("label:{rule}")),
                action_index: Some(idx),
                preview_target: None,
            });
        }
        if !is_refusal_label(name_contains) {
            if let Some(rule) = self.match_permission_label(name_contains) {
                return Some(PolicyVerdict {
                    risk_level: RiskLevel::High,
                    requires_confirmation: true,
                    reason: Some(format!(
                        "step {idx}: query '{name_contains}' grants a permission or approval"
                    )),
                    matched_rule: Some(format!("permission:{rule}")),
                    action_index: Some(idx),
                    preview_target: None,
                });
            }
        }
        if let Some(rule) = active_risky_dialog {
            if !is_safe_cancel_label(name_contains) {
                return Some(PolicyVerdict {
                    risk_level: RiskLevel::High,
                    requires_confirmation: true,
                    reason: Some(format!(
                        "step {idx}: query '{name_contains}' agrees to a high-risk confirmation dialog"
                    )),
                    matched_rule: Some(format!("risky_dialog:{rule}")),
                    action_index: Some(idx),
                    preview_target: None,
                });
            }
        }
        None
    }

    fn check_risky_key_combo(
        &self,
        combo: &str,
        in_terminal: bool,
        in_chat_mail: bool,
        in_risky_dialog: bool,
    ) -> Option<String> {
        let norm = normalize_key_combo(combo)?;
        let key = norm.key.as_str();

        if norm.ctrl && key == "q" {
            return Some("Ctrl+q quits the entire application".into());
        }
        if norm.alt && key == "f4" {
            return Some("Alt+F4 closes the active window".into());
        }
        if norm.shift && key == "delete" {
            return Some("Shift+Delete permanently deletes without Trash".into());
        }
        if self.cfg.block_app_escape_keys
            && ((norm.alt && key == "tab") || (norm.super_key && key == "space"))
        {
            return Some(format!(
                "'{combo}' leaves the active app; use focus_window instead"
            ));
        }
        if in_risky_dialog && matches!(key, "return" | "space") {
            return Some(format!("pressing '{combo}' confirms a high-risk dialog"));
        }
        if in_terminal && (key == "return" || (norm.ctrl && matches!(key, "m" | "j"))) {
            return Some(format!(
                "pressing '{combo}' executes a command in the active terminal"
            ));
        }
        if in_chat_mail && key == "return" {
            return Some(format!(
                "pressing '{combo}' sends a message/email in chat/mail app"
            ));
        }
        None
    }

    /// Policy gate for window management commands (`skydive_windows` and `InstantResolution::WindowState`).
    pub fn preflight_window_op(
        &mut self,
        mode: SessionMode,
        op_key: &str,
        windows: &[WindowInfo],
        target_window: Option<&WindowInfo>,
        is_close: bool,
        approval_token: Option<&str>,
    ) -> Result<PolicyVerdict, SkydiveError> {
        self.prune_expired();

        if let Some(prompt_win) = self.visible_system_prompt(windows) {
            return Err(SkydiveError::PolicyBlocked(format!(
                "system authentication/permission prompt '{}' ({}) is visible on screen; only the user may answer it",
                prompt_win.title, prompt_win.app_class
            )));
        }

        if self.cfg.acting_policy == ActingPolicy::ShowOnly {
            return Err(SkydiveError::PolicyBlocked(
                "acting_policy is set to show_only (preview mode)".into(),
            ));
        }

        let mut verdict = PolicyVerdict {
            risk_level: RiskLevel::Low,
            requires_confirmation: false,
            reason: None,
            matched_rule: None,
            action_index: Some(0),
            preview_target: target_window.map(|w| w.bounds),
        };

        if let Some(win) = target_window {
            if self.is_secret_app(&win.app_class, &win.title) {
                return Err(SkydiveError::PolicyBlocked(format!(
                    "window operation '{op_key}' targets password/secret manager '{}' ({})",
                    win.title, win.app_class
                )));
            }
            if self.is_protected_window(&win.app_class) {
                verdict.risk_level = RiskLevel::High;
                verdict.requires_confirmation = true;
                verdict.reason = Some(format!(
                    "window operation '{op_key}' targets protected window '{}' ({})",
                    win.title, win.app_class
                ));
                verdict.matched_rule = Some(format!("protected_window:{}", win.app_class));
            }
        }

        if !verdict.requires_confirmation && is_close && self.cfg.acting_policy != ActingPolicy::NeverAsk {
            verdict.risk_level = RiskLevel::High;
            verdict.requires_confirmation = true;
            verdict.reason = Some(format!(
                "closing window{} may discard unsaved work",
                target_window
                    .map(|w| format!(" '{}' ({})", w.title, w.app_class))
                    .unwrap_or_default()
            ));
            verdict.matched_rule = Some("window_close".into());
        }

        if !verdict.requires_confirmation {
            return Ok(verdict);
        }

        let mut hasher = Sha256::new();
        hasher.update(format!("winop|{mode:?}|{op_key}").as_bytes());
        let batch_hash = format!("{:x}", hasher.finalize());

        if let Some(tok) = approval_token {
            let now = now_ms();
            let entry = self.tokens.remove(tok).ok_or_else(|| {
                SkydiveError::InvalidApprovalToken("token unknown, expired, or already used".into())
            })?;
            if entry.expires_at_ms < now {
                return Err(SkydiveError::InvalidApprovalToken("token expired".into()));
            }
            if entry.batch_hash != batch_hash {
                return Err(SkydiveError::InvalidApprovalToken(
                    "token does not match this window operation".into(),
                ));
            }
            return Ok(verdict);
        }

        let token = Uuid::new_v4().to_string();
        let expires_at_ms = now_ms() + self.cfg.approval_ttl_secs * 1000;
        self.tokens.insert(
            token.clone(),
            IssuedToken {
                batch_hash,
                expires_at_ms,
                app_to_approve: None,
            },
        );
        Err(SkydiveError::ConfirmationRequired(ConfirmationRequest {
            approval_token: token,
            risk_level: verdict.risk_level,
            reason: verdict
                .reason
                .unwrap_or_else(|| "window operation requires approval".into()),
            matched_rule: verdict.matched_rule.unwrap_or_else(|| "window_op".into()),
            action_index: 0,
            preview_target: verdict.preview_target,
            expires_at_ms,
        }))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn preflight_or_consume_token(
        &mut self,
        mode: SessionMode,
        actions: &[ActionOp],
        windows: &[WindowInfo],
        elements: &[UiNode],
        active_dialog_text: Option<&str>,
        approval_token: Option<&str>,
    ) -> Result<PolicyVerdict, SkydiveError> {
        self.prune_expired();
        let verdict = self.evaluate_batch(mode, actions, windows, elements, active_dialog_text);
        if !verdict.requires_confirmation {
            return Ok(verdict);
        }
        if verdict.risk_level == RiskLevel::Blocked {
            return Err(SkydiveError::PolicyBlocked(
                verdict
                    .reason
                    .unwrap_or_else(|| "blocked by safety policy".into()),
            ));
        }

        let batch_hash = Self::compute_batch_hash(mode, actions);
        if let Some(tok) = approval_token {
            let now = now_ms();
            let entry = self.tokens.remove(tok).ok_or_else(|| {
                SkydiveError::InvalidApprovalToken("token unknown, expired, or already used".into())
            })?;
            if entry.expires_at_ms < now {
                return Err(SkydiveError::InvalidApprovalToken("token expired".into()));
            }
            if entry.batch_hash != batch_hash {
                return Err(SkydiveError::InvalidApprovalToken(
                    "token does not match this action batch".into(),
                ));
            }
            if let Some(app_key) = entry.app_to_approve {
                self.session_allowed_apps.insert(app_key);
                // Re-evaluate after granting per-app approval in case the batch ALSO has a
                // high-risk action (e.g. rm -rf / password field) that needs explicit approval!
                let recheck =
                    self.evaluate_batch(mode, actions, windows, elements, active_dialog_text);
                if recheck.requires_confirmation {
                    let token = Uuid::new_v4().to_string();
                    let expires_at_ms = now_ms() + self.cfg.approval_ttl_secs * 1000;
                    self.tokens.insert(
                        token.clone(),
                        IssuedToken {
                            batch_hash,
                            expires_at_ms,
                            app_to_approve: None,
                        },
                    );
                    return Err(SkydiveError::ConfirmationRequired(ConfirmationRequest {
                        approval_token: token,
                        risk_level: recheck.risk_level,
                        reason: recheck
                            .reason
                            .unwrap_or_else(|| "high-risk action requires approval".into()),
                        matched_rule: recheck.matched_rule.unwrap_or_else(|| "policy".into()),
                        action_index: recheck.action_index.unwrap_or(0),
                        preview_target: recheck.preview_target,
                        expires_at_ms,
                    }));
                }
            }
            return Ok(verdict);
        }

        let app_to_approve = verdict
            .matched_rule
            .as_deref()
            .and_then(|r| r.strip_prefix("ask_per_app:"))
            .map(|s| s.to_string());

        let token = Uuid::new_v4().to_string();
        let expires_at_ms = now_ms() + self.cfg.approval_ttl_secs * 1000;
        self.tokens.insert(
            token.clone(),
            IssuedToken {
                batch_hash,
                expires_at_ms,
                app_to_approve,
            },
        );
        Err(SkydiveError::ConfirmationRequired(ConfirmationRequest {
            approval_token: token,
            risk_level: verdict.risk_level,
            reason: verdict
                .reason
                .unwrap_or_else(|| "high-risk action requires approval".into()),
            matched_rule: verdict.matched_rule.unwrap_or_else(|| "policy".into()),
            action_index: verdict.action_index.unwrap_or(0),
            preview_target: verdict.preview_target,
            expires_at_ms,
        }))
    }

    fn is_protected_window(&self, app_class: &str) -> bool {
        let lower = app_class.to_ascii_lowercase();
        self.cfg
            .protected_window_classes
            .iter()
            .any(|p| lower.contains(&p.to_ascii_lowercase()))
    }

    fn is_system_prompt_class(&self, app_class: &str) -> bool {
        let lower = app_class.to_ascii_lowercase();
        self.cfg
            .system_prompt_classes
            .iter()
            .any(|p| lower.contains(&p.to_ascii_lowercase()))
    }

    fn is_terminal_class(&self, app_class: &str) -> bool {
        let lower = app_class.to_ascii_lowercase();
        self.cfg
            .terminal_classes
            .iter()
            .any(|p| lower.contains(&p.to_ascii_lowercase()))
    }

    fn is_chat_mail_class(&self, app_class: &str) -> bool {
        let lower = app_class.to_ascii_lowercase();
        self.cfg
            .chat_mail_classes
            .iter()
            .any(|p| lower.contains(&p.to_ascii_lowercase()))
    }

    fn is_code_editor_class(&self, app_class: &str) -> bool {
        let lower = app_class.to_ascii_lowercase();
        self.cfg
            .code_editor_classes
            .iter()
            .any(|p| lower.contains(&p.to_ascii_lowercase()))
    }

    fn match_command(&self, text: &str) -> Option<&str> {
        for (pat, re) in &self.command_regexes {
            if re.is_match(text) {
                return Some(pat.as_str());
            }
        }
        None
    }

    fn match_label(&self, text: &str) -> Option<&str> {
        for (pat, re) in &self.label_regexes {
            if re.is_match(text) {
                return Some(pat.as_str());
            }
        }
        None
    }

    fn match_permission_label(&self, text: &str) -> Option<&str> {
        let trimmed = text.trim();
        if trimmed.split_whitespace().count() > 6 {
            return None;
        }
        for (pat, re) in &self.permission_regexes {
            if re.is_match(trimmed) {
                return Some(pat.as_str());
            }
        }
        None
    }

    fn match_dialog_risk(&self, text: &str) -> Option<&str> {
        for (pat, re) in &self.dialog_risk_regexes {
            if re.is_match(text) {
                return Some(pat.as_str());
            }
        }
        None
    }

    fn prune_expired(&mut self) {
        let now = now_ms();
        self.tokens.retain(|_, v| v.expires_at_ms >= now);
    }
}

fn is_chat_send_label(label: &str) -> bool {
    let l = label.trim().to_ascii_lowercase();
    matches!(l.as_str(), "send" | "发送" | "发消息" | "提交发送")
}

fn is_shell_or_interpreter(cmd_base: &str) -> bool {
    let lower = cmd_base.trim().to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "sh" | "bash"
            | "zsh"
            | "fish"
            | "dash"
            | "ksh"
            | "csh"
            | "tcsh"
            | "python"
            | "python3"
            | "perl"
            | "ruby"
            | "node"
            | "deno"
            | "bun"
            | "php"
            | "lua"
            | "env"
            | "sudo"
            | "pkexec"
            | "su"
            | "xargs"
    ) || lower.starts_with("python3.")
}

fn is_refusal_label(label: &str) -> bool {
    let l = label.trim().to_ascii_lowercase();
    l.starts_with("don't")
        || l.starts_with("dont")
        || l.starts_with("do not")
        || l.starts_with("deny")
        || l.starts_with("reject")
        || l.starts_with("decline")
        || l.starts_with("not now")
        || l.starts_with("cancel")
        || label.contains("拒绝")
        || label.contains("不允许")
        || label.contains("取消")
}

fn is_safe_cancel_label(label: &str) -> bool {
    let l = label.trim().to_ascii_lowercase();
    matches!(
        l.as_str(),
        "cancel" | "no" | "back" | "close" | "dismiss" | "keep" | "not now" | "取消" | "否" | "关闭" | "返回"
    )
}

fn resolve_node_for_policy<'a>(target: &ActionTarget, elements: &'a [UiNode]) -> Option<&'a UiNode> {
    match target {
        ActionTarget::ElementId { element_id } => elements.iter().find(|n| n.id == *element_id),
        ActionTarget::Query {
            role,
            name_contains,
            ..
        } => {
            let needle = name_contains.to_ascii_lowercase();
            elements.iter().find(|n| {
                role.as_ref().map_or(true, |r| *r == n.role)
                    && n.name.to_ascii_lowercase().contains(&needle)
            })
        }
        ActionTarget::Point { x, y } => {
            let pt = skydive_core::Point { x: *x, y: *y };
            elements
                .iter()
                .filter(|n| n.is_actionable() && n.bounds.contains(pt))
                .min_by_key(|n| n.bounds.width as u64 * n.bounds.height as u64)
        }
    }
}

fn resolve_preview_rect(target: &ActionTarget, elements: &[UiNode]) -> Option<Rect> {
    match target {
        ActionTarget::Point { x, y } => Some(Rect {
            x: x - 16,
            y: y - 16,
            width: 32,
            height: 32,
        }),
        _ => resolve_node_for_policy(target, elements).map(|n| n.bounds),
    }
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Append-only rotating JSONL audit log (10 MiB max per file, 3 rotated backups).
/// Uses a persistent 0600 `O_NOFOLLOW` file handle inside a 0700 directory and tail-seeks
/// instead of reading 10 MiB into RAM.
pub struct AuditLogger {
    path: PathBuf,
    max_bytes: u64,
    handle: StdMutex<Option<File>>,
}

impl AuditLogger {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            max_bytes: 10 * 1024 * 1024,
            handle: StdMutex::new(None),
        }
    }

    fn open_private_append(&self) -> std::io::Result<File> {
        if let Some(parent) = self.path.parent() {
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                if fs::symlink_metadata(parent).is_err() {
                    let _ = fs::DirBuilder::new()
                        .recursive(true)
                        .mode(0o700)
                        .create(parent);
                }
            }
            #[cfg(not(unix))]
            {
                let _ = fs::create_dir_all(parent);
            }
        }
        let mut opts = OpenOptions::new();
        opts.create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        }
        opts.open(&self.path)
    }

    pub fn log(
        &self,
        event: &str,
        mode: Option<SessionMode>,
        risk_level: Option<RiskLevel>,
        detail: serde_json::Value,
    ) {
        let entry = AuditEntry {
            timestamp_utc: Utc::now().to_rfc3339(),
            event: event.to_string(),
            mode,
            risk_level,
            detail,
        };
        let Ok(line) = serde_json::to_string(&entry) else {
            return;
        };
        let Ok(mut guard) = self.handle.lock() else {
            return;
        };
        if let Some(ref f) = *guard {
            if f.metadata().map(|m| m.len() >= self.max_bytes).unwrap_or(false) {
                *guard = None;
                self.rotate_files();
            }
        } else if fs::symlink_metadata(&self.path)
            .map(|m| m.len() >= self.max_bytes)
            .unwrap_or(false)
        {
            self.rotate_files();
        }
        if guard.is_none() {
            if let Ok(f) = self.open_private_append() {
                *guard = Some(f);
            }
        }
        if let Some(ref mut f) = *guard {
            if writeln!(f, "{line}").is_err() {
                *guard = None;
            }
        }
    }

    pub fn tail(&self, limit: usize) -> Vec<AuditEntry> {
        let Ok(mut f) = File::open(&self.path) else {
            return Vec::new();
        };
        let len = f.metadata().map(|m| m.len()).unwrap_or(0);
        if len == 0 {
            return Vec::new();
        }
        // Read at most the trailing 256 KiB instead of loading up to 10 MiB into memory!
        let window = 256 * 1024u64;
        let start_pos = len.saturating_sub(window);
        if f.seek(SeekFrom::Start(start_pos)).is_err() {
            return Vec::new();
        }
        let mut buf = String::new();
        if f.read_to_string(&mut buf).is_err() {
            return Vec::new();
        }
        let mut lines: Vec<&str> = buf.lines().collect();
        if start_pos > 0 && !lines.is_empty() {
            // Drop potentially partial first line when seeking into the middle of the file.
            lines.remove(0);
        }
        let start = lines.len().saturating_sub(limit);
        lines[start..]
            .iter()
            .filter_map(|l| serde_json::from_str::<AuditEntry>(l).ok())
            .collect()
    }

    fn rotate_files(&self) {
        for i in (1..=2).rev() {
            let src = PathBuf::from(format!("{}.{}", self.path.display(), i));
            let dst = PathBuf::from(format!("{}.{}", self.path.display(), i + 1));
            if src.exists() {
                let _ = fs::rename(&src, &dst);
            }
        }
        let dst1 = PathBuf::from(format!("{}.1", self.path.display()));
        let _ = fs::rename(&self.path, dst1);
    }
}
