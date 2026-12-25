use skydive_core::{
    ActionOp, IsolationHint, RoutingConfig, SessionMode, TargetSelector, UserActivity,
};
use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone)]
pub struct RouteDecision {
    pub mode: SessionMode,
    pub reason: String,
}

/// Autonomous mode router: defaults to MainDesktop and routes to Sandbox automatically
/// when isolation, clean background launch, element ownership, or user typing avoidance applies.
#[derive(Debug, Default)]
pub struct ModeRouter {
    element_owners: HashMap<String, SessionMode>,
    main_windows: HashSet<u64>,
    sandbox_windows: HashSet<u64>,
}

impl ModeRouter {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record_snapshot_ownership(
        &mut self,
        mode: SessionMode,
        element_ids: &[String],
        window_ids: &[u64],
    ) {
        for id in element_ids {
            self.element_owners.insert(id.clone(), mode);
        }
        // Track window IDs per display independently so XID collisions between `:0`
        // and Xephyr `:N` never overwrite ownership across displays.
        let target_set = match mode {
            SessionMode::MainDesktop => &mut self.main_windows,
            SessionMode::Sandbox => &mut self.sandbox_windows,
        };
        target_set.clear();
        for &wid in window_ids {
            target_set.insert(wid);
        }
        // Bound map to prevent unbounded growth in long-running daemons.
        if self.element_owners.len() > 2000 {
            self.element_owners.retain(|_, m| *m == mode);
        }
    }

    pub fn owner_of_element(&self, id: &str) -> Option<SessionMode> {
        self.element_owners.get(id).copied()
    }

    pub fn owner_of_window(&self, wid: u64) -> Option<SessionMode> {
        let in_main = self.main_windows.contains(&wid);
        let in_sandbox = self.sandbox_windows.contains(&wid);
        match (in_main, in_sandbox) {
            (true, false) => Some(SessionMode::MainDesktop),
            (false, true) => Some(SessionMode::Sandbox),
            _ => None, // Unknown or colliding XID across both displays -> do not misroute!
        }
    }

    pub fn resolve_observe(
        &self,
        target: TargetSelector,
        zoom_element: Option<&str>,
        config: &RoutingConfig,
    ) -> RouteDecision {
        match target {
            TargetSelector::Main => RouteDecision {
                mode: SessionMode::MainDesktop,
                reason: "explicit target=main".to_string(),
            },
            TargetSelector::Sandbox => RouteDecision {
                mode: SessionMode::Sandbox,
                reason: "explicit target=sandbox".to_string(),
            },
            TargetSelector::Auto => {
                if let Some(el) = zoom_element {
                    if let Some(owner) = self.owner_of_element(el) {
                        return RouteDecision {
                            mode: owner,
                            reason: format!("auto-routed to {owner:?} owning element {el}"),
                        };
                    }
                }
                let default = if config.default_mode.eq_ignore_ascii_case("sandbox") {
                    SessionMode::Sandbox
                } else {
                    SessionMode::MainDesktop
                };
                RouteDecision {
                    mode: default,
                    reason: "auto default main desktop".to_string(),
                }
            }
        }
    }

