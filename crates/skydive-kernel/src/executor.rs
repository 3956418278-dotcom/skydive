use crate::instant::validate_http_url;
use crate::perception::FusionSnapshot;
use crate::safety::is_allowed_browser_binary;
use skydive_core::{
    A11yFocusHint, ActionOp, ActionTarget, CursorConfig, MouseButton, Point, Rect, RgbaColor,
    SessionBackend, SessionMode, SettleOptions, SkydiveError, StepOutcome, TypeInputMode, UiNode,
    UiRole, WindowInfo,
};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Debug)]
struct ResolvedTarget {
    point: Point,
    bounds: Option<Rect>,
    backend_ref: Option<String>,
    actions: Vec<String>,
    role: Option<UiRole>,
    name: String,
    checked: Option<bool>,
    menu_path: Option<Vec<String>>,
    window_id: Option<u64>,
    scroll_bounds: Option<Rect>,
}

#[derive(Debug, Default)]
struct BatchContext {
    active_window_id: Option<u64>,
    active_window_title: Option<String>,
    active_window_class: Option<String>,
    active_window_pid: Option<u32>,
    ui_mutated: bool,
    undo_hint: Option<String>,
}

impl BatchContext {
    fn make_focus_hint(&self, include_text: bool) -> A11yFocusHint {
        A11yFocusHint {
            active_window_pid: self.active_window_pid,
            active_window_title: self.active_window_title.clone(),
            active_window_class: self.active_window_class.clone(),
            include_text,
            force_fresh: true,
            ..Default::default()
        }
    }
}

pub struct BatchExecReport {
    pub steps: Vec<StepOutcome>,
    pub undo_hint: Option<String>,
}

pub struct BatchExecutor;

