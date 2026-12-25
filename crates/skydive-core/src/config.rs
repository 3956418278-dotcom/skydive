use crate::error::{Result, SkydiveError};
use crate::model::{ActingPolicy, CursorStyle};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Default policy TOML compiled into the binary as fallback when no user file exists.
pub const BUILTIN_DEFAULT_POLICY_TOML: &str =
    include_str!("../../../config/default-policy.toml");

/// Default Linux per-app keymap compiled into the binary.
pub const BUILTIN_KEYMAP_TOML: &str = include_str!("../../../config/keymap.toml");

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct SkydiveConfig {
    pub emergency_stop: EmergencyStopConfig,
    pub sandbox: SandboxConfig,
    pub perception: PerceptionConfig,
    pub routing: RoutingConfig,
    pub cursor: CursorConfig,
    pub local_planner: LocalPlannerConfig,
    pub safety: SafetyConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LocalPlannerConfig {
    pub enabled: bool,
    pub base_url: String,
    pub model: String,
    /// Optional environment variable name storing a Bearer API key (never store secrets in config!).
    pub api_key_env: Option<String>,
    /// Allow non-loopback endpoints (defaults to false so screen content stays strictly local).
    pub allow_remote: bool,
    /// Hint thinking models (e.g. Qwen3/4) to skip verbose chain-of-thought so JSON finishes within budget.
    pub disable_thinking: bool,
    pub timeout_ms: u64,
    pub connect_timeout_ms: u64,
    pub max_tokens: u32,
}

impl Default for LocalPlannerConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            base_url: "http://127.0.0.1:11434/v1".to_string(),
            model: "auto".to_string(),
            api_key_env: None,
            allow_remote: false,
            disable_thinking: true,
            timeout_ms: 6000,
            connect_timeout_ms: 150,
            max_tokens: 512,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct EmergencyStopConfig {
    pub double_space_window_ms: u64,
}

impl Default for EmergencyStopConfig {
    fn default() -> Self {
        Self {
            double_space_window_ms: 280,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SandboxConfig {
    pub resolution: [u32; 2],
    pub idle_timeout_secs: u64,
}

impl Default for SandboxConfig {
    fn default() -> Self {
        Self {
            resolution: [1440, 900],
            idle_timeout_secs: 600,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PerceptionConfig {
    pub max_image_edge: u32,
    pub image_format: String,
    pub jpeg_quality: u8,
    pub max_screenshot_bytes: usize,
    pub default_settle_ms: u64,
    pub settle_timeout_ms: u64,
    pub a11y_max_nodes: usize,
    pub a11y_max_depth: usize,
    pub a11y_budget_ms: u64,
    pub max_snapshot_history: usize,
    pub tree_cache_idle_ms: u64,
    pub tree_cache_active_ms: u64,
}

impl Default for PerceptionConfig {
    fn default() -> Self {
        Self {
            max_image_edge: 1280,
            image_format: "jpeg".to_string(),
            jpeg_quality: 78,
            max_screenshot_bytes: 90_000,
            default_settle_ms: 180,
            settle_timeout_ms: 2500,
            a11y_max_nodes: 400,
            a11y_max_depth: 28,
            a11y_budget_ms: 450,
            max_snapshot_history: 3,
            tree_cache_idle_ms: 2000,
            tree_cache_active_ms: 10_000,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RoutingConfig {
    pub default_mode: String,
    pub user_typing_quiet_ms: u64,
}

impl Default for RoutingConfig {
    fn default() -> Self {
        Self {
            default_mode: "main".to_string(),
            user_typing_quiet_ms: 1500,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CursorConfig {
    pub style: CursorStyle,
    pub glide: bool,
    pub scale: f32,
}

impl Default for CursorConfig {
    fn default() -> Self {
        Self {
            style: CursorStyle::Tag,
            glide: true,
            scale: 1.0,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SafetyConfig {
    pub acting_policy: ActingPolicy,
    pub approval_ttl_secs: u64,
    pub confirm_code_editor_steps: bool,
    pub block_app_escape_keys: bool,
    pub dangerous_command_patterns: Vec<String>,
    pub dangerous_label_patterns: Vec<String>,
    pub permission_label_patterns: Vec<String>,
    pub dialog_risk_patterns: Vec<String>,
    pub protected_window_classes: Vec<String>,
    pub system_prompt_classes: Vec<String>,
    pub secret_app_classes: Vec<String>,
    pub terminal_classes: Vec<String>,
    pub chat_mail_classes: Vec<String>,
    pub code_editor_classes: Vec<String>,
}

impl Default for SafetyConfig {
    fn default() -> Self {
        #[derive(Deserialize)]
        struct RawOnly {
            safety: RawSafety,
        }
        #[derive(Deserialize)]
        #[serde(default)]
        struct RawSafety {
            acting_policy: ActingPolicy,
            approval_ttl_secs: u64,
            confirm_code_editor_steps: bool,
            block_app_escape_keys: bool,
            dangerous_command_patterns: Vec<String>,
            dangerous_label_patterns: Vec<String>,
            permission_label_patterns: Vec<String>,
            dialog_risk_patterns: Vec<String>,
            protected_window_classes: Vec<String>,
            system_prompt_classes: Vec<String>,
            secret_app_classes: Vec<String>,
            terminal_classes: Vec<String>,
            chat_mail_classes: Vec<String>,
            code_editor_classes: Vec<String>,
        }
        impl Default for RawSafety {
            fn default() -> Self {
                Self {
                    acting_policy: ActingPolicy::Always,
                    approval_ttl_secs: 120,
                    confirm_code_editor_steps: false,
                    block_app_escape_keys: false,
                    dangerous_command_patterns: Vec::new(),
                    dangerous_label_patterns: Vec::new(),
                    permission_label_patterns: Vec::new(),
                    dialog_risk_patterns: Vec::new(),
                    protected_window_classes: Vec::new(),
                    system_prompt_classes: Vec::new(),
                    secret_app_classes: Vec::new(),
                    terminal_classes: Vec::new(),
                    chat_mail_classes: Vec::new(),
                    code_editor_classes: Vec::new(),
                }
            }
        }
        let s = toml::from_str::<RawOnly>(BUILTIN_DEFAULT_POLICY_TOML)
            .expect("built-in default-policy.toml must be valid")
            .safety;
        Self {
            acting_policy: s.acting_policy,
            approval_ttl_secs: s.approval_ttl_secs,
            confirm_code_editor_steps: s.confirm_code_editor_steps,
            block_app_escape_keys: s.block_app_escape_keys,
            dangerous_command_patterns: s.dangerous_command_patterns,
            dangerous_label_patterns: s.dangerous_label_patterns,
            permission_label_patterns: s.permission_label_patterns,
            dialog_risk_patterns: s.dialog_risk_patterns,
            protected_window_classes: s.protected_window_classes,
            system_prompt_classes: s.system_prompt_classes,
            secret_app_classes: s.secret_app_classes,
            terminal_classes: s.terminal_classes,
            chat_mail_classes: s.chat_mail_classes,
            code_editor_classes: s.code_editor_classes,
        }
    }
}

fn merge_toml_tables(base: &mut toml::Table, overlay: toml::Table) {
    for (k, v) in overlay {
        match (base.get_mut(&k), v) {
            (Some(toml::Value::Table(base_sub)), toml::Value::Table(ov_sub)) => {
                merge_toml_tables(base_sub, ov_sub);
            }
            (_, other) => {
                base.insert(k, other);
            }
        }
    }
}

fn verify_private_config_file(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = std::fs::symlink_metadata(path).map_err(|e| {
            SkydiveError::Io(format!("failed to stat config {}: {e}", path.display()))
        })?;
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err(SkydiveError::PolicyBlocked(format!(
                "refusing to load non-regular or symlink config file {}",
                path.display()
            )));
        }
        let my_uid = unsafe { libc::geteuid() };
        if meta.uid() != my_uid {
            return Err(SkydiveError::PolicyBlocked(format!(
                "refusing to load config file {} owned by uid={} (expected uid={})",
                path.display(),
                meta.uid(),
                my_uid
            )));
        }
        if (meta.mode() & 0o022) != 0 {
            return Err(SkydiveError::PolicyBlocked(format!(
                "refusing to load group/world-writable config file {} (chmod 600 recommended)",
                path.display()
            )));
        }
    }
    Ok(())
}

/// Environment overrides passed explicitly from binary entry points (keeps `skydive-core` pure).
#[derive(Debug, Clone, Default)]
pub struct LocalPlannerEnvOverrides {
    pub url: Option<String>,
    pub model: Option<String>,
    pub enabled: Option<String>,
}

/// Environment snapshot for resolving XDG runtime/config/data paths (populated by binary entry points).
#[derive(Debug, Clone, Default)]
pub struct PathEnvSnapshot {
    pub xdg_runtime_dir: Option<PathBuf>,
    pub home: Option<PathBuf>,
    pub xdg_config_home: Option<PathBuf>,
    pub xdg_data_home: Option<PathBuf>,
}

impl SkydiveConfig {
    /// Load built-in defaults recursively merged with an optional verified user TOML override.
    /// Rejects unknown keys (`deny_unknown_fields`) so safety typos never silently weaken policy.
    /// Should only be invoked from binary entry points.
    pub fn load_with_optional_override(path: Option<&Path>) -> Result<Self> {
        Self::load_with_override_and_env(path, &LocalPlannerEnvOverrides::default())
    }

    pub fn load_with_override_and_env(
        path: Option<&Path>,
        env_ov: &LocalPlannerEnvOverrides,
    ) -> Result<Self> {
        let mut base_tbl: toml::Table = toml::from_str(BUILTIN_DEFAULT_POLICY_TOML)
            .map_err(|e| SkydiveError::InvalidInput(format!("builtin policy parse error: {e}")))?;

        let mut user_set_local_enabled = false;
        if let Some(p) = path {
            if std::fs::symlink_metadata(p).is_ok() {
                verify_private_config_file(p)?;
                let raw = std::fs::read_to_string(p).map_err(|e| {
                    SkydiveError::Io(format!("failed to read config {}: {e}", p.display()))
                })?;
                let user_tbl: toml::Table = toml::from_str(&raw).map_err(|e| {
                    SkydiveError::InvalidInput(format!("failed to parse {}: {e}", p.display()))
                })?;
                if user_tbl
                    .get("local_planner")
                    .and_then(|v| v.as_table())
                    .and_then(|t| t.get("enabled"))
                    .is_some()
                {
                    user_set_local_enabled = true;
                }
                merge_toml_tables(&mut base_tbl, user_tbl);
            }
        }

        let mut cfg: SkydiveConfig = toml::Value::Table(base_tbl)
            .try_into()
            .map_err(|e| SkydiveError::InvalidInput(format!("invalid config key or value: {e}")))?;

        if let Some(ref url) = env_ov.url {
            let trimmed = url.trim();
            if !trimmed.is_empty() {
                cfg.local_planner.base_url = trimmed.to_string();
                if !user_set_local_enabled && env_ov.enabled.is_none() {
                    cfg.local_planner.enabled = true;
                }
            }
        }
        if let Some(ref model) = env_ov.model {
            let trimmed = model.trim();
            if !trimmed.is_empty() {
                cfg.local_planner.model = trimmed.to_string();
            }
        }
        if let Some(ref flag) = env_ov.enabled {
            match flag.trim().to_ascii_lowercase().as_str() {
                "1" | "true" | "yes" => cfg.local_planner.enabled = true,
                "0" | "false" | "no" => cfg.local_planner.enabled = false,
                _ => {}
            }
        }
        Ok(cfg)
    }
}

fn resolve_user_home_dir(home_override: Option<&Path>, runtime_dir: &Path) -> PathBuf {
    if let Some(h) = home_override {
        if !h.as_os_str().is_empty() {
            return h.to_path_buf();
        }
    }
    #[cfg(unix)]
    {
        let uid = unsafe { libc::geteuid() };
        let mut pwd = std::mem::MaybeUninit::<libc::passwd>::uninit();
        let mut buf = vec![0u8; 4096];
        let mut res: *mut libc::passwd = std::ptr::null_mut();
        let rc = unsafe {
            libc::getpwuid_r(
                uid,
                pwd.as_mut_ptr(),
                buf.as_mut_ptr() as *mut libc::c_char,
                buf.len(),
                &mut res,
            )
        };
        if rc == 0 && !res.is_null() {
            let pw_dir = unsafe { (*res).pw_dir };
            if !pw_dir.is_null() {
                let cstr = unsafe { std::ffi::CStr::from_ptr(pw_dir) };
                if let Ok(s) = cstr.to_str() {
                    if !s.is_empty() {
                        return PathBuf::from(s);
                    }
                }
            }
        }
    }
    // Never fall back to world-writable `/tmp`! Use the private UID-owned runtime dir instead.
    runtime_dir.to_path_buf()
}

/// Resolve XDG runtime, config, and data directories without hardcoding personal paths.
#[derive(Debug, Clone)]
pub struct RuntimePaths {
    pub runtime_dir: PathBuf,
    pub socket_path: PathBuf,
    pub lock_path: PathBuf,
    pub sandbox_pid_path: PathBuf,
    pub config_file: PathBuf,
    pub audit_log_path: PathBuf,
}

impl RuntimePaths {
    pub fn resolve(env: &PathEnvSnapshot) -> Self {
        let runtime_dir = match env.xdg_runtime_dir.as_ref() {
            Some(base) if !base.as_os_str().is_empty() => base.join("skydive"),
            _ => {
                // Single-level directory directly under sticky `/tmp` to prevent intermediate
                // parent-directory hijacking by other local users.
                let uid = unsafe { libc::geteuid() };
                PathBuf::from(format!("/tmp/skydive-runtime-{uid}"))
            }
        };

        let home = resolve_user_home_dir(env.home.as_deref(), &runtime_dir);

        let config_base = env
            .xdg_config_home
            .clone()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| home.join(".config"));

        let data_base = env
            .xdg_data_home
            .clone()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| home.join(".local/share"));

        Self {
            socket_path: runtime_dir.join("daemon.sock"),
            lock_path: runtime_dir.join("daemon.lock"),
            sandbox_pid_path: runtime_dir.join("sandbox.pid"),
            runtime_dir,
            config_file: config_base.join("skydive/policy.toml"),
            audit_log_path: data_base.join("skydive/audit.jsonl"),
        }
    }
}
