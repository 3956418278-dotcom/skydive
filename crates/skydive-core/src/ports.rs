use crate::error::Result;
use crate::model::*;
use async_trait::async_trait;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use tokio::sync::broadcast; // archgate: allow dep.forbidden - KillSwitchPort exposes broadcast::Receiver for async emergency-stop fanout

#[async_trait]
pub trait DisplayBackend: Send + Sync {
    fn mode(&self) -> SessionMode;
    async fn screen_geometry(&self) -> Result<ScreenGeometry>;
    async fn capture_frame(&self, region: Option<Rect>) -> Result<RawFrame>;
    async fn wait_settled(
        &self,
        quiet_ms: u64,
        timeout_ms: u64,
        opts: SettleOptions,
        cancel: &AtomicBool,
    ) -> Result<bool>;
    async fn list_windows(&self) -> Result<Vec<WindowInfo>>;
    async fn focus_window(&self, window_id: u64) -> Result<()>;
    async fn move_resize_window(&self, window_id: u64, rect: Rect) -> Result<()>;
    async fn set_window_state(&self, window_id: u64, state: WindowStateOp) -> Result<()>;
    async fn close_window(&self, window_id: u64) -> Result<()>;
    async fn launch_app(&self, command: &str, args: &[String]) -> Result<Option<u32>>;
    /// Check if another viewable window sits above `target_window_id` at `pt` (Skyfall `appCovering`).
    async fn window_covering_point(
        &self,
        _pt: Point,
        _target_window_id: Option<u64>,
    ) -> Result<Option<WindowInfo>> {
        Ok(None)
    }
    fn is_running(&self) -> bool;
    async fn shutdown(&self) -> Result<()>;
}

#[async_trait]
pub trait InputDriver: Send + Sync {
    async fn begin_session(&self) -> Result<()> {
        Ok(())
    }
    async fn end_session(&self) -> Result<()> {
        Ok(())
    }
    async fn move_to(&self, pt: Point) -> Result<()>;
    async fn click(&self, pt: Point, button: MouseButton, count: u8) -> Result<()>;
    async fn drag(
        &self,
        from: Point,
        to: Point,
        duration_ms: u64,
        cancel: &AtomicBool,
    ) -> Result<()>;
    /// Multi-stroke polyline drag (default falls back to sequential drags).
    async fn draw_polyline(
        &self,
        points: &[Point],
        step_ms: u64,
        cancel: &AtomicBool,
    ) -> Result<()> {
        if points.len() < 2 {
            return Ok(());
        }
        let duration = ((points.len() as u64).saturating_sub(1) * step_ms.max(8)).max(40);
        self.drag(points[0], *points.last().unwrap(), duration, cancel)
            .await
    }
    async fn scroll(&self, pt: Point, dx: i32, dy: i32) -> Result<()>;
    async fn type_text(
        &self,
        text: &str,
        target_window_class: Option<&str>,
        mode: TypeInputMode,
        cancel: &AtomicBool,
    ) -> Result<()>;
    async fn key_combo(&self, combo: &str) -> Result<()>;
    async fn focus_device_to_window(&self, window_id: u64) -> Result<()>;
    async fn release_all(&self) -> Result<()>;
    async fn verify_cursor_isolation(&self) -> Result<bool>;
}

#[async_trait]
pub trait A11yProvider: Send + Sync {
    async fn snapshot_tree(&self, budget: &A11yWalkBudget) -> Result<Vec<UiNode>>;
    async fn snapshot_tree_with_hint(
        &self,
        budget: &A11yWalkBudget,
        _hint: Option<&A11yFocusHint>,
    ) -> Result<Vec<UiNode>> {
        self.snapshot_tree(budget).await
    }
    /// Rich Skyfall-style snapshot returning controls, static text, closed menus, dialog text,
    /// cache hit status, walk latency, and notification counter.
    async fn snapshot_rich(
        &self,
        budget: &A11yWalkBudget,
        hint: Option<&A11yFocusHint>,
    ) -> Result<A11ySnapshot> {
        let t0 = std::time::Instant::now();
        let nodes = self.snapshot_tree_with_hint(budget, hint).await?;
        Ok(A11ySnapshot {
            nodes,
            closed_menus: Vec::new(),
            dialog_text: None,
            page_loading: false,
            cached: false,
            walk_ms: t0.elapsed().as_secs_f64() * 1000.0,
            notification_count: self.notification_count(),
        })
    }
    /// Read closed menu bar commands for `pid` on demand (Skyfall `ClosedMenus`).
    async fn list_closed_menus(&self, _pid: u32, _budget_ms: u64) -> Result<Vec<UiNode>> {
        Ok(Vec::new())
    }
    /// Monotonic counter incremented by AT-SPI2 change signals (for settle / change detection).
    fn notification_count(&self) -> u64 {
        0
    }
    /// Invalidate cached tree (e.g., after performing a mutating action).
    fn invalidate_cache(&self) {}
    async fn fallback_elements_from_frame(
        &self,
        _frame: &RawFrame,
        _region: Rect,
    ) -> Vec<UiNode> {
        Vec::new()
    }
    async fn resolve_node(&self, backend_ref: &str) -> Result<Option<UiNode>>;
    async fn invoke_action(&self, backend_ref: &str, action_name: &str) -> Result<bool>;
    async fn set_text(&self, backend_ref: &str, text: &str, clear_first: bool) -> Result<bool>;
    async fn status_note(&self) -> Option<String> {
        None
    }
}