impl BatchExecutor {
    #[allow(clippy::too_many_arguments)]
    pub async fn execute(
        backend: &SessionBackend,
        mode: SessionMode,
        actions: &[ActionOp],
        windows: &[WindowInfo],
        snapshot_history: &[Arc<FusionSnapshot>],
        cursor_cfg: &CursorConfig,
        cancel: &AtomicBool,
    ) -> Result<BatchExecReport, SkydiveError> {
        let mut outcomes = Vec::with_capacity(actions.len());
        let focused = windows.iter().find(|w| w.focused);
        let mut bctx = BatchContext {
            active_window_id: focused.map(|w| w.id),
            active_window_title: focused.map(|w| w.title.clone()),
            active_window_class: focused.map(|w| w.app_class.clone()),
            active_window_pid: focused.and_then(|w| w.pid),
            ui_mutated: false,
            undo_hint: None,
        };

        for (index, op) in actions.iter().enumerate() {
            if cancel.load(Ordering::SeqCst) {
                let _ = backend.input.release_all().await;
                let _ = backend.overlay.clear_cursor().await;
                return Err(SkydiveError::EmergencyStopped {
                    completed_steps: outcomes.len(),
                });
            }

            let outcome = Self::execute_one(
                index,
                op,
                backend,
                mode,
                windows,
                &mut bctx,
                snapshot_history,
                cursor_cfg,
                cancel,
            )
            .await;

            match outcome {
                Ok(step) => outcomes.push(step),
                Err(SkydiveError::EmergencyStopped { .. }) => {
                    let _ = backend.input.release_all().await;
                    let _ = backend.overlay.clear_cursor().await;
                    return Err(SkydiveError::EmergencyStopped {
                        completed_steps: outcomes.len(),
                    });
                }
                Err(e) => {
                    let _ = backend.input.release_all().await;
                    let _ = backend.overlay.clear_cursor().await;
                    return Err(e);
                }
            }
        }

        let _ = backend.overlay.clear_cursor().await;
        Ok(BatchExecReport {
            steps: outcomes,
            undo_hint: bctx.undo_hint,
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_one(
        index: usize,
        op: &ActionOp,
        backend: &SessionBackend,
        _mode: SessionMode,
        windows: &[WindowInfo],
        bctx: &mut BatchContext,
        snapshot_history: &[Arc<FusionSnapshot>],
        cursor_cfg: &CursorConfig,
        cancel: &AtomicBool,
    ) -> Result<StepOutcome, SkydiveError> {
        match op {
            ActionOp::Click {
                target,
                button,
                prefer_semantic,
            } => {
                let res = resolve_target(target, backend, snapshot_history, bctx).await?;
                // Closed menu items have no on-screen box; invoke directly via A11y and NEVER fall
                // back to clicking invalid/off-screen coordinates if A11y invoke fails!
                if res.menu_path.is_some() {
                    if let Some(bref) = &res.backend_ref {
                        let act = pick_click_action(&res.actions).unwrap_or("click");
                        if backend.a11y.invoke_action(bref, act).await.unwrap_or(false) {
                            bctx.ui_mutated = true;
                            return Ok(StepOutcome {
                                index,
                                op: "click".into(),
                                method: format!("a11y_menu:{act}"),
                                resolved_point: Some(res.point),
                                ok: true,
                            });
                        }
                    }
                    return Err(SkydiveError::BackendUnavailable(format!(
                        "closed menu item '{}' could not be invoked via accessibility action",
                        res.name
                    )));
                }

                let cursor_label = if res.name.is_empty() {
                    "Clicking".to_string()
                } else {
                    format!("Clicking \"{}\"", res.name)
                };
                let _ = backend
                    .overlay
                    .show_cursor(
                        res.point,
                        &cursor_label,
                        cursor_cfg.style,
                        RgbaColor::CYAN,
                        cursor_cfg.glide,
                    )
                    .await;

                if *prefer_semantic && *button == MouseButton::Left {
                    if let Some(bref) = &res.backend_ref {
                        if let Some(act_name) = pick_click_action(&res.actions) {
                            if let Ok(true) = backend.a11y.invoke_action(bref, act_name).await {
                                let _ = backend.overlay.show_ripple(res.point, RgbaColor::CYAN).await;
                                bctx.ui_mutated = true;
                                return Ok(StepOutcome {
                                    index,
                                    op: "click".into(),
                                    method: format!("a11y:{act_name}"),
                                    resolved_point: Some(res.point),
                                    ok: true,
                                });
                            }
                        }
                    }
                }

                // Skyfall occlusion & in-view verification before posting pointer click.
                verify_in_view(&res)?;
                ensure_not_occluded(backend, res.point, res.window_id.or(bctx.active_window_id))
                    .await?;

                if let Some(wid) = res.window_id {
                    let _ = backend.input.focus_device_to_window(wid).await;
                }
                let _ = backend.overlay.show_ripple(res.point, RgbaColor::CYAN).await;
                backend.input.click(res.point, *button, 1).await?;
                backend.a11y.invalidate_cache();
                bctx.ui_mutated = true;
                Ok(StepOutcome {
                    index,
                    op: "click".into(),
                    method: format!("pointer:{button:?}"),
                    resolved_point: Some(res.point),
                    ok: true,
                })
            }
            ActionOp::DoubleClick { target } => {
                let res = resolve_target(target, backend, snapshot_history, bctx).await?;
                verify_in_view(&res)?;
                ensure_not_occluded(backend, res.point, res.window_id.or(bctx.active_window_id))
                    .await?;
                let _ = backend
                    .overlay
                    .show_cursor(
                        res.point,
                        "Double-clicking",
                        cursor_cfg.style,
                        RgbaColor::CYAN,
                        cursor_cfg.glide,
                    )
                    .await;
                let _ = backend.overlay.show_ripple(res.point, RgbaColor::CYAN).await;
                backend.input.click(res.point, MouseButton::Left, 2).await?;
                backend.a11y.invalidate_cache();
                bctx.ui_mutated = true;
                Ok(StepOutcome {
                    index,
                    op: "double_click".into(),
                    method: "pointer:left_x2".into(),
                    resolved_point: Some(res.point),
                    ok: true,
                })
            }
            ActionOp::TripleClick { target } => {
                let res = resolve_target(target, backend, snapshot_history, bctx).await?;
                verify_in_view(&res)?;
                ensure_not_occluded(backend, res.point, res.window_id.or(bctx.active_window_id))
                    .await?;
                let _ = backend
                    .overlay
                    .show_cursor(
                        res.point,
                        "Triple-clicking",
                        cursor_cfg.style,
                        RgbaColor::CYAN,
                        cursor_cfg.glide,
                    )
                    .await;
                let _ = backend.overlay.show_ripple(res.point, RgbaColor::CYAN).await;
                backend.input.click(res.point, MouseButton::Left, 3).await?;
                backend.a11y.invalidate_cache();
                bctx.ui_mutated = true;
                Ok(StepOutcome {
                    index,
                    op: "triple_click".into(),
                    method: "pointer:left_x3".into(),
                    resolved_point: Some(res.point),
                    ok: true,
                })
            }
            ActionOp::RightClick { target } => {
                let res = resolve_target(target, backend, snapshot_history, bctx).await?;
                verify_in_view(&res)?;
                ensure_not_occluded(backend, res.point, res.window_id.or(bctx.active_window_id))
                    .await?;
                let _ = backend
                    .overlay
                    .show_cursor(
                        res.point,
                        "Right-clicking",
                        cursor_cfg.style,
                        RgbaColor::CYAN,
                        cursor_cfg.glide,
                    )
                    .await;
                let _ = backend.overlay.show_ripple(res.point, RgbaColor::CYAN).await;
                backend.input.click(res.point, MouseButton::Right, 1).await?;
                backend.a11y.invalidate_cache();
                bctx.ui_mutated = true;
                Ok(StepOutcome {
                    index,
                    op: "right_click".into(),
                    method: "pointer:right".into(),
                    resolved_point: Some(res.point),
                    ok: true,
                })
            }
            ActionOp::Hover { target } => {
                let res = resolve_target(target, backend, snapshot_history, bctx).await?;
                let _ = backend
                    .overlay
                    .show_cursor(
                        res.point,
                        "Hovering",
                        cursor_cfg.style,
                        RgbaColor::CYAN,
                        cursor_cfg.glide,
                    )
                    .await;
                backend.input.move_to(res.point).await?;
                Ok(StepOutcome {
                    index,
                    op: "hover".into(),
                    method: "pointer:move".into(),
                    resolved_point: Some(res.point),
                    ok: true,
                })
            }
            ActionOp::Drag {
                from,
                to,
                duration_ms,
            } => {
                let r_from = resolve_target(from, backend, snapshot_history, bctx).await?;
                let r_to = resolve_target(to, backend, snapshot_history, bctx).await?;
                ensure_not_occluded(backend, r_from.point, r_from.window_id.or(bctx.active_window_id))
                    .await?;
                let _ = backend
                    .overlay
                    .show_cursor(
                        r_to.point,
                        "Dragging",
                        cursor_cfg.style,
                        RgbaColor::CYAN,
                        cursor_cfg.glide,
                    )
                    .await;
                backend
                    .input
                    .drag(r_from.point, r_to.point, *duration_ms, cancel)
                    .await?;
                backend.a11y.invalidate_cache();
                bctx.ui_mutated = true;
                Ok(StepOutcome {
                    index,
                    op: "drag".into(),
                    method: "pointer:drag".into(),
                    resolved_point: Some(r_to.point),
                    ok: true,
                })
            }
            ActionOp::DrawLines {
                target,
                lines,
                step_ms,
            } => {
                // Skyfall `drag`: normalized [0..1, 0..1] polylines clamped strictly inside target control!
                if lines.is_empty() || lines.len() > 200 {
                    return Err(SkydiveError::InvalidInput(
                        "draw_lines requires 1..=200 strokes".into(),
                    ));
                }
                let total_pts: usize = lines.iter().map(|l| l.len()).sum();
                if total_pts == 0 || total_pts > 4000 {
                    return Err(SkydiveError::InvalidInput(
                        "draw_lines total points must be 1..=4000".into(),
                    ));
                }
                let res = resolve_target(target, backend, snapshot_history, bctx).await?;
                let rect = res.bounds.ok_or_else(|| {
                    SkydiveError::InvalidInput("draw_lines target must resolve to an element with bounds".into())
                })?;
                let visible = res
                    .scroll_bounds
                    .map(|sb| rect.clamp_to(sb))
                    .unwrap_or(rect);
                if !visible.is_non_empty() {
                    return Err(SkydiveError::ElementNotFound(
                        "draw_lines target is scrolled out of view".into(),
                    ));
                }
                ensure_not_occluded(backend, visible.center(), res.window_id.or(bctx.active_window_id))
                    .await?;
                let _ = backend
                    .overlay
                    .show_cursor(
                        visible.center(),
                        "Drawing",
                        cursor_cfg.style,
                        RgbaColor::CYAN,
                        cursor_cfg.glide,
                    )
                    .await;
                for stroke in lines {
                    if stroke.len() < 2 {
                        continue;
                    }
                    let pts: Vec<Point> = stroke
                        .iter()
                        .map(|[nx, ny]| {
                            let cx = nx.clamp(0.0, 1.0);
                            let cy = ny.clamp(0.0, 1.0);
                            Point {
                                x: visible.x
                                    + (cx * visible.width.saturating_sub(1) as f32).round() as i32,
                                y: visible.y
                                    + (cy * visible.height.saturating_sub(1) as f32).round() as i32,
                            }
                        })
                        .collect();
                    backend.input.draw_polyline(&pts, *step_ms, cancel).await?;
                }
                backend.a11y.invalidate_cache();
                bctx.ui_mutated = true;
                Ok(StepOutcome {
                    index,
                    op: "draw_lines".into(),
                    method: format!("pointer:draw_{}_strokes", lines.len()),
                    resolved_point: Some(visible.center()),
                    ok: true,
                })
            }
            ActionOp::Scroll { target, dx, dy } => {
                let pt = if let Some(t) = target {
                    resolve_target(t, backend, snapshot_history, bctx).await?.point
                } else {
                    let geom = backend.display.screen_geometry().await?;
                    Point {
                        x: (geom.width / 2) as i32,
                        y: (geom.height / 2) as i32,
                    }
                };
                let dir_label = if *dy < 0 {
                    "Scrolling ↓"
                } else if *dy > 0 {
                    "Scrolling ↑"
                } else {
                    "Scrolling"
                };
                let _ = backend
                    .overlay
                    .show_cursor(pt, dir_label, cursor_cfg.style, RgbaColor::CYAN, cursor_cfg.glide)
                    .await;
                backend.input.scroll(pt, *dx, *dy).await?;
                backend.a11y.invalidate_cache();
                bctx.ui_mutated = true;
                Ok(StepOutcome {
                    index,
                    op: "scroll".into(),
                    method: "pointer:scroll".into(),
                    resolved_point: Some(pt),
                    ok: true,
                })
            }
            ActionOp::TypeText {
                text,
                target,
                clear_first,
                prefer_semantic,
                input_mode,
            } => {
                let mut target_win_class: Option<String> = bctx.active_window_class.clone();
                let mut resolved_pt = None;

                if let Some(t) = target {
                    let res = resolve_target(t, backend, snapshot_history, bctx).await?;
                    resolved_pt = Some(res.point);
                    if let Some(wid) = res.window_id {
                        bctx.active_window_id = Some(wid);
                        if let Some(w) = windows.iter().find(|w| w.id == wid) {
                            target_win_class = Some(w.app_class.clone());
                            bctx.active_window_title = Some(w.title.clone());
                            bctx.active_window_class = target_win_class.clone();
                            bctx.active_window_pid = w.pid;
                        }
                    }

                    let _ = backend
                        .overlay
                        .show_cursor(
                            res.point,
                            "Typing…",
                            cursor_cfg.style,
                            RgbaColor::CYAN,
                            cursor_cfg.glide,
                        )
                        .await;

                    if *prefer_semantic && matches!(res.role, Some(UiRole::TextField)) {
                        if let Some(bref) = &res.backend_ref {
                            if let Ok(true) =
                                backend.a11y.set_text(bref, text, *clear_first).await
                            {
                                bctx.ui_mutated = true;
                                bctx.undo_hint = Some("Ctrl+z (undo typing)".into());
                                return Ok(StepOutcome {
                                    index,
                                    op: "type_text".into(),
                                    method: "a11y:editable_text_verified".into(),
                                    resolved_point: resolved_pt,
                                    ok: true,
                                });
                            }
                        }
                    }

                    verify_in_view(&res)?;
                    ensure_not_occluded(
                        backend,
                        res.point,
                        res.window_id.or(bctx.active_window_id),
                    )
                    .await?;
                    if let Some(wid) = res.window_id {
                        let _ = backend.input.focus_device_to_window(wid).await;
                    }
                    backend.input.click(res.point, MouseButton::Left, 1).await?;
                    tokio::time::sleep(Duration::from_millis(45)).await;
                }

                if *clear_first {
                    backend.input.key_combo("Ctrl+a").await?;
                    tokio::time::sleep(Duration::from_millis(25)).await;
                    backend.input.key_combo("BackSpace").await?;
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }

                backend
                    .input
                    .type_text(text, target_win_class.as_deref(), *input_mode, cancel)
                    .await?;
                backend.a11y.invalidate_cache();
                bctx.ui_mutated = true;
                bctx.undo_hint = Some("Ctrl+z (undo typing)".into());
                Ok(StepOutcome {
                    index,
                    op: "type_text".into(),
                    method: match input_mode {
                        TypeInputMode::Keys => "input:keys_ime_guarded".into(),
                        TypeInputMode::Auto | TypeInputMode::Paste => "input:clipboard_paste".into(),
                    },
                    resolved_point: resolved_pt,
                    ok: true,
                })
            }
            ActionOp::Key { combo } => {
                backend.input.key_combo(combo).await?;
                backend.a11y.invalidate_cache();
                bctx.ui_mutated = true;
                if combo.eq_ignore_ascii_case("ctrl+w") {
                    bctx.undo_hint = Some("Ctrl+Shift+t (reopen tab)".into());
                }
                Ok(StepOutcome {
                    index,
                    op: "key".into(),
                    method: format!("input:key:{combo}"),
                    resolved_point: None,
                    ok: true,
                })
            }
            ActionOp::FocusWindow {
                window_id,
                title_contains,
            } => {
                let live_windows = backend.display.list_windows().await?;
                let matched = if let Some(id) = window_id {
                    live_windows
                        .iter()
                        .find(|w| w.id == *id)
                        .cloned()
                        .map(|w| (w.id, Some(w.title), Some(w.app_class), w.pid))
                        .unwrap_or((*id, None, None, None))
                } else if let Some(needle) = title_contains {
                    let lower = needle.to_ascii_lowercase();
                    live_windows
                        .iter()
                        .find(|w| {
                            w.title.to_ascii_lowercase().contains(&lower)
                                || w.app_class.to_ascii_lowercase().contains(&lower)
                        })
                        .map(|w| (w.id, Some(w.title.clone()), Some(w.app_class.clone()), w.pid))
                        .ok_or_else(|| {
                            SkydiveError::ElementNotFound(format!(
                                "window matching '{needle}'"
                            ))
                        })?
                } else {
                    return Err(SkydiveError::InvalidInput(
                        "focus_window requires window_id or title_contains".into(),
                    ));
                };
                let (wid, win_title, win_class, win_pid) = matched;
                backend.display.focus_window(wid).await?;
                let _ = backend.input.focus_device_to_window(wid).await;
                bctx.active_window_id = Some(wid);
                if win_title.is_some() {
                    bctx.active_window_title = win_title;
                }
                if win_class.is_some() {
                    bctx.active_window_class = win_class;
                }
                if win_pid.is_some() {
                    bctx.active_window_pid = win_pid;
                }
                backend.a11y.invalidate_cache();
                bctx.ui_mutated = true;
                Ok(StepOutcome {
                    index,
                    op: "focus_window".into(),
                    method: format!("window:{wid}"),
                    resolved_point: None,
                    ok: true,
                })
            }
            ActionOp::LaunchApp { command, args, .. } => {
                let pid = backend.display.launch_app(command, args).await?;
                backend.a11y.invalidate_cache();
                bctx.ui_mutated = true;
                Ok(StepOutcome {
                    index,
                    op: "launch_app".into(),
                    method: format!("launch:pid={pid:?}"),
                    resolved_point: None,
                    ok: true,
                })
            }
            ActionOp::OpenUrl { url, browser } => {
                let valid = validate_http_url(url).ok_or_else(|| {
                    SkydiveError::InvalidInput(format!(
                        "only http:// and https:// URLs are allowed (got '{url}')"
                    ))
                })?;
                if let Some(b) = browser.as_deref() {
                    if !is_allowed_browser_binary(b) {
                        return Err(SkydiveError::PolicyBlocked(format!(
                            "browser '{b}' is not in the allowed browser binary list"
                        )));
                    }
                }
                let cmd = browser.as_deref().unwrap_or("xdg-open");
                let pid = backend.display.launch_app(cmd, &[valid.clone()]).await?;
                backend.a11y.invalidate_cache();
                bctx.ui_mutated = true;
                Ok(StepOutcome {
                    index,
                    op: "open_url".into(),
                    method: format!("url:{cmd}:pid={pid:?}"),
                    resolved_point: None,
                    ok: true,
                })
            }
            ActionOp::SetSwitch { target, on } => {
                // Skyfall `Switches.swift`: inspect live checked state first; click ONLY when it differs!
                let res = resolve_target(target, backend, snapshot_history, bctx).await?;
                if let Some(current) = res.checked {
                    if current == *on {
                        return Ok(StepOutcome {
                            index,
                            op: "set_switch".into(),
                            method: format!("already_{}", if current { "on" } else { "off" }),
                            resolved_point: Some(res.point),
                            ok: true,
                        });
                    }
                }
                let label = format!("Turning {} \"{}\"", if *on { "on" } else { "off" }, res.name);
                let _ = backend
                    .overlay
                    .show_cursor(
                        res.point,
                        &label,
                        cursor_cfg.style,
                        RgbaColor::CYAN,
                        cursor_cfg.glide,
                    )
                    .await;
                if let Some(bref) = &res.backend_ref {
                    if let Some(act_name) = pick_click_action(&res.actions) {
                        if let Ok(true) = backend.a11y.invoke_action(bref, act_name).await {
                            let _ = backend.overlay.show_ripple(res.point, RgbaColor::CYAN).await;
                            bctx.ui_mutated = true;
                            return Ok(StepOutcome {
                                index,
                                op: "set_switch".into(),
                                method: format!("a11y:{act_name}"),
                                resolved_point: Some(res.point),
                                ok: true,
                            });
                        }
                    }
                }
                verify_in_view(&res)?;
                ensure_not_occluded(backend, res.point, res.window_id.or(bctx.active_window_id))
                    .await?;
                backend.input.click(res.point, MouseButton::Left, 1).await?;
                backend.a11y.invalidate_cache();
                bctx.ui_mutated = true;
                Ok(StepOutcome {
                    index,
                    op: "set_switch".into(),
                    method: format!("pointer:toggle_to_{}", if *on { "on" } else { "off" }),
                    resolved_point: Some(res.point),
                    ok: true,
                })
            }
            ActionOp::ChooseMenu { command } => {
                let needle = command.trim().to_ascii_lowercase();
                // Check latest snapshot closed menus first (unless UI already mutated), else live walk.
                let mut candidates = if !bctx.ui_mutated {
                    snapshot_history
                        .last()
                        .map(|s| s.closed_menus.clone())
                        .unwrap_or_default()
                } else {
                    Vec::new()
                };
                if candidates.is_empty() {
                    if let Some(pid) = bctx.active_window_pid {
                        candidates = backend.a11y.list_closed_menus(pid, 300).await.unwrap_or_default();
                    }
                }
                let hit = candidates
                    .into_iter()
                    .find(|m| {
                        m.enabled
                            && (m.name.to_ascii_lowercase() == needle
                                || m.shown_name().to_ascii_lowercase() == needle
                                || m.shown_name()
                                    .replace(" › ", " ")
                                    .to_ascii_lowercase()
                                    == needle)
                    })
                    .ok_or_else(|| {
                        SkydiveError::ElementNotFound(format!("closed menu command '{command}'"))
                    })?;
                let ok = backend.a11y.invoke_action(&hit.backend_ref, "click").await?;
                bctx.ui_mutated = true;
                Ok(StepOutcome {
                    index,
                    op: "choose_menu".into(),
                    method: format!("a11y_menu:{}", hit.shown_name()),
                    resolved_point: Some(hit.bounds.center()),
                    ok,
                })
            }
            ActionOp::WaitSettled {
                quiet_ms,
                timeout_ms,
                window_id,
                region,
            } => {
                let opts = SettleOptions {
                    window_id: window_id.or(bctx.active_window_id),
                    region: *region,
                };
                let settled = backend
                    .display
                    .wait_settled(*quiet_ms, *timeout_ms, opts, cancel)
                    .await?;
                if cancel.load(Ordering::SeqCst) {
                    return Err(SkydiveError::EmergencyStopped {
                        completed_steps: index,
                    });
                }
                Ok(StepOutcome {
                    index,
                    op: "wait_settled".into(),
                    method: if settled {
                        "damage:settled".into()
                    } else {
                        "damage:timeout".into()
                    },
                    resolved_point: None,
                    ok: settled,
                })
            }
            ActionOp::WaitForElement {
                role,
                name_contains,
                timeout_ms,
            } => {
                let found = wait_for_element(
                    backend,
                    role.clone(),
                    name_contains,
                    *timeout_ms,
                    bctx,
                    cancel,
                )
                .await?;
                Ok(StepOutcome {
                    index,
                    op: "wait_for_element".into(),
                    method: format!("a11y:found:{}", found.name),
                    resolved_point: Some(found.bounds.center()),
                    ok: true,
                })
            }
            ActionOp::A11yAction {
                element_id,
                action_name,
            } => {
                let el = find_element_in_history(snapshot_history, element_id)
                    .ok_or_else(|| SkydiveError::ElementNotFound(element_id.clone()))?;
                let ok = backend
                    .a11y
                    .invoke_action(&el.backend_ref, action_name)
                    .await?;
                bctx.ui_mutated = true;
                Ok(StepOutcome {
                    index,
                    op: "a11y_action".into(),
                    method: format!("a11y:{action_name}"),
                    resolved_point: Some(el.bounds.center()),
                    ok,
                })
            }
        }
    }
}

fn verify_in_view(res: &ResolvedTarget) -> Result<(), SkydiveError> {
    if let Some(sb) = res.scroll_bounds {
        if sb.is_non_empty() && !sb.contains(res.point) {
            return Err(SkydiveError::ElementNotFound(format!(
                "control '{}' is scrolled out of view; scroll before clicking",
                res.name
            )));
        }
    }
    Ok(())
}

async fn ensure_not_occluded(
    backend: &SessionBackend,
    pt: Point,
    target_window_id: Option<u64>,
) -> Result<(), SkydiveError> {
    if let Ok(Some(covering)) = backend
        .display
        .window_covering_point(pt, target_window_id)
        .await
    {
        return Err(SkydiveError::PolicyBlocked(format!(
            "target point ({}, {}) is covered by another window '{}' ({}); focus the target window first",
            pt.x, pt.y, covering.title, covering.app_class
        )));
    }
    Ok(())
}

fn find_element_in_history<'a>(
    history: &'a [Arc<FusionSnapshot>],
    element_id: &str,
) -> Option<&'a UiNode> {
    for snap in history.iter().rev() {
        if let Some(el) = snap.by_id.get(element_id) {
            return Some(el);
        }
    }
    None
}

async fn resolve_target(
    target: &ActionTarget,
    backend: &SessionBackend,
    snapshot_history: &[Arc<FusionSnapshot>],
    bctx: &BatchContext,
) -> Result<ResolvedTarget, SkydiveError> {
    match target {
        ActionTarget::Point { x, y } => Ok(ResolvedTarget {
            point: Point { x: *x, y: *y },
            bounds: None,
            backend_ref: None,
            actions: Vec::new(),
            role: None,
            name: String::new(),
            checked: None,
            menu_path: None,
            window_id: None,
            scroll_bounds: None,
        }),
        ActionTarget::ElementId { element_id } => {
            let cached = find_element_in_history(snapshot_history, element_id)
                .ok_or_else(|| SkydiveError::ElementNotFound(element_id.clone()))?;

            // Closed menu items have no on-screen box; use cached metadata directly.
            if cached.menu_path.is_some() {
                return Ok(resolved_from_node(cached.clone()));
            }

            // Skyfall exact relocation: verify live node via AT-SPI2 before acting!
            if !cached.backend_ref.is_empty() && !cached.backend_ref.starts_with("ocr|") {
                match backend.a11y.resolve_node(&cached.backend_ref).await {
                    Ok(Some(mut live)) if live.bounds.is_non_empty() => {
                        // Guard against TOCTOU label/role mutation between preflight and execution!
                        let role_changed = live.role != cached.role;
                        let button_label_mutated = !cached.name.is_empty()
                            && !live.name.is_empty()
                            && !live.role.is_text_input()
                            && !live.name.eq_ignore_ascii_case(&cached.name);
                        if role_changed || button_label_mutated {
                            return Err(SkydiveError::ElementNotFound(format!(
                                "element '{element_id}' changed since last observation (was {:?} '{}', now {:?} '{}'); re-observe before acting",
                                cached.role, cached.name, live.role, live.name
                            )));
                        }
                        live.id = cached.id.clone();
                        live.window_id = live.window_id.or(cached.window_id);
                        live.scroll_bounds = live.scroll_bounds.or(cached.scroll_bounds);
                        return Ok(resolved_from_node(live));
                    }
                    _ => {
                        // Node reference went stale; attempt unique relocation on fresh targeted tree!
                        let budget = skydive_core::A11yWalkBudget {
                            max_nodes: 300,
                            max_depth: 20,
                            budget_ms: 250,
                        };
                        let hint = bctx.make_focus_hint(false);
                        if let Ok(live_nodes) =
                            backend.a11y.snapshot_tree_with_hint(&budget, Some(&hint)).await
                        {
                            if let Some(relocated) = relocate_node(cached, &live_nodes) {
                                return Ok(resolved_from_node(relocated));
                            }
                        }
                        // Never silently click dead coordinates of a vanished AT-SPI2 element!
                        return Err(SkydiveError::ElementNotFound(format!(
                            "element '{element_id}' ('{}') is no longer present on screen; re-observe before acting",
                            cached.name
                        )));
                    }
                }
            }

            Ok(resolved_from_node(cached.clone()))
        }
        ActionTarget::Query {
            role,
            name_contains,
            near_text,
        } => {
            let needle = name_contains.to_ascii_lowercase();
            // When no earlier step in this batch has mutated UI, reuse latest snapshot (including
            // static_items so `near_text` can anchor on row labels/headings!) and verify live.
            if !bctx.ui_mutated {
                if let Some(snap) = snapshot_history.last() {
                    if let Some(hit) = pick_query_match(
                        &snap.elements,
                        &snap.static_items,
                        role.as_ref(),
                        &needle,
                        near_text.as_deref(),
                    ) {
                        if !hit.backend_ref.is_empty() && !hit.backend_ref.starts_with("ocr|") {
                            if let Ok(Some(mut live)) =
                                backend.a11y.resolve_node(&hit.backend_ref).await
                            {
                                if live.bounds.is_non_empty()
                                    && live.role == hit.role
                                    && live.name.to_ascii_lowercase().contains(&needle)
                                {
                                    live.id = hit.id.clone();
                                    live.window_id = live.window_id.or(hit.window_id);
                                    live.scroll_bounds = live.scroll_bounds.or(hit.scroll_bounds);
                                    return Ok(resolved_from_node(live));
                                }
                            }
                        } else {
                            return Ok(resolved_from_node(hit.clone()));
                        }
                    }
                }
            }
            let budget = skydive_core::A11yWalkBudget {
                max_nodes: 400,
                max_depth: 20,
                budget_ms: 400,
            };
            let hint = bctx.make_focus_hint(near_text.is_some());
            let live_nodes = backend
                .a11y
                .snapshot_tree_with_hint(&budget, Some(&hint))
                .await?;
            let (interactive, statics): (Vec<UiNode>, Vec<UiNode>) = live_nodes
                .into_iter()
                .partition(|n| !n.is_static_text && !n.is_heading);
            let hit = pick_query_match(
                &interactive,
                &statics,
                role.as_ref(),
                &needle,
                near_text.as_deref(),
            )
            .cloned()
            .ok_or_else(|| {
                SkydiveError::ElementNotFound(format!(
                    "query role={role:?} name_contains='{name_contains}'"
                ))
            })?;
            Ok(resolved_from_node(hit))
        }
    }
}

fn resolved_from_node(node: UiNode) -> ResolvedTarget {
    ResolvedTarget {
        point: node.bounds.center(),
        bounds: Some(node.bounds),
        backend_ref: if node.backend_ref.is_empty() {
            None
        } else {
            Some(node.backend_ref)
        },
        actions: node.actions,
        role: Some(node.role),
        name: node.name,
        checked: node.checked,
        menu_path: node.menu_path,
        window_id: node.window_id,
        scroll_bounds: node.scroll_bounds,
    }
}

/// Ported from Skyfall `ScreenCandidates.swift::relocate`:
/// finds the same control after a layout shift (unique role+label or within 24px tolerance).
fn relocate_node(target: &UiNode, live: &[UiNode]) -> Option<UiNode> {
    let candidates: Vec<&UiNode> = live
        .iter()
        .filter(|n| n.bounds.is_non_empty() && n.role == target.role && n.name == target.name)
        .collect();
    if candidates.is_empty() {
        return None;
    }
    if candidates.len() == 1 {
        return Some(candidates[0].clone());
    }
    let tc = target.bounds.center();
    let nearest = candidates.into_iter().min_by_key(|n| {
        let c = n.bounds.center();
        let dx = (c.x - tc.x) as i64;
        let dy = (c.y - tc.y) as i64;
        dx * dx + dy * dy
    })?;
    let nc = nearest.bounds.center();
    let dist_sq = ((nc.x - tc.x) as i64).pow(2) + ((nc.y - tc.y) as i64).pow(2);
    if dist_sq <= 24 * 24 {
        Some(nearest.clone())
    } else {
        None
    }
}

/// Ported from Skyfall `ScreenCandidates.swift::settleTwin`:
/// disambiguates controls sharing the same name by proximity to a `near_text` row/card anchor
/// (searches both interactive elements and static text/headings!).
fn pick_query_match<'a>(
    nodes: &'a [UiNode],
    static_items: &'a [UiNode],
    role: Option<&UiRole>,
    needle_lower: &str,
    near_text: Option<&str>,
) -> Option<&'a UiNode> {
    let matches: Vec<&UiNode> = nodes
        .iter()
        .filter(|n| {
            n.bounds.is_non_empty()
                && role.map_or(true, |r| *r == n.role)
                && n.name.to_ascii_lowercase().contains(needle_lower)
        })
        .collect();
    if matches.len() <= 1 {
        return matches.first().copied();
    }
    if let Some(near) = near_text.map(str::trim).filter(|s| !s.is_empty()) {
        let near_l = near.to_ascii_lowercase();
        let anchor = static_items
            .iter()
            .chain(nodes.iter())
            .find(|n| {
                n.bounds.is_non_empty()
                    && n.name.to_ascii_lowercase().contains(&near_l)
                    && !n.name.to_ascii_lowercase().contains(needle_lower)
            });
        if let Some(anchor) = anchor {
            return matches
                .into_iter()
                .min_by_key(|cand| spatial_distance_score(cand.bounds, anchor.bounds));
        }
    }
    matches.first().copied()
}

