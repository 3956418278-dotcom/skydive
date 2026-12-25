use crate::executor::BatchExecutor;
use crate::guidance::GuidanceController;
use crate::instant::{self, InstantResolution, LinuxKeymap, WindowOpKind};
use crate::perception::PerceptionEngine;
use crate::protocol::*;
use crate::router::ModeRouter;
use crate::safety::PolicyEngine;
use crate::AuditLogger;
use skydive_core::{
    A11yFocusHint, A11yWalkBudget, ActionBatch, ActionBatchOutcome, ActionOp, AppResolverPort,
    DoTaskOutcome, DoTaskRequest, DoctorCheck, GuideRequest, HealthReport, IsolationHint,
    LocalPlanDecision, LocalPlanRequest, LocalPlannerPort, ObservationPayload, ObserveRegion,
    ObserveRequest, OverlayPrimitive, PolicyVerdict, Rect, RiskLevel, SandboxFactory,
    SessionBackend, SessionMode, SessionState, SettleOptions, SkydiveConfig, SkydiveError,
    TargetSelector, ToastLevel, WindowInfo,
};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

pub struct SkydiveKernel {
    config: SkydiveConfig,
    main_backend: Arc<SessionBackend>,
    sandbox_factory: Arc<dyn SandboxFactory>,
    sandbox_backend: Mutex<Option<Arc<SessionBackend>>>,
    sandbox_last_used: Mutex<Option<Instant>>,
    kill_switch: Arc<dyn skydive_core::KillSwitchPort>,
    app_resolver: Option<Arc<dyn AppResolverPort>>,
    local_planner: Option<Arc<dyn LocalPlannerPort>>,
    keymap: LinuxKeymap,
    router: Mutex<ModeRouter>,
    perception: Mutex<PerceptionEngine>,
    policy: Mutex<PolicyEngine>,
    /// Serializes mutating batches and window mutations so concurrent MCP calls never interleave MPX input.
    act_lock: Mutex<()>,
    audit: AuditLogger,
    state: Mutex<SessionState>,
    extra_checks: Vec<DoctorCheck>,
}