    pub fn resolve_act(
        &self,
        target: TargetSelector,
        batch_isolation: IsolationHint,
        actions: &[ActionOp],
        user_activity: &UserActivity,
        sandbox_running: bool,
        config: &RoutingConfig,
    ) -> RouteDecision {
        match target {
            TargetSelector::Main => {
                return RouteDecision {
                    mode: SessionMode::MainDesktop,
                    reason: "explicit target=main".to_string(),
                }
            }
            TargetSelector::Sandbox => {
                return RouteDecision {
                    mode: SessionMode::Sandbox,
                    reason: "explicit target=sandbox".to_string(),
                }
            }
            TargetSelector::Auto => {}
        }

        if batch_isolation == IsolationHint::Isolated {
            return RouteDecision {
                mode: SessionMode::Sandbox,
                reason: "auto-routed to sandbox due to isolation_hint=isolated".to_string(),
            };
        }

        // Check if any action explicitly asks for isolated launch or targets an element/window owned by Sandbox.
        for op in actions {
            match op {
                ActionOp::LaunchApp { isolation_hint, .. } => {
                    if *isolation_hint == IsolationHint::Isolated {
                        return RouteDecision {
                            mode: SessionMode::Sandbox,
                            reason: "auto-routed app launch to sandbox (isolation_hint=isolated)"
                                .to_string(),
                        };
                    }
                    if *isolation_hint == IsolationHint::Auto
                        && batch_isolation != IsolationHint::Shared
                    {
                        if let Some(ago) = user_activity.last_physical_key_ms_ago {
                            if ago <= config.user_typing_quiet_ms {
                                return RouteDecision {
                                    mode: SessionMode::Sandbox,
                                    reason: format!(
                                        "auto-routed new app launch to sandbox (user actively typing {ago}ms ago)"
                                    ),
                                };
                            }
                        }
                    }
                }
                ActionOp::FocusWindow {
                    window_id: Some(wid),
                    ..
                } => {
                    if let Some(owner) = self.owner_of_window(*wid) {
                        if owner == SessionMode::Sandbox {
                            return RouteDecision {
                                mode: SessionMode::Sandbox,
                                reason: format!(
                                    "auto-routed to sandbox owning window_id={wid}"
                                ),
                            };
                        }
                    }
                }
                ActionOp::Click { target, .. }
                | ActionOp::DoubleClick { target }
                | ActionOp::TripleClick { target }
                | ActionOp::RightClick { target }
                | ActionOp::Hover { target }
                | ActionOp::SetSwitch { target, .. }
                | ActionOp::DrawLines { target, .. } => {
                    if let Some(owner) = self.owner_of_action_target(target) {
                        if owner == SessionMode::Sandbox {
                            return RouteDecision {
                                mode: SessionMode::Sandbox,
                                reason: "auto-routed to sandbox owning target element".to_string(),
                            };
                        }
                    }
                }
                ActionOp::Drag { from, to, .. } => {
                    if let Some(owner) = self
                        .owner_of_action_target(from)
                        .or_else(|| self.owner_of_action_target(to))
                    {
                        if owner == SessionMode::Sandbox {
                            return RouteDecision {
                                mode: SessionMode::Sandbox,
                                reason: "auto-routed to sandbox owning drag target element"
                                    .to_string(),
                            };
                        }
                    }
                }
                ActionOp::Scroll {
                    target: Some(target),
                    ..
                }
                | ActionOp::TypeText {
                    target: Some(target),
                    ..
                } => {
                    if let Some(owner) = self.owner_of_action_target(target) {
                        if owner == SessionMode::Sandbox {
                            return RouteDecision {
                                mode: SessionMode::Sandbox,
                                reason: "auto-routed to sandbox owning target element".to_string(),
                            };
                        }
                    }
                }
                ActionOp::A11yAction { element_id, .. } => {
                    if let Some(owner) = self.owner_of_element(element_id) {
                        if owner == SessionMode::Sandbox {
                            return RouteDecision {
                                mode: SessionMode::Sandbox,
                                reason: format!(
                                    "auto-routed to sandbox owning element {element_id}"
                                ),
                            };
                        }
                    }
                }
                _ => {}
            }
        }

        // Default to MainDesktop (even if sandbox exists in background, unless element/isolation selects sandbox).
        let _ = sandbox_running;
        RouteDecision {
            mode: SessionMode::MainDesktop,
            reason: "auto default main desktop".to_string(),
        }
    }

    pub fn resolve_guide(&self, target: TargetSelector, element_id: Option<&str>) -> RouteDecision {
        match target {
            TargetSelector::Main => RouteDecision {
                mode: SessionMode::MainDesktop,
                reason: "explicit target=main".to_string(),
            },
            TargetSelector::Sandbox => RouteDecision {
                mode: SessionMode::Sandbox,
                reason: "explicit target=sandbox".to_string(),
            },
            TargetSelector::Auto => {
                if let Some(eid) = element_id {
                    if let Some(owner) = self.owner_of_element(eid) {
                        return RouteDecision {
                            mode: owner,
                            reason: format!("auto-routed guidance to {owner:?} owning {eid}"),
                        };
                    }
                }
                RouteDecision {
                    mode: SessionMode::MainDesktop,
                    reason: "guidance defaults to main desktop".to_string(),
                }
            }
        }
    }

    fn owner_of_action_target(&self, target: &skydive_core::ActionTarget) -> Option<SessionMode> {
        match target {
            skydive_core::ActionTarget::ElementId { element_id } => {
                self.owner_of_element(element_id)
            }
            _ => None,
        }
    }
}