fn spatial_distance_score(a: Rect, b: Rect) -> i64 {
    let ax1 = a.x + a.width as i32;
    let ay1 = a.y + a.height as i32;
    let bx1 = b.x + b.width as i32;
    let by1 = b.y + b.height as i32;
    let dx = 0.max((a.x - bx1).max(b.x - ax1)) as f64;
    let dy = 0.max((a.y - by1).max(b.y - ay1)) as f64;
    let line_penalty = ((a.center().y - b.center().y).abs() as f64) * 0.5;
    ((dx * dx + dy * dy).sqrt() + line_penalty) as i64
}

async fn wait_for_element(
    backend: &SessionBackend,
    role: Option<UiRole>,
    name_contains: &str,
    timeout_ms: u64,
    bctx: &BatchContext,
    cancel: &AtomicBool,
) -> Result<UiNode, SkydiveError> {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    let needle = name_contains.to_ascii_lowercase();
    let budget = skydive_core::A11yWalkBudget {
        max_nodes: 300,
        max_depth: 20,
        budget_ms: 250,
    };

    loop {
        if cancel.load(Ordering::SeqCst) {
            return Err(SkydiveError::EmergencyStopped { completed_steps: 0 });
        }
        let hint = bctx.make_focus_hint(false);
        if let Ok(nodes) = backend
            .a11y
            .snapshot_tree_with_hint(&budget, Some(&hint))
            .await
        {
            if let Some(hit) = nodes.into_iter().find(|n| {
                n.bounds.is_non_empty()
                    && role.as_ref().map_or(true, |r| *r == n.role)
                    && n.name.to_ascii_lowercase().contains(&needle)
            }) {
                return Ok(hit);
            }
        }
        if Instant::now() >= deadline {
            return Err(SkydiveError::Timeout(format!(
                "timed out waiting for element '{name_contains}'"
            )));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn pick_click_action(actions: &[String]) -> Option<&str> {
    for preferred in ["click", "press", "activate", "jump", "toggle"] {
        if let Some(found) = actions.iter().find(|a| a.eq_ignore_ascii_case(preferred)) {
            return Some(found.as_str());
        }
    }
    None
}
