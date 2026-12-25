use serde::{Deserialize, Serialize};
use std::collections::HashMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionMode {
    MainDesktop,
    Sandbox,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TargetSelector {
    #[default]
    Auto,
    Main,
    Sandbox,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IsolationHint {
    #[default]
    Auto,
    Shared,
    Isolated,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionState {
    Idle,
    Running,
    WaitingApproval,
    EmergencyStopped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CursorStyle {
    #[default]
    Tag,
    Ring,
    Glow,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActingPolicy {
    /// Ask before acting in an app not yet allowed for this session.
    AskPerApp,
    /// Render guidance/cursor preview only; never inject mutating events.
    ShowOnly,
    /// Act in all non-protected apps; risky actions always confirm.
    #[default]
    Always,
    /// Skip routine confirmations (system auth prompts & blocked rules still hold).
    NeverAsk,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Point {
    pub x: i32,
    pub y: i32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl Rect {
    pub fn center(&self) -> Point {
        Point {
            x: self.x + (self.width as i32) / 2,
            y: self.y + (self.height as i32) / 2,
        }
    }

    pub fn is_non_empty(&self) -> bool {
        self.width > 0 && self.height > 0
    }

    pub fn contains(&self, pt: Point) -> bool {
        pt.x >= self.x
            && pt.y >= self.y
            && pt.x < self.x + self.width as i32
            && pt.y < self.y + self.height as i32
    }

    pub fn clamp_to(&self, bounds: Rect) -> Rect {
        let x0 = self.x.max(bounds.x);
        let y0 = self.y.max(bounds.y);
        let x1 = (self.x + self.width as i32).min(bounds.x + bounds.width as i32);
        let y1 = (self.y + self.height as i32).min(bounds.y + bounds.height as i32);
        Rect {
            x: x0,
            y: y0,
            width: (x1 - x0).max(0) as u32,
            height: (y1 - y0).max(0) as u32,
        }
    }

    pub fn union(&self, other: Rect) -> Rect {
        if !self.is_non_empty() {
            return other;
        }
        if !other.is_non_empty() {
            return *self;
        }
        let x0 = self.x.min(other.x);
        let y0 = self.y.min(other.y);
        let x1 = (self.x + self.width as i32).max(other.x + other.width as i32);
        let y1 = (self.y + self.height as i32).max(other.y + other.height as i32);
        Rect {
            x: x0,
            y: y0,
            width: (x1 - x0).max(0) as u32,
            height: (y1 - y0).max(0) as u32,
        }
    }

    pub fn expand(&self, pad: i32) -> Rect {
        if !self.is_non_empty() {
            return *self;
        }
        if pad >= 0 {
            let p = pad as u32;
            Rect {
                x: self.x.saturating_sub(pad),
                y: self.y.saturating_sub(pad),
                width: self.width.saturating_add(p.saturating_mul(2)),
                height: self.height.saturating_add(p.saturating_mul(2)),
            }
        } else {
            let shrink = pad.unsigned_abs();
            let twice = shrink.saturating_mul(2);
            if twice >= self.width || twice >= self.height {
                Rect::default()
            } else {
                Rect {
                    x: self.x.saturating_add(shrink as i32),
                    y: self.y.saturating_add(shrink as i32),
                    width: self.width - twice,
                    height: self.height - twice,
                }
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScreenGeometry {
    pub width: u32,
    pub height: u32,
    pub scale_factor: f32,
}

#[derive(Debug, Clone)]
pub struct RawFrame {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
    pub captured_at_ms: u64,
    pub dirty_rects: Vec<Rect>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WindowInfo {
    pub id: u64,
    pub title: String,
    pub app_class: String,
    pub pid: Option<u32>,
    pub bounds: Rect,
    pub focused: bool,
    pub minimized: bool,
    pub mode: SessionMode,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WindowStateOp {
    Minimize,
    Maximize,
    Restore,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UiRole {
    Button,
    TextField,
    PasswordField,
    Link,
    MenuItem,
    CheckBox,
    RadioButton,
    Tab,
    ListItem,
    ComboBox,
    Slider,
    Window,
    Panel,
    Other(String),
}

impl UiRole {
    pub fn is_interactive(&self) -> bool {
        matches!(
            self,
            UiRole::Button
                | UiRole::TextField
                | UiRole::PasswordField
                | UiRole::Link
                | UiRole::MenuItem
                | UiRole::CheckBox
                | UiRole::RadioButton
                | UiRole::Tab
                | UiRole::ListItem
                | UiRole::ComboBox
                | UiRole::Slider
        ) || matches!(self, UiRole::Other(s) if s == "ocr_text")
    }

    pub fn is_text_input(&self) -> bool {
        matches!(
            self,
            UiRole::TextField | UiRole::PasswordField | UiRole::ComboBox
        )
    }

    pub fn is_switch_like(&self) -> bool {
        matches!(self, UiRole::CheckBox | UiRole::RadioButton)
            || matches!(self, UiRole::Other(s) if s == "toggle_button" || s == "switch")
    }

    pub fn short_tag(&self) -> &str {
        match self {
            UiRole::Button => "btn",
            UiRole::TextField => "input",
            UiRole::PasswordField => "passwd",
            UiRole::Link => "link",
            UiRole::MenuItem => "menu",
            UiRole::CheckBox => "chk",
            UiRole::RadioButton => "radio",
            UiRole::Tab => "tab",
            UiRole::ListItem => "item",
            UiRole::ComboBox => "combo",
            UiRole::Slider => "slider",
            UiRole::Window => "win",
            UiRole::Panel => "panel",
            UiRole::Other(s) => s.as_str(),
        }
    }
}

fn is_false(v: &bool) -> bool {
    !*v
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UiNode {
    pub id: String,
    pub backend_ref: String,
    pub role: UiRole,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    pub bounds: Rect,
    pub enabled: bool,
    pub focused: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub actions: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_id: Option<u64>,
    /// Switch / checkbox / radio / toggle state when known (ported from Skyfall `Element.on`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checked: Option<bool>,
    /// Closed menu breadcrumb path (e.g. `["File", "Export As"]`); invoked via A11y action without opening menus.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub menu_path: Option<Vec<String>>,
    /// Message text of enclosing dialog/alert when this control sits inside a dialog.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dialog_context: Option<String>,
    /// Enclosing scroll viewport bounds (for in-view checks & scrolling).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scroll_bounds: Option<Rect>,
    /// Document-order static text item (used for Skyfall-style `window_text` reading; not numbered as clickable).
    #[serde(default, skip_serializing_if = "is_false")]
    pub is_static_text: bool,
    /// Document heading marker (rendered as `# Heading` in `window_text`).
    #[serde(default, skip_serializing_if = "is_false")]
    pub is_heading: bool,
}

impl UiNode {
    pub fn shown_name(&self) -> String {
        if let Some(path) = &self.menu_path {
            if !path.is_empty() {
                return format!("{} › {}", path.join(" › "), self.name);
            }
        }
        self.name.clone()
    }

    /// Unified actionability predicate shared across SoM drawing, VisionCache, and PolicyEngine.
    pub fn is_actionable(&self) -> bool {
        !self.is_static_text
            && !self.is_heading
            && (self.role.is_interactive() || !self.actions.is_empty())
    }
}

/// Normalized key combo shared by PolicyEngine and InputDriver so aliases like
/// `Control_R+q`, `Mod1+F4`, `Shift+KP_Delete`, or trailing `+` can never diverge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NormalizedKeyCombo {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub super_key: bool,
    pub key: String,
}

pub fn normalize_key_combo(combo: &str) -> Option<NormalizedKeyCombo> {
    let parts: Vec<String> = combo
        .split('+')
        .map(|p| p.trim().to_ascii_lowercase())
        .filter(|p| !p.is_empty())
        .collect();
    if parts.is_empty() {
        return None;
    }
    let mut ctrl = false;
    let mut alt = false;
    let mut shift = false;
    let mut super_key = false;
    let mut primary: Option<String> = None;

    for (idx, part) in parts.iter().enumerate() {
        let is_last = idx + 1 == parts.len();
        if !is_last {
            match part.as_str() {
                "ctrl" | "control" | "control_l" | "control_r" | "ctrl_l" | "ctrl_r"
                | "lctrl" | "rctrl" | "leftctrl" | "rightctrl" | "primary" => {
                    ctrl = true;
                    continue;
                }
                "alt" | "alt_l" | "alt_r" | "lalt" | "ralt" | "leftalt" | "rightalt"
                | "altgr" | "iso_level3_shift" | "mod1" | "option" => {
                    alt = true;
                    continue;
                }
                "shift" | "shift_l" | "shift_r" | "lshift" | "rshift" | "leftshift"
                | "rightshift" => {
                    shift = true;
                    continue;
                }
                "super" | "super_l" | "super_r" | "meta" | "meta_l" | "meta_r" | "cmd"
                | "command" | "win" | "win_l" | "win_r" | "mod4" => {
                    super_key = true;
                    continue;
                }
                _ => {}
            }
        }
        let canonical = match part.as_str() {
            "return" | "enter" | "kp_enter" | "cr" => "return".to_string(),
            "escape" | "esc" => "escape".to_string(),
            "space" | "spacebar" | " " => "space".to_string(),
            "delete" | "del" | "kp_delete" => "delete".to_string(),
            "backspace" | "bksp" => "backspace".to_string(),
            "tab" | "iso_left_tab" => {
                if part == "iso_left_tab" {
                    shift = true;
                }
                "tab".to_string()
            }
            other => other.to_string(),
        };
        primary = Some(canonical);
    }

    Some(NormalizedKeyCombo {
        ctrl,
        alt,
        shift,
        super_key,
        key: primary?,
    })
}

/// Rich accessibility snapshot returned by `A11yProvider::snapshot_rich`.
#[derive(Debug, Clone, Default)]
pub struct A11ySnapshot {
    pub nodes: Vec<UiNode>,
    pub closed_menus: Vec<UiNode>,
    pub dialog_text: Option<String>,
    pub page_loading: bool,
    pub cached: bool,
    pub walk_ms: f64,
    pub notification_count: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct A11yWalkBudget {
    pub max_nodes: usize,
    pub max_depth: usize,
    pub budget_ms: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct A11yFocusHint {
    pub active_window_pid: Option<u32>,
    pub active_window_title: Option<String>,
    pub active_window_class: Option<String>,
    pub screen_bounds: Option<Rect>,
    pub region: Option<Rect>,
    /// Bypass TreeFreshness cache and force a live walk.
    #[serde(default)]
    pub force_fresh: bool,
    /// Also read closed menu bar commands (Skyfall `ClosedMenus`).
    #[serde(default)]
    pub include_menus: bool,
    /// Include document static text & headings for Skyfall `WindowText` reading.
    #[serde(default)]
    pub include_text: bool,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct SettleOptions {
    pub window_id: Option<u64>,
    pub region: Option<Rect>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TypeInputMode {
    /// Default: clipboard-preserved paste (bypasses IME like fcitx5/ibus and prevents dropped chars).
    #[default]
    Auto,
    /// Explicit clipboard-preserved paste.
    Paste,
    /// Explicit per-keystroke injection (auto-deactivates fcitx5 while typing, useful for e.g. Chrome DevTools `allow pasting`).
    Keys,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ActionTarget {
    ElementId {
        element_id: String,
    },
    Query {
        #[serde(default)]
        role: Option<UiRole>,
        name_contains: String,
        /// Optional nearby row/card label to disambiguate controls sharing the same name (Skyfall `settleTwin`).
        #[serde(default)]
        near_text: Option<String>,
    },
    Point {
        x: i32,
        y: i32,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum MouseButton {
    #[default]
    Left,
    Right,
    Middle,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum ActionOp {
    Click {
        target: ActionTarget,
        #[serde(default)]
        button: MouseButton,
        #[serde(default = "default_true")]
        prefer_semantic: bool,
    },
    DoubleClick {
        target: ActionTarget,
    },
    TripleClick {
        target: ActionTarget,
    },
    RightClick {
        target: ActionTarget,
    },
    Hover {
        target: ActionTarget,
    },
    Drag {
        from: ActionTarget,
        to: ActionTarget,
        #[serde(default = "default_drag_ms")]
        duration_ms: u64,
    },
    /// Multi-stroke normalized polyline drag clamped strictly inside a target control (Skyfall `drag`).
    DrawLines {
        target: ActionTarget,
        lines: Vec<Vec<[f32; 2]>>,
        #[serde(default = "default_stroke_ms")]
        step_ms: u64,
    },
    Scroll {
        target: Option<ActionTarget>,
        #[serde(default)]
        dx: i32,
        #[serde(default)]
        dy: i32,
    },
    TypeText {
        text: String,
        #[serde(default)]
        target: Option<ActionTarget>,
        #[serde(default)]
        clear_first: bool,
        #[serde(default = "default_true")]
        prefer_semantic: bool,
        #[serde(default)]
        input_mode: TypeInputMode,
    },
    Key {
        combo: String,
    },
    FocusWindow {
        #[serde(default)]
        window_id: Option<u64>,
        #[serde(default)]
        title_contains: Option<String>,
    },
    LaunchApp {
        command: String,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default)]
        isolation_hint: IsolationHint,
    },
    /// Open an http/https URL safely in default or specified browser (Skyfall `open(url=...)`).
    OpenUrl {
        url: String,
        #[serde(default)]
        browser: Option<String>,
    },
    /// State-aware switch/checkbox setter: checks current `checked` state and clicks only when needed (Skyfall `Switches`).
    SetSwitch {
        target: ActionTarget,
        on: bool,
    },
    /// Invoke a closed menu bar command directly via AT-SPI2 without opening menus (Skyfall `ClosedMenus`).
    ChooseMenu {
        command: String,
    },
    WaitSettled {
        #[serde(default = "default_settle_quiet_ms")]
        quiet_ms: u64,
        #[serde(default = "default_settle_timeout_ms")]
        timeout_ms: u64,
        #[serde(default)]
        window_id: Option<u64>,
        #[serde(default)]
        region: Option<Rect>,
    },
    WaitForElement {
        #[serde(default)]
        role: Option<UiRole>,
        name_contains: String,
        #[serde(default = "default_wait_element_timeout_ms")]
        timeout_ms: u64,
    },
    A11yAction {
        element_id: String,
        action_name: String,
    },
}

fn default_true() -> bool {
    true
}
fn default_drag_ms() -> u64 {
    240
}
fn default_stroke_ms() -> u64 {
    12
}
fn default_settle_quiet_ms() -> u64 {
    180
}
fn default_settle_timeout_ms() -> u64 {
    2500
}
fn default_wait_element_timeout_ms() -> u64 {
    5000
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActionBatch {
    #[serde(default)]
    pub target: TargetSelector,
    #[serde(default)]
    pub isolation_hint: IsolationHint,
    pub actions: Vec<ActionOp>,
    #[serde(default)]
    pub approval_token: Option<String>,
    #[serde(default = "default_true")]
    pub return_screenshot: bool,
    #[serde(default = "default_true")]
    pub annotate: bool,
    #[serde(default)]
    pub image_format: Option<String>,
}

/// Natural-language instant-layer command request (Skyfall `act "<task>"` / `skydive_do`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DoTaskRequest {
    pub task: String,
    #[serde(default)]
    pub target: TargetSelector,
    #[serde(default)]
    pub approval_token: Option<String>,
    /// Preview only: resolve and render cursor/highlight without executing.
    #[serde(default)]
    pub preview_only: bool,
    #[serde(default)]
    pub return_screenshot: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DoTaskOutcome {
    pub matched: bool,
    pub stage: String,
    pub mode: SessionMode,
    pub summary: String,
    pub plan_ms: f64,
    pub total_ms: f64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub executed_steps: Vec<StepOutcome>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub front_window: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub undo_hint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observation: Option<ObservationPayload>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ObserveRegion {
    Full,
    ActiveWindow,
    Rect(Rect),
}

impl<'de> serde::Deserialize<'de> for ObserveRegion {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Helper {
            Tag(String),
            Wrapped { rect: Rect },
            Direct(Rect),
        }
        match Helper::deserialize(deserializer)? {
            Helper::Tag(s) => match s.as_str() {
                "full" => Ok(ObserveRegion::Full),
                "active_window" => Ok(ObserveRegion::ActiveWindow),
                other => Err(serde::de::Error::custom(format!(
                    "unknown observe region '{other}'"
                ))),
            },
            Helper::Wrapped { rect } | Helper::Direct(rect) => Ok(ObserveRegion::Rect(rect)),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ObserveRequest {
    #[serde(default)]
    pub target: TargetSelector,
    #[serde(default = "default_observe_region")]
    pub region: ObserveRegion,
    #[serde(default)]
    pub zoom_element: Option<String>,
    /// Target a specific running application by name/WM_CLASS (Skyfall `look(app=...)`).
    #[serde(default)]
    pub app: Option<String>,
    /// Filter `window_text` to lines matching all words (±2 context lines) + matching closed menu commands (Skyfall `look(find=...)`).
    #[serde(default)]
    pub find: Option<String>,
    /// Also walk closed menu bar commands (automatically enabled when `find` is set).
    #[serde(default)]
    pub include_menus: bool,
    /// Omit verbose `elements` array when `window_text` is present for ultra-low-token MCP responses.
    #[serde(default)]
    pub compact: bool,
    /// Return an incremental line diff (`window_text_diff`) against the previous observation of the same window.
    #[serde(default)]
    pub diff_from_last: bool,
    /// Bypass TreeFreshness cache and force a fresh AT-SPI2 walk.
    #[serde(default)]
    pub force_fresh: bool,
    #[serde(default = "default_true")]
    pub annotate: bool,
    #[serde(default = "default_true")]
    pub include_a11y: bool,
    #[serde(default = "default_true")]
    pub include_screenshot: bool,
    #[serde(default)]
    pub image_format: Option<String>,
}

fn default_observe_region() -> ObserveRegion {
    ObserveRegion::Full
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RgbaColor {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl RgbaColor {
    pub const CYAN: Self = Self {
        r: 14,
        g: 165,
        b: 233,
        a: 235,
    };
    pub const AMBER: Self = Self {
        r: 245,
        g: 158,
        b: 11,
        a: 240,
    };
    pub const RED: Self = Self {
        r: 239,
        g: 68,
        b: 68,
        a: 240,
    };
    pub const EMERALD: Self = Self {
        r: 16,
        g: 185,
        b: 129,
        a: 235,
    };
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToastLevel {
    Info,
    Warning,
    Danger,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum OverlayPrimitive {
    HighlightBox {
        rect: Rect,
        #[serde(default)]
        label: Option<String>,
        color: RgbaColor,
        #[serde(default)]
        pulse: bool,
    },
    Arrow {
        from: Point,
        to: Point,
        color: RgbaColor,
    },
    Callout {
        anchor: Point,
        title: String,
        body: String,
        color: RgbaColor,
    },
    Spotlight {
        cutout: Rect,
        #[serde(default = "default_dim_alpha")]
        dim_alpha: u8,
    },
    StepBadge {
        position: Point,
        step: u32,
        #[serde(default)]
        label: Option<String>,
        color: RgbaColor,
    },
    ClickRipple {
        center: Point,
        color: RgbaColor,
    },
    /// Skyfall-inspired gliding labeled agent cursor (Tag / Ring / Glow).
    AgentCursor {
        point: Point,
        label: String,
        #[serde(default)]
        style: CursorStyle,
        color: RgbaColor,
        #[serde(default = "default_true")]
        glide: bool,
    },
    StatusPill {
        state: SessionState,
        text: String,
    },
    Toast {
        text: String,
        level: ToastLevel,
        ttl_ms: u64,
    },
}

fn default_dim_alpha() -> u8 {
    120
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RiskLevel {
    Low,
    Medium,
    High,
    Blocked,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConfirmationRequest {
    pub approval_token: String,
    pub risk_level: RiskLevel,
    pub reason: String,
    pub matched_rule: String,
    pub action_index: usize,
    pub preview_target: Option<Rect>,
    pub expires_at_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PolicyVerdict {
    pub risk_level: RiskLevel,
    pub requires_confirmation: bool,
    pub reason: Option<String>,
    pub matched_rule: Option<String>,
    pub action_index: Option<usize>,
    pub preview_target: Option<Rect>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuditEntry {
    pub timestamp_utc: String,
    pub event: String,
    pub mode: Option<SessionMode>,
    pub risk_level: Option<RiskLevel>,
    pub detail: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct UserActivity {
    pub active: bool,
    pub last_physical_key_ms_ago: Option<u64>,
    pub last_physical_pointer_ms_ago: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DoctorCheck {
    pub name: String,
    pub ok: bool,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppEntry {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub localized_name: Option<String>,
    pub exec: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wm_class: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub keywords: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HealthReport {
    pub state: SessionState,
    pub active_default_mode: SessionMode,
    pub main_desktop_ready: bool,
    pub sandbox_running: bool,
    pub killswitch_armed: bool,
    pub cursor_isolated: Option<bool>,
    pub user_activity: UserActivity,
    pub main_windows_count: usize,
    pub sandbox_windows_count: usize,
    pub checks: Vec<DoctorCheck>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ObservationPayload {
    pub snapshot_id: String,
    pub mode: SessionMode,
    pub routing_reason: String,
    pub screen: ScreenGeometry,
    pub scale_to_image: f32,
    pub captured_region: Rect,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_width: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_height: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub screenshot_mime_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub screenshot_bytes: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub a11y_note: Option<String>,
    /// Skyfall-style compact top-to-bottom document & controls view (ideal for LLM consumption).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_text: Option<String>,
    /// Incremental line diff vs previous observation of the same window (populated when `diff_from_last=true`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_text_diff: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub page_loading: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub a11y_cached: bool,
    #[serde(default)]
    pub a11y_walk_ms: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capture_ms: Option<f64>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub encode_cached: bool,
    pub windows: Vec<WindowInfo>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub elements: Vec<UiNode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub screenshot_png_base64: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StepOutcome {
    pub index: usize,
    pub op: String,
    pub method: String,
    pub resolved_point: Option<Point>,
    pub ok: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActionBatchOutcome {
    pub mode: SessionMode,
    pub routing_reason: String,
    pub executed_steps: Vec<StepOutcome>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub front_window: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub screen_changed: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub undo_hint: Option<String>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub stage_timings_ms: HashMap<String, f64>,
    pub observation: Option<ObservationPayload>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum GuideSpecItem {
    Box {
        #[serde(default)]
        element_id: Option<String>,
        #[serde(default)]
        rect: Option<Rect>,
        #[serde(default)]
        label: Option<String>,
        #[serde(default)]
        color: Option<RgbaColor>,
        #[serde(default)]
        pulse: bool,
    },
    Arrow {
        from: Point,
        #[serde(default)]
        to: Option<Point>,
        #[serde(default)]
        to_element_id: Option<String>,
        #[serde(default)]
        color: Option<RgbaColor>,
    },
    Callout {
        #[serde(default)]
        anchor: Option<Point>,
        #[serde(default)]
        element_id: Option<String>,
        title: String,
        body: String,
        #[serde(default)]
        color: Option<RgbaColor>,
    },
    Spotlight {
        #[serde(default)]
        element_id: Option<String>,
        #[serde(default)]
        cutout: Option<Rect>,
        #[serde(default = "default_dim_alpha")]
        dim_alpha: u8,
    },
    Cursor {
        #[serde(default)]
        point: Option<Point>,
        #[serde(default)]
        element_id: Option<String>,
        label: String,
        #[serde(default)]
        style: CursorStyle,
        #[serde(default)]
        color: Option<RgbaColor>,
        #[serde(default = "default_true")]
        glide: bool,
    },
    Steps {
        items: Vec<StepSpec>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StepSpec {
    #[serde(default)]
    pub element_id: Option<String>,
    #[serde(default)]
    pub position: Option<Point>,
    pub step: u32,
    #[serde(default)]
    pub label: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GuideRequest {
    #[serde(default)]
    pub target: TargetSelector,
    #[serde(default)]
    pub clear: bool,
    #[serde(default)]
    pub items: Vec<GuideSpecItem>,
    #[serde(default = "default_guide_ttl")]
    pub ttl_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocalPlanRequest {
    pub task: String,
    pub window_text: String,
    pub active_window: Option<String>,
    pub windows_summary: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LocalPlanDecision {
    Actions {
        summary: String,
        actions: Vec<ActionOp>,
    },
    Unmatched {
        reason: String,
    },
}

fn default_guide_ttl() -> u64 {
    12000
}