#[async_trait]
pub trait OverlayRenderer: Send + Sync {
    async fn set_guidance(&self, primitives: Vec<OverlayPrimitive>, ttl_ms: u64) -> Result<()>;
    async fn clear_guidance(&self) -> Result<()>;
    async fn show_ripple(&self, pt: Point, color: RgbaColor) -> Result<()>;
    /// Show/glide Skyfall-style labeled agent cursor (Tag / Ring / Glow).
    async fn show_cursor(
        &self,
        _pt: Point,
        _label: &str,
        _style: CursorStyle,
        _color: RgbaColor,
        _glide: bool,
    ) -> Result<()> {
        Ok(())
    }
    async fn clear_cursor(&self) -> Result<()> {
        Ok(())
    }
    async fn show_status(&self, state: SessionState, text: &str) -> Result<()>;
    async fn clear_status(&self) -> Result<()>;
    async fn show_toast(&self, text: &str, level: ToastLevel, ttl_ms: u64) -> Result<()>;
    async fn show_warning_box(&self, rect: Rect, label: &str) -> Result<()>;
    async fn clear_warning(&self) -> Result<()>;
    async fn hide_if_empty(&self) -> Result<()>;
    /// Synchronously clear transient execution visuals (cursor, status pill, ripples) and wait
    /// until the overlay thread has unmapped/flushed so post-action screenshots never capture them.
    async fn sync_clear_transient(&self) -> Result<()> {
        let _ = self.clear_cursor().await;
        let _ = self.clear_status().await;
        let _ = self.hide_if_empty().await;
        Ok(())
    }
}

#[async_trait]
pub trait ClipboardPort: Send + Sync {
    async fn read_text(&self) -> Result<String>;
    async fn write_text(&self, text: &str) -> Result<()>;
}

pub trait KillSwitchPort: Send + Sync {
    fn subscribe_emergency_stop(&self) -> broadcast::Receiver<()>;
    fn is_triggered(&self) -> bool;
    fn reset_trigger(&self);
    fn set_armed(&self, armed: bool);
    /// Ref-counted active execution arming so concurrent/overlapping scopes never disarm prematurely.
    fn acquire_arm(&self) {
        self.set_armed(true);
    }
    fn release_arm(&self) {
        self.set_armed(false);
    }
    /// Arm double-Space only until `ttl_ms` expires (used by visual guidance so expired TTL auto-disarms).
    fn arm_for_ttl(&self, ttl_ms: u64) {
        self.set_armed(ttl_ms > 0);
    }
    fn is_armed(&self) -> bool;
    fn user_activity(&self) -> UserActivity;
}

/// Resolves installed desktop applications by human name / alias (Skyfall `AppIndex`).
pub trait AppResolverPort: Send + Sync {
    fn resolve_app(&self, query: &str) -> Option<AppEntry>;
    fn list_apps(&self) -> Vec<AppEntry>;
}

/// Optional L2 local small-model planner (Skyfall Cascade L2: runs between L1 Instant Rules
/// and L3 frontier MCP agent via any local OpenAI-compatible server such as Ollama/llama.cpp/vLLM).
#[async_trait]
pub trait LocalPlannerPort: Send + Sync {
    async fn plan(&self, req: &LocalPlanRequest) -> Result<Option<LocalPlanDecision>>;
    fn status_summary(&self) -> String;
}

/// Complete adapter bundle for one display mode (MainDesktop or Sandbox).
pub struct SessionBackend {
    pub mode: SessionMode,
    pub display: Arc<dyn DisplayBackend>,
    pub input: Arc<dyn InputDriver>,
    pub a11y: Arc<dyn A11yProvider>,
    pub overlay: Arc<dyn OverlayRenderer>,
    pub clipboard: Arc<dyn ClipboardPort>,
}

/// Factory trait allowing Kernel to lazily spin up Sandbox without knowing OS details.
#[async_trait]
pub trait SandboxFactory: Send + Sync {
    async fn create_sandbox(&self) -> Result<Arc<SessionBackend>>;
}