impl SkydiveKernel {
    pub fn new(
        config: SkydiveConfig,
        main_backend: Arc<SessionBackend>,
        sandbox_factory: Arc<dyn SandboxFactory>,
        kill_switch: Arc<dyn skydive_core::KillSwitchPort>,
        audit_log_path: PathBuf,
        extra_checks: Vec<DoctorCheck>,
    ) -> Result<Self, SkydiveError> {
        Self::new_with_app_resolver(
            config,
            main_backend,
            sandbox_factory,
            kill_switch,
            None,
            audit_log_path,
            extra_checks,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new_with_app_resolver(
        config: SkydiveConfig,
        main_backend: Arc<SessionBackend>,
        sandbox_factory: Arc<dyn SandboxFactory>,
        kill_switch: Arc<dyn skydive_core::KillSwitchPort>,
        app_resolver: Option<Arc<dyn AppResolverPort>>,
        audit_log_path: PathBuf,
        extra_checks: Vec<DoctorCheck>,
    ) -> Result<Self, SkydiveError> {
        let policy = PolicyEngine::new(config.safety.clone())?;
        let history = config.perception.max_snapshot_history;
        Ok(Self {
            config,
            main_backend,
            sandbox_factory,
            sandbox_backend: Mutex::new(None),
            sandbox_last_used: Mutex::new(None),
            kill_switch,
            app_resolver,
            local_planner: None,
            keymap: LinuxKeymap::load_builtin(),
            router: Mutex::new(ModeRouter::new()),
            perception: Mutex::new(PerceptionEngine::new(history)),
            policy: Mutex::new(policy),
            act_lock: Mutex::new(()),
            audit: AuditLogger::new(audit_log_path),
            state: Mutex::new(SessionState::Idle),
            extra_checks,
        })
    }

    pub fn with_local_planner(mut self, planner: Arc<dyn LocalPlannerPort>) -> Self {
        self.local_planner = Some(planner);
        self
    }

    pub fn config(&self) -> &SkydiveConfig {
        &self.config
    }

    async fn get_or_spawn_backend(
        &self,
        mode: SessionMode,
    ) -> Result<Arc<SessionBackend>, SkydiveError> {
        match mode {
            SessionMode::MainDesktop => Ok(self.main_backend.clone()),
            SessionMode::Sandbox => {
                let mut guard = self.sandbox_backend.lock().await;
                if let Some(b) = guard.as_ref() {
                    if b.display.is_running() {
                        *self.sandbox_last_used.lock().await = Some(Instant::now());
                        return Ok(b.clone());
                    }
                }
                let created = self.sandbox_factory.create_sandbox().await?;
                *guard = Some(created.clone());
                *self.sandbox_last_used.lock().await = Some(Instant::now());
                self.audit.log(
                    "sandbox_started",
                    Some(SessionMode::Sandbox),
                    None,
                    serde_json::json!({}),
                );
                Ok(created)
            }
        }
    }

    async fn sandbox_is_running(&self) -> bool {
        let guard = self.sandbox_backend.lock().await;
        guard
            .as_ref()
            .map(|b| b.display.is_running())
            .unwrap_or(false)
    }

    pub async fn reap_idle_sandbox_if_expired(&self) -> bool {
        let timeout = Duration::from_secs(self.config.sandbox.idle_timeout_secs);
        if timeout.is_zero() {
            return false;
        }
        let expired = {
            let last = self.sandbox_last_used.lock().await;
            match *last {
                Some(t) => t.elapsed() >= timeout,
                None => false,
            }
        };
        if !expired {
            return false;
        }
        let mut guard = self.sandbox_backend.lock().await;
        if let Some(sb) = guard.take() {
            let _ = sb.display.shutdown().await;
            *self.sandbox_last_used.lock().await = None;
            self.audit.log(
                "sandbox_idle_reaped",
                Some(SessionMode::Sandbox),
                None,
                serde_json::json!({}),
            );
            return true;
        }
        false
    }

    pub async fn shutdown(&self) {
        self.kill_switch.set_armed(false);
        let _ = self.main_backend.input.release_all().await;
        let _ = self.main_backend.overlay.clear_cursor().await;
        let _ = self.main_backend.overlay.clear_guidance().await;
        let _ = self.main_backend.display.shutdown().await;
        if let Some(sb) = self.sandbox_backend.lock().await.take() {
            let _ = sb.input.release_all().await;
            let _ = sb.display.shutdown().await;
        }
    }

    pub async fn trigger_emergency_stop(&self, source: &str) {
        self.kill_switch.set_armed(false);
        *self.state.lock().await = SessionState::EmergencyStopped;
        let _ = self.main_backend.input.release_all().await;
        let _ = self.main_backend.input.end_session().await;
        let _ = self.main_backend.overlay.clear_cursor().await;
        let _ = self.main_backend.overlay.clear_guidance().await;
        let _ = self.main_backend.overlay.clear_status().await;
        let _ = self
            .main_backend
            .overlay
            .show_toast("Skydive Emergency Stopped (Double-Space)", ToastLevel::Danger, 3500)
            .await;
        if let Some(sb) = self.sandbox_backend.lock().await.as_ref() {
            let _ = sb.input.release_all().await;
            let _ = sb.input.end_session().await;
            let _ = sb.overlay.clear_cursor().await;
            let _ = sb.overlay.clear_guidance().await;
            let _ = sb.overlay.clear_status().await;
            let _ = sb
                .overlay
                .show_toast("Skydive Sandbox Emergency Stopped", ToastLevel::Danger, 3500)
                .await;
        }
        self.audit.log(
            "emergency_stop",
            None,
            Some(RiskLevel::High),
            serde_json::json!({ "source": source }),
        );
    }

    pub async fn handle_request(&self, req: DaemonRequest) -> DaemonResponse {
        match self.dispatch(req).await {
            Ok(payload) => DaemonResponse::Ok { payload },
            Err(error) => DaemonResponse::Err { error },
        }
    }

    async fn dispatch(&self, req: DaemonRequest) -> Result<DaemonPayload, SkydiveError> {
        match req {
            DaemonRequest::Ping => Ok(DaemonPayload::Pong {
                version: env!("CARGO_PKG_VERSION").to_string(),
            }),
            DaemonRequest::Doctor => Ok(DaemonPayload::Doctor {
                checks: self.run_doctor().await,
            }),
            DaemonRequest::Observe(obs_req) => {
                let decision = {
                    let router = self.router.lock().await;
                    router.resolve_observe(
                        obs_req.target,
                        obs_req.zoom_element.as_deref(),
                        &self.config.routing,
                    )
                };
                let obs = self
                    .observe_internal(decision.mode, decision.reason, &obs_req)
                    .await?;
                Ok(DaemonPayload::Observation(obs))
            }
            DaemonRequest::Act(batch) => {
                let outcome = self.act_internal(batch).await?;
                Ok(DaemonPayload::ActionOutcome(outcome))
            }
            DaemonRequest::DoTask(do_req) => {
                let outcome = self.do_task_internal(do_req).await?;
                Ok(DaemonPayload::DoTaskOutcome(outcome))
            }
            DaemonRequest::Windows(cmd) => self.handle_windows(cmd).await,
            DaemonRequest::Guide(g_req) => self.handle_guide(g_req).await,
            DaemonRequest::Wait(w_req) => self.handle_wait(w_req).await,
            DaemonRequest::Clipboard(c_req) => self.handle_clipboard(c_req).await,
            DaemonRequest::Session(s_cmd) => self.handle_session(s_cmd).await,
            DaemonRequest::Policy(p_cmd) => self.handle_policy(p_cmd).await,
        }
    }

    async fn ensure_not_emergency_stopped(&self) -> Result<(), SkydiveError> {
        if self.kill_switch.is_triggered() {
            *self.state.lock().await = SessionState::EmergencyStopped;
            return Err(SkydiveError::EmergencyStopped { completed_steps: 0 });
        }
        let st = *self.state.lock().await;
        if st == SessionState::EmergencyStopped {
            return Err(SkydiveError::EmergencyStopped { completed_steps: 0 });
        }
        Ok(())
    }

    async fn observe_internal(
        &self,
        mode: SessionMode,
        routing_reason: String,
        req: &ObserveRequest,
    ) -> Result<ObservationPayload, SkydiveError> {
        let backend = self.get_or_spawn_backend(mode).await?;
        let screen = backend.display.screen_geometry().await?;
        let windows = backend.display.list_windows().await?;

        // Target window: named `req.app` if given (Skyfall `look(app=...)`), else focused window.
        let target_win: Option<&WindowInfo> = if let Some(ref app_query) = req.app {
            let needle = app_query.trim().to_ascii_lowercase();
            windows.iter().find(|w| {
                w.app_class.to_ascii_lowercase().contains(&needle)
                    || w.title.to_ascii_lowercase().contains(&needle)
            })
        } else {
            windows.iter().find(|w| w.focused && !w.minimized)
        };

        // Skyfall `keepsSecrets`: refuse to read password managers, AND collect visible secret window
        // rectangles to redact from any full-screen or regional screenshot!
        let secret_rects: Vec<Rect> = {
            let policy = self.policy.lock().await;
            if let Some(tw) = target_win {
                if policy.is_secret_app(&tw.app_class, &tw.title) {
                    return Err(SkydiveError::PolicyBlocked(format!(
                        "refusing to observe password/secret manager '{}' ({})",
                        tw.title, tw.app_class
                    )));
                }
            }
            windows
                .iter()
                .filter(|w| !w.minimized && policy.is_secret_app(&w.app_class, &w.title))
                .map(|w| w.bounds)
                .collect()
        };

        let screen_rect = Rect {
            x: 0,
            y: 0,
            width: screen.width,
            height: screen.height,
        };
        let captured_region = if let Some(eid) = &req.zoom_element {
            let perc = self.perception.lock().await;
            let el = perc
                .find_element(mode, eid)
                .cloned()
                .ok_or_else(|| SkydiveError::ElementNotFound(eid.clone()))?;
            drop(perc);
            let pad = 64i32;
            let roi = Rect {
                x: el.bounds.x - pad,
                y: el.bounds.y - pad,
                width: el.bounds.width + (pad as u32) * 2,
                height: el.bounds.height + (pad as u32) * 2,
            }
            .clamp_to(screen_rect);
            if roi.is_non_empty() {
                roi
            } else {
                screen_rect
            }
        } else {
            match req.region {
                ObserveRegion::Full => screen_rect,
                ObserveRegion::ActiveWindow => target_win
                    .map(|w| w.bounds.clamp_to(screen_rect))
                    .filter(|r| r.is_non_empty())
                    .unwrap_or(screen_rect),
                ObserveRegion::Rect(r) => {
                    let c = r.clamp_to(screen_rect);
                    if c.is_non_empty() {
                        c
                    } else {
                        return Err(SkydiveError::InvalidInput(
                            "requested region is outside screen bounds or empty".to_string(),
                        ));
                    }
                }
            }
        };
        let requested_roi = if captured_region == screen_rect {
            None
        } else {
            Some(captured_region)
        };

        let include_menus = req.include_menus || req.find.as_deref().map(|s| !s.trim().is_empty()).unwrap_or(false);

        let a11y_fut = async {
            if req.include_a11y {
                let budget = A11yWalkBudget {
                    max_nodes: self.config.perception.a11y_max_nodes,
                    max_depth: self.config.perception.a11y_max_depth,
                    budget_ms: self.config.perception.a11y_budget_ms,
                };
                let hint = A11yFocusHint {
                    active_window_pid: target_win.and_then(|w| w.pid),
                    active_window_title: target_win.map(|w| w.title.clone()),
                    active_window_class: target_win.map(|w| w.app_class.clone()),
                    screen_bounds: Some(screen_rect),
                    region: requested_roi,
                    force_fresh: req.force_fresh,
                    include_menus,
                    include_text: true,
                };
                backend
                    .a11y
                    .snapshot_rich(&budget, Some(&hint))
                    .await
                    .unwrap_or_default()
            } else {
                Default::default()
            }
        };

        let capture_fut = async {
            if req.include_screenshot {
                let cap_t0 = Instant::now();
                let f = backend.display.capture_frame(requested_roi).await?;
                Ok::<_, SkydiveError>((Some(f), Some(cap_t0.elapsed().as_secs_f64() * 1000.0)))
            } else {
                Ok((None, None))
            }
        };

        // Run AT-SPI2 walk and MIT-SHM screenshot capture concurrently!
        let (a11y_snap, capture_res) = tokio::join!(a11y_fut, capture_fut);
        let (frame, capture_ms) = capture_res?;

        let mut raw_elements = a11y_snap.nodes;
        if req.include_a11y && raw_elements.is_empty() {
            if let Some(ref f) = frame {
                let effective_region = requested_roi.unwrap_or(screen_rect);
                raw_elements = backend
                    .a11y
                    .fallback_elements_from_frame(f, effective_region)
                    .await;
            }
        }
        // Attach target window_id to walked elements when unambiguous.
        if let Some(tw) = target_win {
            for el in &mut raw_elements {
                if el.window_id.is_none() {
                    el.window_id = Some(tw.id);
                }
            }
        }

        let a11y_note = if req.include_a11y {
            backend.a11y.status_note().await
        } else {
            None
        };

        // Phase 1 (under short lock): prepare snapshot & off-lock encoding job, then drop lock!
        let (mut obs, encode_job, eids) = {
            let mut perc = self.perception.lock().await;
            let (obs, job) = perc.prepare_observation(
                mode,
                routing_reason,
                screen,
                captured_region,
                frame,
                windows,
                secret_rects,
                raw_elements,
                a11y_snap.closed_menus,
                a11y_snap.dialog_text,
                a11y_snap.page_loading,
                a11y_snap.cached,
                a11y_snap.walk_ms,
                capture_ms,
                a11y_note,
                req,
                &self.config.perception,
            )?;
            let eids: Vec<String> = perc
                .latest(mode)
                .map(|s| s.by_id.keys().cloned().collect())
                .unwrap_or_default();
            (obs, job, eids)
        };

        // Phase 2 (off-lock on blocking pool): redact, fingerprint, resize, SoM, JPEG encode!
        if let Some(job) = encode_job {
            let out = tokio::task::spawn_blocking(move || job.execute())
                .await
                .map_err(|e| SkydiveError::Io(format!("frame encode task panicked: {e}")))??;
            let mut perc = self.perception.lock().await;
            perc.finish_encoded_frame(&mut obs, out);
        }

        let wids: Vec<u64> = obs.windows.iter().map(|w| w.id).collect();
        self.router
            .lock()
            .await
            .record_snapshot_ownership(mode, &eids, &wids);

        Ok(obs)
    }

    async fn do_task_internal(&self, req: DoTaskRequest) -> Result<DoTaskOutcome, SkydiveError> {
        self.ensure_not_emergency_stopped().await?;
        let total_t0 = Instant::now();
        let mode = match req.target {
            TargetSelector::Sandbox => SessionMode::Sandbox,
            TargetSelector::Main | TargetSelector::Auto => SessionMode::MainDesktop,
        };
        let backend = self.get_or_spawn_backend(mode).await?;
        let screen = backend.display.screen_geometry().await?;
        let windows = backend.display.list_windows().await.unwrap_or_default();

        // Reuse cached TreeFreshness snapshot (0 ms when warm!) for instant label/switch/menu matching.
        let active_win = windows.iter().find(|w| w.focused && !w.minimized);
        // Skyfall `keepsSecrets`: refuse to read or act on focused password/secret managers!
        if let Some(aw) = active_win {
            let policy = self.policy.lock().await;
            if policy.is_secret_app(&aw.app_class, &aw.title) {
                return Err(SkydiveError::PolicyBlocked(format!(
                    "refusing to read or act on password/secret manager '{}' ({})",
                    aw.title, aw.app_class
                )));
            }
        }

        // Stage 1 (L1 Fast Path — ZERO A11y walk!): resolves scroll, shortcuts, typing, tiling,
        // press key, open URL / running window / `.desktop` app in < 1 ms end-to-end!
        let plan_t0 = Instant::now();
        let mut res = instant::resolve_instant_fast(
            &req.task,
            &windows,
            &screen,
            &self.keymap,
            self.app_resolver.as_deref(),
        );

        // Stage 2 (L1 UI Instant): only walk AT-SPI2 when Stage 1 did not match!
        if matches!(res, InstantResolution::Unmatched { .. }) {
            let budget = A11yWalkBudget {
                max_nodes: self.config.perception.a11y_max_nodes,
                max_depth: self.config.perception.a11y_max_depth,
                budget_ms: 250,
            };
            let screen_rect = Rect {
                x: 0,
                y: 0,
                width: screen.width,
                height: screen.height,
            };
            let hint = A11yFocusHint {
                active_window_pid: active_win.and_then(|w| w.pid),
                active_window_title: active_win.map(|w| w.title.clone()),
                active_window_class: active_win.map(|w| w.app_class.clone()),
                screen_bounds: Some(screen_rect),
                region: None,
                force_fresh: false,
                include_menus: false,
                // Always include static text so Stage 2 never poisons `diff_from_last` or `near_text`!
                include_text: true,
            };
            let a11y_snap = backend
                .a11y
                .snapshot_rich(&budget, Some(&hint))
                .await
                .unwrap_or_default();

            let obs_req = ObserveRequest {
                target: req.target,
                region: ObserveRegion::Full,
                zoom_element: None,
                app: None,
                find: None,
                include_menus: false,
                compact: false,
                diff_from_last: false,
                force_fresh: false,
                annotate: false,
                include_a11y: true,
                include_screenshot: false,
                image_format: None,
            };
            let (elements, closed_menus, window_text, eids) = {
                let mut perc = self.perception.lock().await;
                let built = perc.build_observation(
                    mode,
                    "do_task".into(),
                    screen.clone(),
                    screen_rect,
                    None,
                    windows.clone(),
                    a11y_snap.nodes,
                    a11y_snap.closed_menus,
                    a11y_snap.dialog_text,
                    a11y_snap.page_loading,
                    a11y_snap.cached,
                    a11y_snap.walk_ms,
                    None,
                    None,
                    &obs_req,
                    &self.config.perception,
                );
                let latest = perc.latest(mode);
                let eids: Vec<String> = latest
                    .map(|s| s.by_id.keys().cloned().collect())
                    .unwrap_or_default();
                (
                    latest.map(|s| s.elements.clone()).unwrap_or_default(),
                    latest.map(|s| s.closed_menus.clone()).unwrap_or_default(),
                    built.ok().and_then(|o| o.window_text).unwrap_or_default(),
                    eids,
                )
            };
            let wids: Vec<u64> = windows.iter().map(|w| w.id).collect();
            self.router
                .lock()
                .await
                .record_snapshot_ownership(mode, &eids, &wids);

            res = instant::resolve_instant_with_ui(&req.task, &elements, &closed_menus);

            // Lazy closed menu check for short phrases (Skyfall `ClosedMenus`).
            if matches!(res, InstantResolution::Unmatched { .. })
                && req.task.split_whitespace().count() <= 6
            {
                if let Some(pid) = active_win.and_then(|w| w.pid) {
                    if let Ok(menus) = backend.a11y.list_closed_menus(pid, 220).await {
                        if !menus.is_empty() {
                            res = instant::resolve_instant_with_ui(&req.task, &elements, &menus);
                        }
                    }
                }
            }

            // Stage 3 (L2 Local LLM Cascade): optional local OpenAI-compatible small model
            // (e.g. Ollama / llama.cpp / vLLM / local Qwen). Every planned action still passes
            // through `act_internal` -> full `PolicyEngine` preflight + occlusion + kill-switch!
            if matches!(res, InstantResolution::Unmatched { .. }) {
                if let Some(ref planner) = self.local_planner {
                    // Never leak background password/secret manager titles into L2 planner context!
                    let safe_windows_summary: Vec<String> = {
                        let policy = self.policy.lock().await;
                        windows
                            .iter()
                            .filter(|w| !w.minimized && !policy.is_secret_app(&w.app_class, &w.title))
                            .take(12)
                            .map(|w| format!("{} ({})", w.title, w.app_class))
                            .collect()
                    };
                    let plan_req = LocalPlanRequest {
                        task: req.task.clone(),
                        window_text,
                        active_window: format_front_window(&windows),
                        windows_summary: safe_windows_summary,
                    };
                    if let Ok(Some(LocalPlanDecision::Actions { summary, actions })) =
                        planner.plan(&plan_req).await
                    {
                        if !actions.is_empty() {
                            res = InstantResolution::Actions {
                                stage: "local_llm",
                                summary,
                                actions,
                            };
                        }
                    }
                }
            }
        }
        let plan_ms = plan_t0.elapsed().as_secs_f64() * 1000.0;

        match res {
            InstantResolution::Unmatched { reason } => Ok(DoTaskOutcome {
                matched: false,
                stage: "unmatched".into(),
                mode,
                summary: reason,
                plan_ms,
                total_ms: total_t0.elapsed().as_secs_f64() * 1000.0,
                executed_steps: Vec::new(),
                front_window: format_front_window(&windows),
                undo_hint: None,
                observation: None,
            }),
            InstantResolution::Guidance { summary, items } => {
                let g_req = GuideRequest {
                    target: req.target,
                    clear: false,
                    items,
                    ttl_ms: 8000,
                };
                let _ = self.handle_guide(g_req).await?;
                Ok(DoTaskOutcome {
                    matched: true,
                    stage: "instant:guidance".into(),
                    mode,
                    summary,
                    plan_ms,
                    total_ms: total_t0.elapsed().as_secs_f64() * 1000.0,
                    executed_steps: Vec::new(),
                    front_window: format_front_window(&windows),
                    undo_hint: None,
                    observation: None,
                })
            }
            InstantResolution::WindowState {
                summary,
                window_id,
                op,
            } => {
                if !req.preview_only {
                    let _act_guard = self.act_lock.lock().await;
                    let target_win = windows.iter().find(|w| w.id == window_id);
                    let is_close = matches!(op, WindowOpKind::Close);
                    let op_key = format!("{op:?}:{window_id}");
                    {
                        let mut policy = self.policy.lock().await;
                        policy.preflight_window_op(
                            mode,
                            &op_key,
                            &windows,
                            target_win,
                            is_close,
                            req.approval_token.as_deref(),
                        )?;
                    }
                    match op {
                        WindowOpKind::State(st) => {
                            backend.display.set_window_state(window_id, st).await?;
                        }
                        WindowOpKind::MoveResize(rect) => {
                            backend.display.move_resize_window(window_id, rect).await?;
                        }
                        WindowOpKind::Close => {
                            backend.display.close_window(window_id).await?;
                        }
                    }
                    backend.a11y.invalidate_cache();
                }
                Ok(DoTaskOutcome {
                    matched: true,
                    stage: "instant:window".into(),
                    mode,
                    summary,
                    plan_ms,
                    total_ms: total_t0.elapsed().as_secs_f64() * 1000.0,
                    executed_steps: Vec::new(),
                    front_window: format_front_window(&windows),
                    undo_hint: None,
                    observation: None,
                })
            }
            InstantResolution::Actions {
                stage,
                summary,
                actions,
            } => {
                if req.preview_only {
                    return Ok(DoTaskOutcome {
                        matched: true,
                        stage: format!("{stage}:preview"),
                        mode,
                        summary,
                        plan_ms,
                        total_ms: total_t0.elapsed().as_secs_f64() * 1000.0,
                        executed_steps: Vec::new(),
                        front_window: format_front_window(&windows),
                        undo_hint: None,
                        observation: None,
                    });
                }
                let batch = ActionBatch {
                    target: req.target,
                    isolation_hint: IsolationHint::Auto,
                    actions,
                    approval_token: req.approval_token,
                    return_screenshot: req.return_screenshot,
                    annotate: true,
                    image_format: None,
                };
                let out = self.act_internal(batch).await?;
                Ok(DoTaskOutcome {
                    matched: true,
                    stage: stage.to_string(),
                    mode: out.mode,
                    summary,
                    plan_ms,
                    total_ms: total_t0.elapsed().as_secs_f64() * 1000.0,
                    executed_steps: out.executed_steps,
                    front_window: out.front_window,
                    undo_hint: out.undo_hint,
                    observation: out.observation,
                })
            }
        }
    }

    async fn act_internal(&self, batch: ActionBatch) -> Result<ActionBatchOutcome, SkydiveError> {
        let _act_guard = self.act_lock.lock().await;
        self.ensure_not_emergency_stopped().await?;
        if batch.actions.is_empty() {
            return Err(SkydiveError::InvalidInput("actions list is empty".into()));
        }
        let mut stage_timings: HashMap<String, f64> = HashMap::new();
        let total_t0 = Instant::now();

        let user_activity = self.kill_switch.user_activity();
        let sandbox_running = self.sandbox_is_running().await;
        let decision = {
            let router = self.router.lock().await;
            router.resolve_act(
                batch.target,
                batch.isolation_hint,
                &batch.actions,
                &user_activity,
                sandbox_running,
                &self.config.routing,
            )
        };

        let backend = self.get_or_spawn_backend(decision.mode).await?;
        let windows = backend.display.list_windows().await.unwrap_or_default();
        let active_win = windows.iter().find(|w| w.focused && !w.minimized);
        // Skyfall `keepsSecrets`: refuse to read or act on focused password/secret managers!
        if let Some(aw) = active_win {
            let policy = self.policy.lock().await;
            if policy.is_secret_app(&aw.app_class, &aw.title) {
                return Err(SkydiveError::PolicyBlocked(format!(
                    "refusing to read or act on password/secret manager '{}' ({})",
                    aw.title, aw.app_class
                )));
            }
        }
        let active_before = active_win.map(|w| w.id);

        // Check if our cached perception snapshot is missing or from a different focused window;
        // if so, take a fast warm/bounded A11y refresh so PolicyEngine never runs blind on cold act!
        let needs_preflight_refresh = {
            let perc = self.perception.lock().await;
            match perc.latest(decision.mode) {
                None => true,
                Some(snap) => {
                    let snap_active = snap.windows.iter().find(|w| w.focused).map(|w| w.id);
                    snap_active != active_before
                }
            }
        };
        let (snapshot_elements, active_dialog_text, snapshot_history) = if needs_preflight_refresh {
            let budget = A11yWalkBudget {
                max_nodes: self.config.perception.a11y_max_nodes,
                max_depth: self.config.perception.a11y_max_depth,
                budget_ms: 200,
            };
            let hint = A11yFocusHint {
                active_window_pid: active_win.and_then(|w| w.pid),
                active_window_title: active_win.map(|w| w.title.clone()),
                active_window_class: active_win.map(|w| w.app_class.clone()),
                force_fresh: false,
                include_menus: false,
                include_text: false,
                ..Default::default()
            };
            let live_snap = backend
                .a11y
                .snapshot_rich(&budget, Some(&hint))
                .await
                .unwrap_or_default();
            let perc = self.perception.lock().await;
            let history = perc.history_arcs(decision.mode);
            let mut merged_elements = collect_history_elements(&history);
            let dialog = live_snap
                .dialog_text
                .or_else(|| perc.latest(decision.mode).and_then(|s| s.dialog_text.clone()));
            merged_elements.extend(live_snap.nodes);
            (merged_elements, dialog, history)
        } else {
            let perc = self.perception.lock().await;
            let history = perc.history_arcs(decision.mode);
            let dialog = perc.latest(decision.mode).and_then(|s| s.dialog_text.clone());
            let elements = collect_history_elements(&history);
            (elements, dialog, history)
        };
        let notif_before = backend.a11y.notification_count();

        // Pre-flight policy gate over entire batch BEFORE executing step 0.
        let preflight = {
            let mut policy = self.policy.lock().await;
            policy.preflight_or_consume_token(
                decision.mode,
                &batch.actions,
                &windows,
                &snapshot_elements,
                active_dialog_text.as_deref(),
                batch.approval_token.as_deref(),
            )
        };

        if let Err(err) = preflight {
            if let SkydiveError::ConfirmationRequired(ref conf) = err {
                *self.state.lock().await = SessionState::WaitingApproval;
                if let Some(rect) = conf.preview_target {
                    let _ = backend
                        .overlay
                        .show_warning_box(rect, "High-risk action awaiting confirmation")
                        .await;
                }
                self.audit.log(
                    "confirmation_required",
                    Some(decision.mode),
                    Some(conf.risk_level),
                    serde_json::json!({
                        "rule": conf.matched_rule,
                        "reason": conf.reason,
                        "action_index": conf.action_index,
                    }),
                );
            }
            return Err(err);
        }

        let _ = backend.overlay.clear_warning().await;
        *self.state.lock().await = SessionState::Running;
        let _ = backend
            .overlay
            .show_status(SessionState::Running, "Skydive Running (Double-Space to Stop)")
            .await;

        let _arm_guard = ArmGuard::new(self.kill_switch.clone());
        // Subscribe BEFORE reading `is_triggered()` so no emergency-stop signal can slip through!
        let mut stop_rx = self.kill_switch.subscribe_emergency_stop();
        let cancel = Arc::new(AtomicBool::new(self.kill_switch.is_triggered()));
        let cancel_rx = cancel.clone();
        let watcher = tokio::spawn(async move {
            loop {
                match stop_rx.recv().await {
                    Ok(()) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        cancel_rx.store(true, Ordering::SeqCst);
                        break;
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        });

        if let Err(e) = backend.input.begin_session().await {
            watcher.abort();
            let _ = backend.overlay.clear_status().await;
            let _ = backend.overlay.hide_if_empty().await;
            *self.state.lock().await = SessionState::Idle;
            return Err(e);
        }

        let exec_t0 = Instant::now();
        // Run BatchExecutor WITHOUT holding self.perception lock so concurrent observe/guide never stalls!
        let exec_res = BatchExecutor::execute(
            &backend,
            decision.mode,
            &batch.actions,
            &windows,
            &snapshot_history,
            &self.config.cursor,
            &cancel,
        )
        .await;
        stage_timings.insert("exec_ms".into(), exec_t0.elapsed().as_secs_f64() * 1000.0);

        watcher.abort();
        let _ = backend.input.end_session().await;
        // Synchronously clear ripples, gliding cursor, and status pill BEFORE post-action screenshot!
        let _ = backend.overlay.sync_clear_transient().await;

        match exec_res {
            Ok(report) => {
                *self.state.lock().await = SessionState::Idle;
                self.audit.log(
                    "action_batch_executed",
                    Some(decision.mode),
                    Some(RiskLevel::Low),
                    serde_json::json!({
                        "steps": report.steps.len(),
                        "routing_reason": decision.reason,
                    }),
                );

                let observation = if batch.return_screenshot {
                    let settle_t0 = Instant::now();
                    let _ = backend
                        .display
                        .wait_settled(
                            self.config.perception.default_settle_ms,
                            900,
                            SettleOptions::default(),
                            &cancel,
                        )
                        .await;
                    stage_timings.insert(
                        "settle_ms".into(),
                        settle_t0.elapsed().as_secs_f64() * 1000.0,
                    );

                    let obs_t0 = Instant::now();
                    let obs_req = ObserveRequest {
                        target: match decision.mode {
                            SessionMode::MainDesktop => TargetSelector::Main,
                            SessionMode::Sandbox => TargetSelector::Sandbox,
                        },
                        region: ObserveRegion::Full,
                        zoom_element: None,
                        app: None,
                        find: None,
                        include_menus: false,
                        // Use compact mode post-action so redundant `elements` JSON doesn't bloat tokens!
                        compact: true,
                        diff_from_last: false,
                        force_fresh: true,
                        annotate: batch.annotate,
                        include_a11y: true,
                        include_screenshot: true,
                        image_format: batch.image_format.clone(),
                    };
                    // Never report an already-executed batch as failed if post-action observation errors
                    // (e.g. a secret app came into focus or capture transiently failed).
                    match self
                        .observe_internal(decision.mode, decision.reason.clone(), &obs_req)
                        .await
                    {
                        Ok(o) => {
                            stage_timings.insert(
                                "observe_ms".into(),
                                obs_t0.elapsed().as_secs_f64() * 1000.0,
                            );
                            Some(o)
                        }
                        Err(obs_err) => {
                            self.audit.log(
                                "post_action_observe_degraded",
                                Some(decision.mode),
                                None,
                                serde_json::json!({ "error": obs_err.to_string() }),
                            );
                            None
                        }
                    }
                } else {
                    None
                };

                let post_windows = if let Some(ref obs) = observation {
                    obs.windows.clone()
                } else {
                    backend.display.list_windows().await.unwrap_or_default()
                };
                let active_after = post_windows.iter().find(|w| w.focused).map(|w| w.id);
                let notif_after = backend.a11y.notification_count();
                let screen_changed = if notif_after > notif_before || active_after != active_before {
                    Some(true)
                } else if notif_before > 0 {
                    Some(false)
                } else {
                    None
                };

                let _ = backend.overlay.hide_if_empty().await;
                stage_timings.insert("total_ms".into(), total_t0.elapsed().as_secs_f64() * 1000.0);

                Ok(ActionBatchOutcome {
                    mode: decision.mode,
                    routing_reason: decision.reason,
                    executed_steps: report.steps,
                    front_window: format_front_window(&post_windows),
                    screen_changed,
                    undo_hint: report.undo_hint,
                    stage_timings_ms: stage_timings,
                    observation,
                })
            }
            Err(SkydiveError::EmergencyStopped { completed_steps }) => {
                self.trigger_emergency_stop("double_space_during_act").await;
                Err(SkydiveError::EmergencyStopped { completed_steps })
            }
            Err(e) => {
                *self.state.lock().await = SessionState::Idle;
                let _ = backend.overlay.hide_if_empty().await;
                self.audit.log(
                    "action_batch_failed",
                    Some(decision.mode),
                    None,
                    serde_json::json!({ "error": e.to_string() }),
                );
                Err(e)
            }
        }
    }

    async fn handle_windows(&self, cmd: WindowCommand) -> Result<DaemonPayload, SkydiveError> {
        match cmd {
            WindowCommand::List { target } => {
                let mode = match target {
                    TargetSelector::Sandbox => SessionMode::Sandbox,
                    TargetSelector::Main | TargetSelector::Auto => SessionMode::MainDesktop,
                };
                let backend = self.get_or_spawn_backend(mode).await?;
                let windows = backend.display.list_windows().await?;
                let wids: Vec<u64> = windows.iter().map(|w| w.id).collect();
                self.router
                    .lock()
                    .await
                    .record_snapshot_ownership(mode, &[], &wids);
                Ok(DaemonPayload::Windows {
                    mode,
                    windows,
                    launched_pid: None,
                })
            }
            WindowCommand::Focus {
                target,
                window_id,
                title_contains,
                approval_token,
            } => {
                let _act_guard = self.act_lock.lock().await;
                self.ensure_not_emergency_stopped().await?;
                let mode = self.resolve_window_mode(target, window_id).await;
                let backend = self.get_or_spawn_backend(mode).await?;
                let windows = backend.display.list_windows().await?;
                let wid = if let Some(id) = window_id {
                    id
                } else if let Some(needle) = title_contains {
                    let lower = needle.to_ascii_lowercase();
                    windows
                        .iter()
                        .find(|w| {
                            w.title.to_ascii_lowercase().contains(&lower)
                                || w.app_class.to_ascii_lowercase().contains(&lower)
                        })
                        .map(|w| w.id)
                        .ok_or_else(|| SkydiveError::ElementNotFound(needle))?
                } else {
                    return Err(SkydiveError::InvalidInput(
                        "focus requires window_id or title_contains".into(),
                    ));
                };
                let target_win = windows.iter().find(|w| w.id == wid);
                {
                    let mut policy = self.policy.lock().await;
                    policy.preflight_window_op(
                        mode,
                        &format!("focus:{wid}"),
                        &windows,
                        target_win,
                        false,
                        approval_token.as_deref(),
                    )?;
                }
                backend.display.focus_window(wid).await?;
                let _ = backend.input.focus_device_to_window(wid).await;
                backend.a11y.invalidate_cache();
                let windows = backend.display.list_windows().await?;
                Ok(DaemonPayload::Windows {
                    mode,
                    windows,
                    launched_pid: None,
                })
            }
            WindowCommand::MoveResize {
                target,
                window_id,
                rect,
                approval_token,
            } => {
                let _act_guard = self.act_lock.lock().await;
                self.ensure_not_emergency_stopped().await?;
                let mode = self.resolve_window_mode(target, Some(window_id)).await;
                let backend = self.get_or_spawn_backend(mode).await?;
                let windows = backend.display.list_windows().await?;
                let target_win = windows.iter().find(|w| w.id == window_id);
                {
                    let mut policy = self.policy.lock().await;
                    policy.preflight_window_op(
                        mode,
                        &format!("move_resize:{window_id}"),
                        &windows,
                        target_win,
                        false,
                        approval_token.as_deref(),
                    )?;
                }
                backend.display.move_resize_window(window_id, rect).await?;
                backend.a11y.invalidate_cache();
                let windows = backend.display.list_windows().await?;
                Ok(DaemonPayload::Windows {
                    mode,
                    windows,
                    launched_pid: None,
                })
            }
            WindowCommand::SetState {
                target,
                window_id,
                state,
                approval_token,
            } => {
                let _act_guard = self.act_lock.lock().await;
                self.ensure_not_emergency_stopped().await?;
                let mode = self.resolve_window_mode(target, Some(window_id)).await;
                let backend = self.get_or_spawn_backend(mode).await?;
                let windows = backend.display.list_windows().await?;
                let target_win = windows.iter().find(|w| w.id == window_id);
                {
                    let mut policy = self.policy.lock().await;
                    policy.preflight_window_op(
                        mode,
                        &format!("set_state:{window_id}:{state:?}"),
                        &windows,
                        target_win,
                        false,
                        approval_token.as_deref(),
                    )?;
                }
                backend.display.set_window_state(window_id, state).await?;
                backend.a11y.invalidate_cache();
                let windows = backend.display.list_windows().await?;
                Ok(DaemonPayload::Windows {
                    mode,
                    windows,
                    launched_pid: None,
                })
            }
            WindowCommand::Close {
                target,
                window_id,
                approval_token,
            } => {
                let _act_guard = self.act_lock.lock().await;
                self.ensure_not_emergency_stopped().await?;
                let mode = self.resolve_window_mode(target, Some(window_id)).await;
                let backend = self.get_or_spawn_backend(mode).await?;
                let windows = backend.display.list_windows().await?;
                let target_win = windows.iter().find(|w| w.id == window_id);
                {
                    let mut policy = self.policy.lock().await;
                    policy.preflight_window_op(
                        mode,
                        &format!("close:{window_id}"),
                        &windows,
                        target_win,
                        true,
                        approval_token.as_deref(),
                    )?;
                }
                backend.display.close_window(window_id).await?;
                backend.a11y.invalidate_cache();
                let windows = backend.display.list_windows().await?;
                Ok(DaemonPayload::Windows {
                    mode,
                    windows,
                    launched_pid: None,
                })
            }
            WindowCommand::Launch {
                target,
                command,
                args,
                isolated,
                approval_token,
            } => {
                let _act_guard = self.act_lock.lock().await;
                self.ensure_not_emergency_stopped().await?;
                let hint = if isolated {
                    IsolationHint::Isolated
                } else {
                    IsolationHint::Auto
                };
                let user_activity = self.kill_switch.user_activity();
                let sandbox_running = self.sandbox_is_running().await;
                let op = ActionOp::LaunchApp {
                    command: command.clone(),
                    args: args.clone(),
                    isolation_hint: hint,
                };
                let decision = {
                    let router = self.router.lock().await;
                    router.resolve_act(
                        target,
                        hint,
                        std::slice::from_ref(&op),
                        &user_activity,
                        sandbox_running,
                        &self.config.routing,
                    )
                };
                let backend = self.get_or_spawn_backend(decision.mode).await?;
                let live_windows = backend.display.list_windows().await.unwrap_or_default();
                {
                    let mut policy = self.policy.lock().await;
                    policy.preflight_or_consume_token(
                        decision.mode,
                        std::slice::from_ref(&op),
                        &live_windows,
                        &[],
                        None,
                        approval_token.as_deref(),
                    )?;
                }
                let pid = backend.display.launch_app(&command, &args).await?;
                tokio::time::sleep(Duration::from_millis(250)).await;
                let windows = backend.display.list_windows().await?;
                let wids: Vec<u64> = windows.iter().map(|w| w.id).collect();
                self.router
                    .lock()
                    .await
                    .record_snapshot_ownership(decision.mode, &[], &wids);
                self.audit.log(
                    "launch_app",
                    Some(decision.mode),
                    Some(RiskLevel::Low),
                    serde_json::json!({ "command": command, "args": args, "pid": pid }),
                );
                Ok(DaemonPayload::Windows {
                    mode: decision.mode,
                    windows,
                    launched_pid: pid,
                })
            }
        }
    }

    async fn resolve_window_mode(
        &self,
        target: TargetSelector,
        window_id: Option<u64>,
    ) -> SessionMode {
        match target {
            TargetSelector::Main => SessionMode::MainDesktop,
            TargetSelector::Sandbox => SessionMode::Sandbox,
            TargetSelector::Auto => {
                if let Some(wid) = window_id {
                    if let Some(owner) = self.router.lock().await.owner_of_window(wid) {
                        return owner;
                    }
                }
                SessionMode::MainDesktop
            }
        }
    }

    async fn handle_guide(&self, req: GuideRequest) -> Result<DaemonPayload, SkydiveError> {
        let first_eid = req.items.iter().find_map(|item| match item {
            skydive_core::GuideSpecItem::Box { element_id, .. }
            | skydive_core::GuideSpecItem::Callout { element_id, .. }
            | skydive_core::GuideSpecItem::Spotlight { element_id, .. }
            | skydive_core::GuideSpecItem::Cursor { element_id, .. } => element_id.as_deref(),
            skydive_core::GuideSpecItem::Arrow { to_element_id, .. } => to_element_id.as_deref(),
            skydive_core::GuideSpecItem::Steps { items } => {
                items.first().and_then(|s| s.element_id.as_deref())
            }
        });
        let decision = self
            .router
            .lock()
            .await
            .resolve_guide(req.target, first_eid);
        let backend = self.get_or_spawn_backend(decision.mode).await?;

        if req.clear || req.items.is_empty() {
            backend.overlay.clear_cursor().await?;
            backend.overlay.clear_guidance().await?;
            self.kill_switch.arm_for_ttl(0);
            return Ok(DaemonPayload::Ack {
                mode: decision.mode,
                message: "guidance cleared".into(),
            });
        }

        let primitives: Vec<OverlayPrimitive> = {
            let perc = self.perception.lock().await;
            GuidanceController::build_primitives(&req, decision.mode, &perc)?
        };
        backend
            .overlay
            .set_guidance(primitives, req.ttl_ms)
            .await?;
        self.kill_switch.arm_for_ttl(req.ttl_ms);
        self.audit.log(
            "guidance_shown",
            Some(decision.mode),
            None,
            serde_json::json!({ "count": req.items.len(), "ttl_ms": req.ttl_ms }),
        );
        Ok(DaemonPayload::Ack {
            mode: decision.mode,
            message: format!("rendered {} guidance element(s)", req.items.len()),
        })
    }

    async fn handle_wait(&self, req: WaitRequest) -> Result<DaemonPayload, SkydiveError> {
        self.ensure_not_emergency_stopped().await?;
        let start = Instant::now();
        let _arm = ArmGuard::new(self.kill_switch.clone());
        let mut stop_rx = self.kill_switch.subscribe_emergency_stop();
        let cancel = Arc::new(AtomicBool::new(self.kill_switch.is_triggered()));
        let cancel_rx = cancel.clone();
        let watcher = tokio::spawn(async move {
            loop {
                match stop_rx.recv().await {
                    Ok(()) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        cancel_rx.store(true, Ordering::SeqCst);
                        break;
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        });

        let result = match req {
            WaitRequest::Settled {
                target,
                quiet_ms,
                timeout_ms,
                window_id,
                region,
            } => {
                let mode = match target {
                    TargetSelector::Sandbox => SessionMode::Sandbox,
                    _ => SessionMode::MainDesktop,
                };
                let backend = self.get_or_spawn_backend(mode).await?;
                let ok = backend
                    .display
                    .wait_settled(
                        quiet_ms,
                        timeout_ms,
                        SettleOptions { window_id, region },
                        &cancel,
                    )
                    .await?;
                Ok((mode, ok))
            }
            WaitRequest::Element {
                target,
                role,
                name_contains,
                timeout_ms,
            } => {
                let mode = match target {
                    TargetSelector::Sandbox => SessionMode::Sandbox,
                    _ => SessionMode::MainDesktop,
                };
                let backend = self.get_or_spawn_backend(mode).await?;
                let needle = name_contains.to_ascii_lowercase();
                let deadline = Instant::now() + Duration::from_millis(timeout_ms);
                let budget = A11yWalkBudget {
                    max_nodes: 300,
                    max_depth: 14,
                    budget_ms: 250,
                };
                let mut found = false;
                loop {
                    if cancel.load(Ordering::SeqCst) {
                        watcher.abort();
                        return Err(SkydiveError::EmergencyStopped { completed_steps: 0 });
                    }
                    let live_windows = backend.display.list_windows().await.unwrap_or_default();
                    let active = live_windows.iter().find(|w| w.focused && !w.minimized);
                    let hint = A11yFocusHint {
                        active_window_pid: active.and_then(|w| w.pid),
                        active_window_title: active.map(|w| w.title.clone()),
                        active_window_class: active.map(|w| w.app_class.clone()),
                        force_fresh: true,
                        ..Default::default()
                    };
                    if let Ok(nodes) = backend
                        .a11y
                        .snapshot_tree_with_hint(&budget, Some(&hint))
                        .await
                    {
                        if nodes.iter().any(|n| {
                            n.bounds.is_non_empty()
                                && role.as_ref().map_or(true, |r| *r == n.role)
                                && n.name.to_ascii_lowercase().contains(&needle)
                        }) {
                            found = true;
                            break;
                        }
                    }
                    if Instant::now() >= deadline {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                Ok((mode, found))
            }
        };
        watcher.abort();

        let (mode, satisfied) = result?;
        if cancel.load(Ordering::SeqCst) {
            self.trigger_emergency_stop("double_space_during_wait").await;
            return Err(SkydiveError::EmergencyStopped { completed_steps: 0 });
        }
        Ok(DaemonPayload::WaitResult {
            mode,
            satisfied,
            elapsed_ms: start.elapsed().as_millis() as u64,
        })
    }

    async fn handle_clipboard(&self, req: ClipboardRequest) -> Result<DaemonPayload, SkydiveError> {
        match req {
            ClipboardRequest::Read { target } => {
                let mode = match target {
                    TargetSelector::Sandbox => SessionMode::Sandbox,
                    _ => SessionMode::MainDesktop,
                };
                let backend = self.get_or_spawn_backend(mode).await?;
                // Refuse clipboard reads while a password/secret manager window is focused!
                let windows = backend.display.list_windows().await.unwrap_or_default();
                if let Some(aw) = windows.iter().find(|w| w.focused && !w.minimized) {
                    if self.policy.lock().await.is_secret_app(&aw.app_class, &aw.title) {
                        return Err(SkydiveError::PolicyBlocked(format!(
                            "refusing clipboard read while password/secret manager '{}' ({}) is focused",
                            aw.title, aw.app_class
                        )));
                    }
                }
                let text = backend.clipboard.read_text().await?;
                self.audit.log(
                    "clipboard_read",
                    Some(mode),
                    Some(RiskLevel::Low),
                    serde_json::json!({ "len": text.len() }),
                );
                Ok(DaemonPayload::Clipboard {
                    mode,
                    text: Some(text),
                })
            }
            ClipboardRequest::Write { target, text } => {
                self.ensure_not_emergency_stopped().await?;
                let mode = match target {
                    TargetSelector::Sandbox => SessionMode::Sandbox,
                    _ => SessionMode::MainDesktop,
                };
                let backend = self.get_or_spawn_backend(mode).await?;
                backend.clipboard.write_text(&text).await?;
                self.audit.log(
                    "clipboard_write",
                    Some(mode),
                    Some(RiskLevel::Low),
                    serde_json::json!({ "len": text.len() }),
                );
                Ok(DaemonPayload::Clipboard { mode, text: None })
            }
        }
    }

    async fn handle_session(&self, cmd: SessionCommand) -> Result<DaemonPayload, SkydiveError> {
        match cmd {
            SessionCommand::Status => Ok(DaemonPayload::Health(self.build_health_report().await)),
            SessionCommand::EmergencyStop => {
                self.trigger_emergency_stop("session_api").await;
                Ok(DaemonPayload::Health(self.build_health_report().await))
            }
            SessionCommand::Resume => {
                self.kill_switch.reset_trigger();
                *self.state.lock().await = SessionState::Idle;
                let _ = self.main_backend.overlay.clear_warning().await;
                let _ = self
                    .main_backend
                    .overlay
                    .show_toast("Skydive Resumed", ToastLevel::Info, 1800)
                    .await;
                self.audit.log("session_resumed", None, None, serde_json::json!({}));
                Ok(DaemonPayload::Health(self.build_health_report().await))
            }
            SessionCommand::ShutdownSandbox => {
                if let Some(sb) = self.sandbox_backend.lock().await.take() {
                    let _ = sb.input.release_all().await;
                    let _ = sb.display.shutdown().await;
                    *self.sandbox_last_used.lock().await = None;
                    self.audit.log(
                        "sandbox_shutdown",
                        Some(SessionMode::Sandbox),
                        None,
                        serde_json::json!({}),
                    );
                }
                Ok(DaemonPayload::Health(self.build_health_report().await))
            }
            SessionCommand::CleanupOrphans => {
                let _ = self.main_backend.input.release_all().await;
                let _ = self.main_backend.overlay.clear_cursor().await;
                let _ = self.main_backend.overlay.clear_guidance().await;
                Ok(DaemonPayload::Health(self.build_health_report().await))
            }
        }
    }

    async fn handle_policy(&self, cmd: PolicyCommand) -> Result<DaemonPayload, SkydiveError> {
        match cmd {
            PolicyCommand::GetConfig => Ok(DaemonPayload::PolicyInfo {
                safety: self.config.safety.clone(),
                audit: self.audit.tail(15),
                verdict: None,
            }),
            PolicyCommand::AuditTail { limit } => Ok(DaemonPayload::PolicyInfo {
                safety: self.config.safety.clone(),
                audit: self.audit.tail(limit.min(200)),
                verdict: None,
            }),
            PolicyCommand::DryRun { batch } => {
                let user_activity = self.kill_switch.user_activity();
                let sandbox_running = self.sandbox_is_running().await;
                let decision = self.router.lock().await.resolve_act(
                    batch.target,
                    batch.isolation_hint,
                    &batch.actions,
                    &user_activity,
                    sandbox_running,
                    &self.config.routing,
                );
                let (elements, dialog_text) = {
                    let perc = self.perception.lock().await;
                    let history = perc.history_arcs(decision.mode);
                    (
                        collect_history_elements(&history),
                        perc.latest(decision.mode).and_then(|s| s.dialog_text.clone()),
                    )
                };
                let windows = self
                    .get_or_spawn_backend(decision.mode)
                    .await?
                    .display
                    .list_windows()
                    .await
                    .unwrap_or_default();
                let verdict: PolicyVerdict = self.policy.lock().await.evaluate_batch(
                    decision.mode,
                    &batch.actions,
                    &windows,
                    &elements,
                    dialog_text.as_deref(),
                );
                Ok(DaemonPayload::PolicyInfo {
                    safety: self.config.safety.clone(),
                    audit: Vec::new(),
                    verdict: Some(verdict),
                })
            }
        }
    }

    async fn build_health_report(&self) -> HealthReport {
        let state = *self.state.lock().await;
        let main_windows_count = self
            .main_backend
            .display
            .list_windows()
            .await
            .map(|w| w.len())
            .unwrap_or(0);
        let (sandbox_running, sandbox_windows_count) = {
            let guard = self.sandbox_backend.lock().await;
            if let Some(sb) = guard.as_ref() {
                let count = sb.display.list_windows().await.map(|w| w.len()).unwrap_or(0);
                (sb.display.is_running(), count)
            } else {
                (false, 0)
            }
        };
        let cursor_isolated = self.main_backend.input.verify_cursor_isolation().await.ok();
        let checks = self.run_doctor().await;

        HealthReport {
            state,
            active_default_mode: SessionMode::MainDesktop,
            main_desktop_ready: self.main_backend.display.is_running(),
            sandbox_running,
            killswitch_armed: self.kill_switch.is_armed(),
            cursor_isolated,
            user_activity: self.kill_switch.user_activity(),
            main_windows_count,
            sandbox_windows_count,
            checks,
        }
    }

    async fn run_doctor(&self) -> Vec<DoctorCheck> {
        let mut checks = self.extra_checks.clone();
        checks.push(DoctorCheck {
            name: "main_desktop_backend".into(),
            ok: self.main_backend.display.is_running(),
            detail: "Main desktop adapter running".into(),
        });
        if let Ok(iso) = self.main_backend.input.verify_cursor_isolation().await {
            checks.push(DoctorCheck {
                name: "cursor_isolation".into(),
                ok: iso,
                detail: if iso {
                    "MPX skydive pointer isolated from Virtual core pointer".into()
                } else {
                    "Cursor isolation check failed".into()
                },
            });
        }
        if let Some(ref lp) = self.local_planner {
            checks.push(DoctorCheck {
                name: "local_llm_planner".into(),
                ok: true,
                detail: lp.status_summary(),
            });
        }
        checks
    }
}

fn collect_history_elements(
    history: &[Arc<crate::perception::FusionSnapshot>],
) -> Vec<skydive_core::UiNode> {
    let mut out = Vec::new();
    let mut seen_ids = std::collections::HashSet::new();
    for snap in history.iter().rev() {
        for el in &snap.elements {
            if el.id.is_empty() || seen_ids.insert(el.id.clone()) {
                out.push(el.clone());
            }
        }
        for menu in &snap.closed_menus {
            if menu.id.is_empty() || seen_ids.insert(menu.id.clone()) {
                out.push(menu.clone());
            }
        }
    }
    out
}

fn format_front_window(windows: &[WindowInfo]) -> Option<String> {
    windows
        .iter()
        .find(|w| w.focused && !w.minimized)
        .map(|w| {
            if w.title.is_empty() {
                w.app_class.clone()
            } else {
                format!("{} — {}", w.app_class, w.title)
            }
        })
}

struct ArmGuard {
    ks: Arc<dyn skydive_core::KillSwitchPort>,
}

impl ArmGuard {
    fn new(ks: Arc<dyn skydive_core::KillSwitchPort>) -> Self {
        ks.acquire_arm();
        Self { ks }
    }
}

impl Drop for ArmGuard {
    fn drop(&mut self) {
        self.ks.release_arm();
    }
}
