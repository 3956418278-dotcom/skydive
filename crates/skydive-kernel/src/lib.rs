//! Pure OS-agnostic Skydive computer-use kernel.

pub mod executor;
pub mod guidance;
pub mod instant;
pub mod perception;
pub mod protocol;
pub mod router;
pub mod safety;
pub mod session;
pub mod window_text;

pub use protocol::{
    ClipboardRequest, DaemonPayload, DaemonRequest, DaemonResponse, PolicyCommand, SessionCommand,
    WaitRequest, WindowCommand,
};
pub use safety::{AuditLogger, PolicyEngine};
pub use session::SkydiveKernel;

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use skydive_core::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex as StdMutex};
    use tokio::sync::broadcast;

    struct MockDisplay {
        mode: SessionMode,
        windows: StdMutex<Vec<WindowInfo>>,
        covering: StdMutex<Option<WindowInfo>>,
    }

    #[async_trait]
    impl DisplayBackend for MockDisplay {
        fn mode(&self) -> SessionMode {
            self.mode
        }
        async fn screen_geometry(&self) -> Result<ScreenGeometry> {
            Ok(ScreenGeometry {
                width: 1920,
                height: 1080,
                scale_factor: 1.0,
            })
        }
        async fn capture_frame(&self, region: Option<Rect>) -> Result<RawFrame> {
            let (w, h) = match region {
                Some(r) => (r.width, r.height),
                None => (1920, 1080),
            };
            Ok(RawFrame {
                width: w,
                height: h,
                rgba: vec![200u8; (w * h * 4) as usize],
                captured_at_ms: 1,
                dirty_rects: vec![],
            })
        }
        async fn wait_settled(
            &self,
            _: u64,
            _: u64,
            _: SettleOptions,
            cancel: &AtomicBool,
        ) -> Result<bool> {
            Ok(!cancel.load(Ordering::SeqCst))
        }
        async fn list_windows(&self) -> Result<Vec<WindowInfo>> {
            Ok(self.windows.lock().unwrap().clone())
        }
        async fn focus_window(&self, _: u64) -> Result<()> {
            Ok(())
        }
        async fn move_resize_window(&self, _: u64, _: Rect) -> Result<()> {
            Ok(())
        }
        async fn set_window_state(&self, _: u64, _: WindowStateOp) -> Result<()> {
            Ok(())
        }
        async fn close_window(&self, _: u64) -> Result<()> {
            Ok(())
        }
        async fn launch_app(&self, _: &str, _: &[String]) -> Result<Option<u32>> {
            Ok(Some(4242))
        }
        async fn window_covering_point(
            &self,
            _: Point,
            _: Option<u64>,
        ) -> Result<Option<WindowInfo>> {
            Ok(self.covering.lock().unwrap().clone())
        }
        fn is_running(&self) -> bool {
            true
        }
        async fn shutdown(&self) -> Result<()> {
            Ok(())
        }
    }

    struct MockInput {
        clicks: AtomicUsize,
        releases: AtomicUsize,
        begins: AtomicUsize,
        ends: AtomicUsize,
    }

    #[async_trait]
    impl InputDriver for MockInput {
        async fn begin_session(&self) -> Result<()> {
            self.begins.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        async fn end_session(&self) -> Result<()> {
            self.ends.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        async fn move_to(&self, _: Point) -> Result<()> {
            Ok(())
        }
        async fn click(&self, _: Point, _: MouseButton, _: u8) -> Result<()> {
            self.clicks.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        async fn drag(&self, _: Point, _: Point, _: u64, _: &AtomicBool) -> Result<()> {
            Ok(())
        }
        async fn scroll(&self, _: Point, _: i32, _: i32) -> Result<()> {
            Ok(())
        }
        async fn type_text(
            &self,
            _: &str,
            _: Option<&str>,
            _: TypeInputMode,
            _: &AtomicBool,
        ) -> Result<()> {
            Ok(())
        }
        async fn key_combo(&self, _: &str) -> Result<()> {
            Ok(())
        }
        async fn focus_device_to_window(&self, _: u64) -> Result<()> {
            Ok(())
        }
        async fn release_all(&self) -> Result<()> {
            self.releases.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        async fn verify_cursor_isolation(&self) -> Result<bool> {
            Ok(true)
        }
    }

    struct MockA11y {
        nodes: StdMutex<Vec<UiNode>>,
        semantic_succeeds: AtomicBool,
    }

    #[async_trait]
    impl A11yProvider for MockA11y {
        async fn snapshot_tree(&self, _: &A11yWalkBudget) -> Result<Vec<UiNode>> {
            Ok(self.nodes.lock().unwrap().clone())
        }
        async fn resolve_node(&self, bref: &str) -> Result<Option<UiNode>> {
            Ok(self
                .nodes
                .lock()
                .unwrap()
                .iter()
                .find(|n| n.backend_ref == bref)
                .cloned())
        }
        async fn invoke_action(&self, _: &str, _: &str) -> Result<bool> {
            Ok(self.semantic_succeeds.load(Ordering::SeqCst))
        }
        async fn set_text(&self, _: &str, _: &str, _: bool) -> Result<bool> {
            Ok(self.semantic_succeeds.load(Ordering::SeqCst))
        }
    }

    struct MockOverlay;

    #[async_trait]
    impl OverlayRenderer for MockOverlay {
        async fn set_guidance(&self, _: Vec<OverlayPrimitive>, _: u64) -> Result<()> {
            Ok(())
        }
        async fn clear_guidance(&self) -> Result<()> {
            Ok(())
        }
        async fn show_ripple(&self, _: Point, _: RgbaColor) -> Result<()> {
            Ok(())
        }
        async fn show_status(&self, _: SessionState, _: &str) -> Result<()> {
            Ok(())
        }
        async fn clear_status(&self) -> Result<()> {
            Ok(())
        }
        async fn show_toast(&self, _: &str, _: ToastLevel, _: u64) -> Result<()> {
            Ok(())
        }
        async fn show_warning_box(&self, _: Rect, _: &str) -> Result<()> {
            Ok(())
        }
        async fn clear_warning(&self) -> Result<()> {
            Ok(())
        }
        async fn hide_if_empty(&self) -> Result<()> {
            Ok(())
        }
    }

    struct MockClipboard;

    #[async_trait]
    impl ClipboardPort for MockClipboard {
        async fn read_text(&self) -> Result<String> {
            Ok(String::new())
        }
        async fn write_text(&self, _: &str) -> Result<()> {
            Ok(())
        }
    }

    struct MockKillSwitch {
        tx: broadcast::Sender<()>,
        triggered: AtomicBool,
        armed: AtomicBool,
        typing_ago: StdMutex<Option<u64>>,
    }

    impl MockKillSwitch {
        fn new() -> Self {
            let (tx, _) = broadcast::channel(8);
            Self {
                tx,
                triggered: AtomicBool::new(false),
                armed: AtomicBool::new(false),
                typing_ago: StdMutex::new(None),
            }
        }
    }

    impl KillSwitchPort for MockKillSwitch {
        fn subscribe_emergency_stop(&self) -> broadcast::Receiver<()> {
            self.tx.subscribe()
        }
        fn is_triggered(&self) -> bool {
            self.triggered.load(Ordering::SeqCst)
        }
        fn reset_trigger(&self) {
            self.triggered.store(false, Ordering::SeqCst);
        }
        fn set_armed(&self, armed: bool) {
            self.armed.store(armed, Ordering::SeqCst);
        }
        fn is_armed(&self) -> bool {
            self.armed.load(Ordering::SeqCst)
        }
        fn user_activity(&self) -> UserActivity {
            let ago = *self.typing_ago.lock().unwrap();
            UserActivity {
                active: ago.map(|a| a < 1500).unwrap_or(false),
                last_physical_key_ms_ago: ago,
                last_physical_pointer_ms_ago: None,
            }
        }
    }

    struct MockSandboxFactory(Arc<SessionBackend>);

    #[async_trait]
    impl SandboxFactory for MockSandboxFactory {
        async fn create_sandbox(&self) -> Result<Arc<SessionBackend>> {
            Ok(self.0.clone())
        }
    }

    fn mk_node(bref: &str, role: UiRole, name: &str, x: i32, y: i32) -> UiNode {
        UiNode {
            id: String::new(),
            backend_ref: bref.into(),
            role,
            name: name.into(),
            value: None,
            bounds: Rect {
                x,
                y,
                width: 80,
                height: 30,
            },
            enabled: true,
            focused: false,
            actions: vec!["click".into()],
            window_id: Some(100),
            checked: None,
            menu_path: None,
            dialog_context: None,
            scroll_bounds: None,
            is_static_text: false,
            is_heading: false,
        }
    }

    fn make_backend(
        mode: SessionMode,
        nodes: Vec<UiNode>,
        semantic_ok: bool,
    ) -> (Arc<SessionBackend>, Arc<MockInput>) {
        let input = Arc::new(MockInput {
            clicks: AtomicUsize::new(0),
            releases: AtomicUsize::new(0),
            begins: AtomicUsize::new(0),
            ends: AtomicUsize::new(0),
        });
        let backend = Arc::new(SessionBackend {
            mode,
            display: Arc::new(MockDisplay {
                mode,
                windows: StdMutex::new(vec![WindowInfo {
                    id: 100,
                    title: "Editor".into(),
                    app_class: "kate".into(),
                    pid: Some(123),
                    bounds: Rect {
                        x: 0,
                        y: 0,
                        width: 800,
                        height: 600,
                    },
                    focused: true,
                    minimized: false,
                    mode,
                }]),
                covering: StdMutex::new(None),
            }),
            input: input.clone(),
            a11y: Arc::new(MockA11y {
                nodes: StdMutex::new(nodes),
                semantic_succeeds: AtomicBool::new(semantic_ok),
            }),
            overlay: Arc::new(MockOverlay),
            clipboard: Arc::new(MockClipboard),
        });
        (backend, input)
    }

    #[test]
    fn mode_router_defaults_main_and_auto_routes_sandbox() {
        let mut r = router::ModeRouter::new();
        let cfg = RoutingConfig::default();

        let d1 = r.resolve_act(
            TargetSelector::Auto,
            IsolationHint::Auto,
            &[ActionOp::Click {
                target: ActionTarget::Point { x: 10, y: 10 },
                button: MouseButton::Left,
                prefer_semantic: true,
            }],
            &UserActivity::default(),
            false,
            &cfg,
        );
        assert_eq!(d1.mode, SessionMode::MainDesktop);

        let active_user = UserActivity {
            active: true,
            last_physical_key_ms_ago: Some(200),
            last_physical_pointer_ms_ago: None,
        };
        let d2 = r.resolve_act(
            TargetSelector::Auto,
            IsolationHint::Auto,
            &[ActionOp::LaunchApp {
                command: "xcalc".into(),
                args: vec![],
                isolation_hint: IsolationHint::Auto,
            }],
            &active_user,
            false,
            &cfg,
        );
        assert_eq!(d2.mode, SessionMode::Sandbox);

        r.record_snapshot_ownership(SessionMode::Sandbox, &["s1".into()], &[999]);
        let d3 = r.resolve_act(
            TargetSelector::Auto,
            IsolationHint::Auto,
            &[ActionOp::Click {
                target: ActionTarget::ElementId {
                    element_id: "s1".into(),
                },
                button: MouseButton::Left,
                prefer_semantic: true,
            }],
            &UserActivity::default(),
            true,
            &cfg,
        );
        assert_eq!(d3.mode, SessionMode::Sandbox);
    }

    #[test]
    fn policy_gate_blocks_high_risk_and_enforces_single_use_hash_bound_tokens() {
        let cfg = SkydiveConfig::default();
        let mut policy = PolicyEngine::new(cfg.safety).unwrap();
        let batch = vec![
            ActionOp::Click {
                target: ActionTarget::Point { x: 50, y: 50 },
                button: MouseButton::Left,
                prefer_semantic: true,
            },
            ActionOp::TypeText {
                text: "rm -rf /tmp/foo".into(),
                target: None,
                clear_first: false,
                prefer_semantic: true,
                input_mode: TypeInputMode::Auto,
            },
        ];

        let err = policy
            .preflight_or_consume_token(SessionMode::MainDesktop, &batch, &[], &[], None, None)
            .unwrap_err();
        let token = match err {
            SkydiveError::ConfirmationRequired(c) => {
                assert_eq!(c.action_index, 1);
                c.approval_token
            }
            other => panic!("unexpected error: {other:?}"),
        };

        let other_batch = vec![ActionOp::TypeText {
            text: "sudo reboot".into(),
            target: None,
            clear_first: false,
            prefer_semantic: true,
            input_mode: TypeInputMode::Auto,
        }];
        assert!(matches!(
            policy.preflight_or_consume_token(
                SessionMode::MainDesktop,
                &other_batch,
                &[],
                &[],
                None,
                Some(&token)
            ),
            Err(SkydiveError::InvalidApprovalToken(_))
        ));

        let token2 = match policy
            .preflight_or_consume_token(SessionMode::MainDesktop, &batch, &[], &[], None, None)
            .unwrap_err()
        {
            SkydiveError::ConfirmationRequired(c) => c.approval_token,
            other => panic!("{other:?}"),
        };
        assert!(policy
            .preflight_or_consume_token(
                SessionMode::MainDesktop,
                &batch,
                &[],
                &[],
                None,
                Some(&token2)
            )
            .is_ok());
        assert!(matches!(
            policy.preflight_or_consume_token(
                SessionMode::MainDesktop,
                &batch,
                &[],
                &[],
                None,
                Some(&token2)
            ),
            Err(SkydiveError::InvalidApprovalToken(_))
        ));
    }

    #[test]
    fn skyfall_safety_checks_system_prompts_dialogs_and_permissions() {
        let cfg = SkydiveConfig::default();
        let policy = PolicyEngine::new(cfg.safety).unwrap();

        // 1. Visible polkit prompt anywhere on screen -> Blocked!
        let polkit_win = WindowInfo {
            id: 500,
            title: "Authentication Required".into(),
            app_class: "polkit-kde-authentication-agent-1".into(),
            pid: Some(999),
            bounds: Rect {
                x: 600,
                y: 300,
                width: 420,
                height: 220,
            },
            focused: false,
            minimized: false,
            mode: SessionMode::MainDesktop,
        };
        let v_polkit = policy.evaluate_batch(
            SessionMode::MainDesktop,
            &[ActionOp::Click {
                target: ActionTarget::Point { x: 10, y: 10 },
                button: MouseButton::Left,
                prefer_semantic: false,
            }],
            &[polkit_win],
            &[],
            None,
        );
        assert_eq!(v_polkit.risk_level, RiskLevel::Blocked);

        // 2. Clicking "OK" in a destructive dialog requires confirmation; "Cancel" stays low-risk!
        let mut ok_btn = mk_node("b|ok", UiRole::Button, "OK", 100, 100);
        ok_btn.id = "m1".into();
        let mut cancel_btn = mk_node("b|cancel", UiRole::Button, "Cancel", 200, 100);
        cancel_btn.id = "m2".into();
        let v_ok = policy.evaluate_batch(
            SessionMode::MainDesktop,
            &[ActionOp::Click {
                target: ActionTarget::ElementId {
                    element_id: "m1".into(),
                },
                button: MouseButton::Left,
                prefer_semantic: true,
            }],
            &[],
            &[ok_btn, cancel_btn.clone()],
            Some("This will permanently delete 42 files. This cannot be undone."),
        );
        assert!(v_ok.requires_confirmation);

        let v_cancel = policy.evaluate_batch(
            SessionMode::MainDesktop,
            &[ActionOp::Click {
                target: ActionTarget::ElementId {
                    element_id: "m2".into(),
                },
                button: MouseButton::Left,
                prefer_semantic: true,
            }],
            &[],
            &[cancel_btn],
            Some("This will permanently delete 42 files."),
        );
        assert!(!v_cancel.requires_confirmation);

        // 3. Permission grant button ("Allow Access") requires confirmation; "Don't Allow" does not!
        let mut allow_btn = mk_node("b|allow", UiRole::Button, "Allow Camera", 100, 100);
        allow_btn.id = "m3".into();
        let mut deny_btn = mk_node("b|deny", UiRole::Button, "Don't Allow", 200, 100);
        deny_btn.id = "m4".into();
        assert!(policy
            .evaluate_batch(
                SessionMode::MainDesktop,
                &[ActionOp::Click {
                    target: ActionTarget::ElementId {
                        element_id: "m3".into()
                    },
                    button: MouseButton::Left,
                    prefer_semantic: true,
                }],
                &[],
                &[allow_btn],
                None,
            )
            .requires_confirmation);
        assert!(!policy
            .evaluate_batch(
                SessionMode::MainDesktop,
                &[ActionOp::Click {
                    target: ActionTarget::ElementId {
                        element_id: "m4".into()
                    },
                    button: MouseButton::Left,
                    prefer_semantic: true,
                }],
                &[],
                &[deny_btn],
                None,
            )
            .requires_confirmation);
    }

    #[tokio::test]
    async fn atomic_preflight_prevents_earlier_steps_and_semantic_fallback_works() {
        let node = mk_node("app:1", UiRole::Button, "Save", 100, 100);
        let (main, main_input) = make_backend(SessionMode::MainDesktop, vec![node], false);
        let (sb, _) = make_backend(SessionMode::Sandbox, vec![], true);
        let ks = Arc::new(MockKillSwitch::new());
        let audit_path =
            std::env::temp_dir().join(format!("skydive-test-{}.jsonl", uuid::Uuid::new_v4()));

        let kernel = SkydiveKernel::new(
            SkydiveConfig::default(),
            main,
            Arc::new(MockSandboxFactory(sb)),
            ks.clone(),
            audit_path.clone(),
            vec![],
        )
        .unwrap();

        let res = kernel
            .handle_request(DaemonRequest::Act(ActionBatch {
                target: TargetSelector::Main,
                isolation_hint: IsolationHint::Auto,
                actions: vec![
                    ActionOp::Click {
                        target: ActionTarget::Point { x: 10, y: 10 },
                        button: MouseButton::Left,
                        prefer_semantic: false,
                    },
                    ActionOp::TypeText {
                        text: "sudo mkfs.ext4 /dev/sda".into(),
                        target: None,
                        clear_first: false,
                        prefer_semantic: false,
                        input_mode: TypeInputMode::Auto,
                    },
                ],
                approval_token: None,
                return_screenshot: false,
                annotate: false,
                image_format: None,
            }))
            .await;
        assert!(matches!(
            res,
            DaemonResponse::Err {
                error: SkydiveError::ConfirmationRequired(_)
            }
        ));
        assert_eq!(main_input.clicks.load(Ordering::SeqCst), 0);

        let obs_res = kernel
            .handle_request(DaemonRequest::Observe(ObserveRequest {
                target: TargetSelector::Main,
                region: ObserveRegion::Full,
                zoom_element: None,
                app: None,
                find: None,
                include_menus: false,
                compact: false,
                diff_from_last: false,
                force_fresh: false,
                annotate: true,
                include_a11y: true,
                include_screenshot: true,
                image_format: None,
            }))
            .await;
        assert!(matches!(obs_res, DaemonResponse::Ok { .. }));

        let act_res = kernel
            .handle_request(DaemonRequest::Act(ActionBatch {
                target: TargetSelector::Auto,
                isolation_hint: IsolationHint::Auto,
                actions: vec![ActionOp::Click {
                    target: ActionTarget::ElementId {
                        element_id: "m1".into(),
                    },
                    button: MouseButton::Left,
                    prefer_semantic: true,
                }],
                approval_token: None,
                return_screenshot: false,
                annotate: false,
                image_format: None,
            }))
            .await;
        assert!(matches!(act_res, DaemonResponse::Ok { .. }));
        assert_eq!(main_input.clicks.load(Ordering::SeqCst), 1);

        let _ = std::fs::remove_file(audit_path);
    }

    #[tokio::test]
    async fn set_switch_skips_click_when_already_in_desired_state() {
        let mut sw = mk_node("app|sw1", UiRole::CheckBox, "Dark Mode", 100, 100);
        sw.checked = Some(true);
        let (main, main_input) = make_backend(SessionMode::MainDesktop, vec![sw], false);
        let (sb, _) = make_backend(SessionMode::Sandbox, vec![], true);
        let ks = Arc::new(MockKillSwitch::new());
        let audit_path =
            std::env::temp_dir().join(format!("skydive-test-sw-{}.jsonl", uuid::Uuid::new_v4()));
        let kernel = SkydiveKernel::new(
            SkydiveConfig::default(),
            main,
            Arc::new(MockSandboxFactory(sb)),
            ks,
            audit_path.clone(),
            vec![],
        )
        .unwrap();

        // Turn ON an already-ON switch via instant layer -> 0 clicks!
        let res = kernel
            .handle_request(DaemonRequest::DoTask(DoTaskRequest {
                task: "turn on Dark Mode".into(),
                target: TargetSelector::Main,
                approval_token: None,
                preview_only: false,
                return_screenshot: false,
            }))
            .await;
        match res {
            DaemonResponse::Ok {
                payload: DaemonPayload::DoTaskOutcome(out),
            } => {
                assert!(out.matched);
                assert_eq!(out.executed_steps[0].method, "already_on");
                assert_eq!(main_input.clicks.load(Ordering::SeqCst), 0);
            }
            other => panic!("unexpected: {other:?}"),
        }
        let _ = std::fs::remove_file(audit_path);
    }

    #[tokio::test]
    async fn emergency_stop_aborts_mid_batch_and_releases_keys() {
        let (main, main_input) = make_backend(SessionMode::MainDesktop, vec![], false);
        let cancel = AtomicBool::new(true);

        let actions = vec![
            ActionOp::Click {
                target: ActionTarget::Point { x: 10, y: 10 },
                button: MouseButton::Left,
                prefer_semantic: false,
            },
            ActionOp::Click {
                target: ActionTarget::Point { x: 20, y: 20 },
                button: MouseButton::Left,
                prefer_semantic: false,
            },
        ];
        let err = executor::BatchExecutor::execute(
            &main,
            SessionMode::MainDesktop,
            &actions,
            &[],
            &[],
            &CursorConfig::default(),
            &cancel,
        )
        .await
        .err()
        .unwrap();
        assert!(matches!(
            err,
            SkydiveError::EmergencyStopped { completed_steps: 0 }
        ));
        assert!(main_input.releases.load(Ordering::SeqCst) >= 1);
        assert_eq!(main_input.clicks.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn perception_stable_ids_and_vision_cache_hit() {
        let mut perc = perception::PerceptionEngine::new(3);
        let cfg = PerceptionConfig::default();
        let screen = ScreenGeometry {
            width: 1920,
            height: 1080,
            scale_factor: 1.0,
        };
        let req = ObserveRequest {
            target: TargetSelector::Main,
            region: ObserveRegion::Full,
            zoom_element: None,
            app: None,
            find: None,
            include_menus: false,
            compact: false,
            diff_from_last: false,
            force_fresh: false,
            annotate: true,
            include_a11y: true,
            include_screenshot: true,
            image_format: None,
        };

        let screen_rect = Rect {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
        };
        let frame = RawFrame {
            width: 1920,
            height: 1080,
            rgba: vec![128u8; 1920 * 1080 * 4],
            captured_at_ms: 1,
            dirty_rects: vec![],
        };
        let nodes = vec![mk_node("bus|btn1", UiRole::Button, "Save", 100, 100)];
        let obs1 = perc
            .build_observation(
                SessionMode::MainDesktop,
                "test".into(),
                screen.clone(),
                screen_rect,
                Some(frame.clone()),
                vec![],
                nodes.clone(),
                vec![],
                None,
                false,
                false,
                12.0,
                Some(4.0),
                None,
                &req,
                &cfg,
            )
            .unwrap();
        assert!(!obs1.encode_cached);
        assert_eq!(obs1.elements[0].id, "m1");
        assert!(obs1.window_text.as_deref().unwrap().contains("[m1] btn \"Save\""));

        // Second observation with identical pixels & new extra node:
        // "Save" keeps stable ID "m1", new node gets "m2", and identical frame with different elements re-encodes;
        // identical frame + identical elements hits VisionCache!
        let obs2 = perc
            .build_observation(
                SessionMode::MainDesktop,
                "test".into(),
                screen.clone(),
                screen_rect,
                Some(frame),
                vec![],
                nodes,
                vec![],
                None,
                false,
                true,
                0.0,
                Some(3.0),
                None,
                &req,
                &cfg,
            )
            .unwrap();
        assert!(obs2.encode_cached);
        assert_eq!(obs2.elements[0].id, "m1");

        // Adding a new element BEFORE "Save" still preserves "m1" for "Save"!
        let nodes_reordered = vec![
            mk_node("bus|btn0", UiRole::Button, "Cancel", 10, 10),
            mk_node("bus|btn1", UiRole::Button, "Save", 100, 100),
        ];
        let obs3 = perc
            .build_observation(
                SessionMode::MainDesktop,
                "test".into(),
                screen,
                screen_rect,
                None,
                vec![],
                nodes_reordered,
                vec![],
                None,
                false,
                false,
                5.0,
                None,
                None,
                &req,
                &cfg,
            )
            .unwrap();
        assert_eq!(obs3.elements[0].name, "Cancel");
        assert_eq!(obs3.elements[0].id, "m2");
        assert_eq!(obs3.elements[1].name, "Save");
        assert_eq!(obs3.elements[1].id, "m1");
    }

    #[tokio::test]
    async fn act_always_pairs_begin_and_end_session_across_success_and_error() {
        let (main, main_input) = make_backend(SessionMode::MainDesktop, vec![], false);
        let (sb, _) = make_backend(SessionMode::Sandbox, vec![], true);
        let ks = Arc::new(MockKillSwitch::new());
        let audit_path =
            std::env::temp_dir().join(format!("skydive-test-sess-{}.jsonl", uuid::Uuid::new_v4()));
        let kernel = SkydiveKernel::new(
            SkydiveConfig::default(),
            main,
            Arc::new(MockSandboxFactory(sb)),
            ks.clone(),
            audit_path.clone(),
            vec![],
        )
        .unwrap();

        let ok = kernel
            .handle_request(DaemonRequest::Act(ActionBatch {
                target: TargetSelector::Main,
                isolation_hint: IsolationHint::Auto,
                actions: vec![ActionOp::Hover {
                    target: ActionTarget::Point { x: 20, y: 20 },
                }],
                approval_token: None,
                return_screenshot: false,
                annotate: false,
                image_format: None,
            }))
            .await;
        assert!(matches!(ok, DaemonResponse::Ok { .. }));
        assert_eq!(main_input.begins.load(Ordering::SeqCst), 1);
        assert_eq!(main_input.ends.load(Ordering::SeqCst), 1);

        let err = kernel
            .handle_request(DaemonRequest::Act(ActionBatch {
                target: TargetSelector::Main,
                isolation_hint: IsolationHint::Auto,
                actions: vec![ActionOp::Click {
                    target: ActionTarget::ElementId {
                        element_id: "nonexistent".into(),
                    },
                    button: MouseButton::Left,
                    prefer_semantic: false,
                }],
                approval_token: None,
                return_screenshot: false,
                annotate: false,
                image_format: None,
            }))
            .await;
        assert!(matches!(err, DaemonResponse::Err { .. }));
        assert_eq!(main_input.begins.load(Ordering::SeqCst), 2);
        assert_eq!(main_input.ends.load(Ordering::SeqCst), 2);

        let _ = std::fs::remove_file(audit_path);
    }

    #[test]
    fn carbon_audit_security_regressions() {
        // 1. OpenUrl arbitrary browser binary is strictly blocked!
        let mut cfg = SkydiveConfig::default();
        let policy = PolicyEngine::new(cfg.safety.clone()).unwrap();
        let bad_open = vec![ActionOp::OpenUrl {
            url: "https://example.com".into(),
            browser: Some("sh".into()),
        }];
        let v_bad = policy.evaluate_batch(SessionMode::MainDesktop, &bad_open, &[], &[], None);
        assert_eq!(v_bad.risk_level, RiskLevel::Blocked);

        let good_open = vec![ActionOp::OpenUrl {
            url: "https://example.com".into(),
            browser: Some("firefox".into()),
        }];
        let v_good = policy.evaluate_batch(SessionMode::MainDesktop, &good_open, &[], &[], None);
        assert!(!v_good.requires_confirmation);

        // 2. Key combo alias evasion (`Control_R+q`, `Mod1+F4`, `Shift+KP_Delete`, plus `Mod4+Space`/`Mod1+Tab` when enabled).
        for combo in ["Control_R+q", "Mod1+F4", "Shift+KP_Delete"] {
            let v = policy.evaluate_batch(
                SessionMode::MainDesktop,
                &[ActionOp::Key {
                    combo: combo.into(),
                }],
                &[],
                &[],
                None,
            );
            assert!(v.requires_confirmation, "combo '{combo}' must require confirmation");
        }
        let mut escape_cfg = cfg.safety.clone();
        escape_cfg.block_app_escape_keys = true;
        let escape_policy = PolicyEngine::new(escape_cfg).unwrap();
        for combo in ["Mod4+Space", "Mod1+Tab"] {
            let v = escape_policy.evaluate_batch(
                SessionMode::MainDesktop,
                &[ActionOp::Key {
                    combo: combo.into(),
                }],
                &[],
                &[],
                None,
            );
            assert!(v.requires_confirmation, "escape combo '{combo}' must require confirmation");
        }

        // 3. Multi-step evasion: FocusWindow(terminal) + TypeText("\r"), split dangerous command,
        //    focused PasswordField with target:None, and Query target with empty elements.
        let term_win = WindowInfo {
            id: 77,
            title: "Terminal".into(),
            app_class: "konsole".into(),
            pid: Some(777),
            bounds: Rect {
                x: 0,
                y: 0,
                width: 800,
                height: 600,
            },
            focused: false,
            minimized: false,
            mode: SessionMode::MainDesktop,
        };
        let v_focus_cr = policy.evaluate_batch(
            SessionMode::MainDesktop,
            &[
                ActionOp::FocusWindow {
                    window_id: Some(77),
                    title_contains: None,
                },
                ActionOp::TypeText {
                    text: "ls\r".into(),
                    target: None,
                    clear_first: false,
                    prefer_semantic: false,
                    input_mode: TypeInputMode::Auto,
                },
            ],
            &[term_win.clone()],
            &[],
            None,
        );
        assert!(v_focus_cr.requires_confirmation);

        let v_split_cmd = policy.evaluate_batch(
            SessionMode::MainDesktop,
            &[
                ActionOp::TypeText {
                    text: "rm -r".into(),
                    target: None,
                    clear_first: false,
                    prefer_semantic: false,
                    input_mode: TypeInputMode::Auto,
                },
                ActionOp::TypeText {
                    text: "f /tmp/x".into(),
                    target: None,
                    clear_first: false,
                    prefer_semantic: false,
                    input_mode: TypeInputMode::Auto,
                },
            ],
            &[],
            &[],
            None,
        );
        assert!(v_split_cmd.requires_confirmation);

        let mut pw = mk_node("b|pw", UiRole::PasswordField, "Password", 10, 10);
        pw.focused = true;
        let v_pw = policy.evaluate_batch(
            SessionMode::MainDesktop,
            &[ActionOp::TypeText {
                text: "hunter2".into(),
                target: None,
                clear_first: false,
                prefer_semantic: false,
                input_mode: TypeInputMode::Auto,
            }],
            &[],
            &[pw],
            None,
        );
        assert!(v_pw.requires_confirmation);

        let v_query_empty = policy.evaluate_batch(
            SessionMode::MainDesktop,
            &[ActionOp::Click {
                target: ActionTarget::Query {
                    role: Some(UiRole::Button),
                    name_contains: "Delete Permanently".into(),
                    near_text: None,
                },
                button: MouseButton::Left,
                prefer_semantic: true,
            }],
            &[],
            &[],
            None,
        );
        assert!(v_query_empty.requires_confirmation);

        // 4. ActingPolicy::AskPerApp requires once-per-app confirmation, then allows benign steps in that app.
        cfg.safety.acting_policy = ActingPolicy::AskPerApp;
        let mut per_app = PolicyEngine::new(cfg.safety).unwrap();
        let benign_win = WindowInfo {
            id: 88,
            title: "Notes".into(),
            app_class: "kate".into(),
            pid: Some(888),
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
        let click = vec![ActionOp::Click {
            target: ActionTarget::Point { x: 10, y: 10 },
            button: MouseButton::Left,
            prefer_semantic: false,
        }];
        let tok = match per_app
            .preflight_or_consume_token(
                SessionMode::MainDesktop,
                &click,
                std::slice::from_ref(&benign_win),
                &[],
                None,
                None,
            )
            .unwrap_err()
        {
            SkydiveError::ConfirmationRequired(c) => {
                assert!(c.matched_rule.starts_with("ask_per_app:"));
                c.approval_token
            }
            other => panic!("expected AskPerApp confirmation, got {other:?}"),
        };
        assert!(per_app
            .preflight_or_consume_token(
                SessionMode::MainDesktop,
                &click,
                std::slice::from_ref(&benign_win),
                &[],
                None,
                Some(&tok),
            )
            .is_ok());
        // Second benign action in the same app now passes without prompting!
        assert!(per_app
            .preflight_or_consume_token(
                SessionMode::MainDesktop,
                &click,
                std::slice::from_ref(&benign_win),
                &[],
                None,
                None,
            )
            .is_ok());

        // 5. ModeRouter handles XID collision between MainDesktop and Sandbox safely.
        let mut router = router::ModeRouter::new();
        router.record_snapshot_ownership(SessionMode::MainDesktop, &[], &[0x1000]);
        router.record_snapshot_ownership(SessionMode::Sandbox, &[], &[0x1000, 0x2000]);
        assert_eq!(router.owner_of_window(0x1000), None);
        assert_eq!(router.owner_of_window(0x2000), Some(SessionMode::Sandbox));

        // 6. Rect::expand negative padding never underflows.
        let tiny = Rect {
            x: 10,
            y: 10,
            width: 4,
            height: 4,
        };
        let shrunk = tiny.expand(-20);
        assert_eq!(shrunk.width, 0);
        assert_eq!(shrunk.height, 0);

        // 7. LaunchApp("konsole") followed by TypeText("ls\n") triggers terminal newline guard.
        let v_launch_term = policy.evaluate_batch(
            SessionMode::MainDesktop,
            &[
                ActionOp::LaunchApp {
                    command: "/usr/bin/konsole".into(),
                    args: vec![],
                    isolation_hint: IsolationHint::Auto,
                },
                ActionOp::TypeText {
                    text: "ls\n".into(),
                    target: None,
                    clear_first: false,
                    prefer_semantic: false,
                    input_mode: TypeInputMode::Auto,
                },
            ],
            &[],
            &[],
            None,
        );
        assert!(v_launch_term.requires_confirmation);

        // 8. ModeRouter auto-routes SetSwitch, DrawLines, Scroll, and Drag on Sandbox elements.
        router.record_snapshot_ownership(SessionMode::Sandbox, &["s9".into()], &[0x2000]);
        let rcfg = RoutingConfig::default();
        for op in [
            ActionOp::SetSwitch {
                target: ActionTarget::ElementId {
                    element_id: "s9".into(),
                },
                on: true,
            },
            ActionOp::DrawLines {
                target: ActionTarget::ElementId {
                    element_id: "s9".into(),
                },
                lines: vec![vec![[0.1, 0.1], [0.9, 0.9]]],
                step_ms: 10,
            },
            ActionOp::Scroll {
                target: Some(ActionTarget::ElementId {
                    element_id: "s9".into(),
                }),
                dx: 0,
                dy: -3,
            },
            ActionOp::Drag {
                from: ActionTarget::ElementId {
                    element_id: "s9".into(),
                },
                to: ActionTarget::Point { x: 100, y: 100 },
                duration_ms: 100,
            },
        ] {
            let d = router.resolve_act(
                TargetSelector::Auto,
                IsolationHint::Auto,
                std::slice::from_ref(&op),
                &UserActivity::default(),
                true,
                &rcfg,
            );
            assert_eq!(d.mode, SessionMode::Sandbox);
        }
    }

    #[tokio::test]
    async fn do_task_blocks_secret_app_and_history_preflight_catches_older_snapshot_element() {
        // 1. do_task refuses to walk/read focused KeePassXC (keepsSecrets).
        let (main, _) = make_backend(SessionMode::MainDesktop, vec![], false);
        let (sb, _) = make_backend(SessionMode::Sandbox, vec![], true);
        let kp_win = WindowInfo {
            id: 200,
            title: "Vault — KeePassXC".into(),
            app_class: "KeePassXC".into(),
            pid: Some(456),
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
        let kp_backend = Arc::new(SessionBackend {
            mode: SessionMode::MainDesktop,
            display: Arc::new(MockDisplay {
                mode: SessionMode::MainDesktop,
                windows: StdMutex::new(vec![kp_win]),
                covering: StdMutex::new(None),
            }),
            input: main.input.clone(),
            a11y: main.a11y.clone(),
            overlay: main.overlay.clone(),
            clipboard: main.clipboard.clone(),
        });
        let audit_path =
            std::env::temp_dir().join(format!("skydive-test-r2-{}.jsonl", uuid::Uuid::new_v4()));
        let kernel = SkydiveKernel::new(
            SkydiveConfig::default(),
            kp_backend,
            Arc::new(MockSandboxFactory(sb.clone())),
            Arc::new(MockKillSwitch::new()),
            audit_path.clone(),
            vec![],
        )
        .unwrap();
        let res = kernel
            .handle_request(DaemonRequest::DoTask(DoTaskRequest {
                task: "where is Unlock".into(),
                target: TargetSelector::Main,
                approval_token: None,
                preview_only: true,
                return_screenshot: false,
            }))
            .await;
        assert!(matches!(
            res,
            DaemonResponse::Err {
                error: SkydiveError::PolicyBlocked(_)
            }
        ));

        // 2. Older snapshot element `m1` (PasswordField) is STILL caught by PolicyEngine even after
        // a newer snapshot of the same window omits `m1`!
        let pw_node = mk_node("bus|pw1", UiRole::PasswordField, "Master Password", 50, 50);
        let mock_a11y = Arc::new(MockA11y {
            nodes: StdMutex::new(vec![pw_node]),
            semantic_succeeds: AtomicBool::new(true),
        });
        let (base_main, _) = make_backend(SessionMode::MainDesktop, vec![], true);
        let hist_backend = Arc::new(SessionBackend {
            mode: SessionMode::MainDesktop,
            display: base_main.display.clone(),
            input: base_main.input.clone(),
            a11y: mock_a11y.clone(),
            overlay: base_main.overlay.clone(),
            clipboard: base_main.clipboard.clone(),
        });
        let kernel2 = SkydiveKernel::new(
            SkydiveConfig::default(),
            hist_backend,
            Arc::new(MockSandboxFactory(sb)),
            Arc::new(MockKillSwitch::new()),
            audit_path.clone(),
            vec![],
        )
        .unwrap();
        // Snapshot t-1 includes `m1` (PasswordField).
        let _ = kernel2
            .handle_request(DaemonRequest::Observe(ObserveRequest {
                target: TargetSelector::Main,
                region: ObserveRegion::Full,
                zoom_element: None,
                app: None,
                find: None,
                include_menus: false,
                compact: false,
                diff_from_last: false,
                force_fresh: true,
                annotate: false,
                include_a11y: true,
                include_screenshot: false,
                image_format: None,
            }))
            .await;
        // Snapshot t has only a benign button (omitting `m1`).
        *mock_a11y.nodes.lock().unwrap() = vec![mk_node("bus|ok", UiRole::Button, "Next", 200, 200)];
        let _ = kernel2
            .handle_request(DaemonRequest::Observe(ObserveRequest {
                target: TargetSelector::Main,
                region: ObserveRegion::Full,
                zoom_element: None,
                app: None,
                find: None,
                include_menus: false,
                compact: false,
                diff_from_last: false,
                force_fresh: true,
                annotate: false,
                include_a11y: true,
                include_screenshot: false,
                image_format: None,
            }))
            .await;
        // Acting on older `m1` must STILL trigger ConfirmationRequired!
        let act_res = kernel2
            .handle_request(DaemonRequest::Act(ActionBatch {
                target: TargetSelector::Main,
                isolation_hint: IsolationHint::Auto,
                actions: vec![ActionOp::TypeText {
                    text: "secret123".into(),
                    target: Some(ActionTarget::ElementId {
                        element_id: "m1".into(),
                    }),
                    clear_first: false,
                    prefer_semantic: true,
                    input_mode: TypeInputMode::Auto,
                }],
                approval_token: None,
                return_screenshot: false,
                annotate: false,
                image_format: None,
            }))
            .await;
        assert!(matches!(
            act_res,
            DaemonResponse::Err {
                error: SkydiveError::ConfirmationRequired(_)
            }
        ));
        let _ = std::fs::remove_file(audit_path);
    }

    #[tokio::test]
    async fn two_stage_do_skips_a11y_and_l2_planner_cascade_respects_policy_gate() {
        struct CountingA11y {
            walks: AtomicUsize,
            nodes: StdMutex<Vec<UiNode>>,
        }
        #[async_trait]
        impl A11yProvider for CountingA11y {
            async fn snapshot_tree(&self, _: &A11yWalkBudget) -> Result<Vec<UiNode>> {
                self.walks.fetch_add(1, Ordering::SeqCst);
                Ok(self.nodes.lock().unwrap().clone())
            }
            async fn resolve_node(&self, bref: &str) -> Result<Option<UiNode>> {
                Ok(self
                    .nodes
                    .lock()
                    .unwrap()
                    .iter()
                    .find(|n| n.backend_ref == bref)
                    .cloned())
            }
            async fn invoke_action(&self, _: &str, _: &str) -> Result<bool> {
                Ok(true)
            }
            async fn set_text(&self, _: &str, _: &str, _: bool) -> Result<bool> {
                Ok(true)
            }
        }

        struct FakeL2Planner {
            decision: LocalPlanDecision,
        }
        #[async_trait]
        impl LocalPlannerPort for FakeL2Planner {
            async fn plan(&self, _: &LocalPlanRequest) -> Result<Option<LocalPlanDecision>> {
                Ok(Some(self.decision.clone()))
            }
            fn status_summary(&self) -> String {
                "fake-l2".into()
            }
        }

        let a11y = Arc::new(CountingA11y {
            walks: AtomicUsize::new(0),
            nodes: StdMutex::new(vec![mk_node(
                "bus|del",
                UiRole::Button,
                "Delete Permanently",
                100,
                100,
            )]),
        });
        let (base, _) = make_backend(SessionMode::MainDesktop, vec![], true);
        let (sb, _) = make_backend(SessionMode::Sandbox, vec![], true);
        let backend = Arc::new(SessionBackend {
            mode: SessionMode::MainDesktop,
            display: base.display.clone(),
            input: base.input.clone(),
            a11y: a11y.clone(),
            overlay: base.overlay.clone(),
            clipboard: base.clipboard.clone(),
        });
        let audit_path =
            std::env::temp_dir().join(format!("skydive-test-l2-{}.jsonl", uuid::Uuid::new_v4()));

        // L2 tries to click dangerous button `m1` ("Delete Permanently").
        let kernel = SkydiveKernel::new(
            SkydiveConfig::default(),
            backend,
            Arc::new(MockSandboxFactory(sb)),
            Arc::new(MockKillSwitch::new()),
            audit_path.clone(),
            vec![],
        )
        .unwrap()
        .with_local_planner(Arc::new(FakeL2Planner {
            decision: LocalPlanDecision::Actions {
                summary: "Wipe item".into(),
                actions: vec![ActionOp::Click {
                    target: ActionTarget::ElementId {
                        element_id: "m1".into(),
                    },
                    button: MouseButton::Left,
                    prefer_semantic: true,
                }],
            },
        }));

        // 1. Stage 1 fast command ("scroll down") MUST NOT invoke A11y walk!
        let fast = kernel
            .handle_request(DaemonRequest::DoTask(DoTaskRequest {
                task: "scroll down".into(),
                target: TargetSelector::Main,
                approval_token: None,
                preview_only: true,
                return_screenshot: false,
            }))
            .await;
        assert!(matches!(fast, DaemonResponse::Ok { .. }));
        assert_eq!(a11y.walks.load(Ordering::SeqCst), 0);

        // 2. Unmatched fuzzy command falls through Stage 1 -> Stage 2 -> Stage 3 (L2),
        //    and L2's dangerous click is STILL blocked by PolicyEngine!
        let l2_res = kernel
            .handle_request(DaemonRequest::DoTask(DoTaskRequest {
                task: "get rid of that item forever".into(),
                target: TargetSelector::Main,
                approval_token: None,
                preview_only: false,
                return_screenshot: false,
            }))
            .await;
        assert!(matches!(
            l2_res,
            DaemonResponse::Err {
                error: SkydiveError::ConfirmationRequired(_)
            }
        ));
        assert_eq!(a11y.walks.load(Ordering::SeqCst), 1);

        // 3. `diff_from_last: true` + `compact: true` returns only `window_text_diff`!
        let diff_res = kernel
            .handle_request(DaemonRequest::Observe(ObserveRequest {
                target: TargetSelector::Main,
                region: ObserveRegion::Full,
                zoom_element: None,
                app: None,
                find: None,
                include_menus: false,
                compact: true,
                diff_from_last: true,
                force_fresh: false,
                annotate: false,
                include_a11y: true,
                include_screenshot: false,
                image_format: None,
            }))
            .await;
        match diff_res {
            DaemonResponse::Ok {
                payload: DaemonPayload::Observation(obs),
            } => {
                assert!(obs.window_text.is_none());
                assert!(obs
                    .window_text_diff
                    .as_deref()
                    .unwrap()
                    .contains("No UI changes"));
            }
            other => panic!("unexpected diff obs: {other:?}"),
        }

        let _ = std::fs::remove_file(audit_path);
    }

    #[test]
    fn carbon_and_opus_security_hardening_regressions() {
        let cfg = SkydiveConfig::default();
        let policy = PolicyEngine::new(cfg.safety.clone()).unwrap();

        let term_win = WindowInfo {
            id: 77,
            title: "Bash".into(),
            app_class: "konsole".into(),
            pid: Some(777),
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
        // 1. Terminal Return / Ctrl+m requires confirmation!
        for combo in ["Return", "Ctrl+m", "Ctrl+j"] {
            let v = policy.evaluate_batch(
                SessionMode::MainDesktop,
                &[ActionOp::Key {
                    combo: combo.into(),
                }],
                std::slice::from_ref(&term_win),
                &[],
                None,
            );
            assert!(v.requires_confirmation, "terminal '{combo}' must require confirmation");
        }

        // 2. Chat/mail Return and standalone "Send" / "发送" button require confirmation!
        let chat_win = WindowInfo {
            id: 78,
            title: "Slack".into(),
            app_class: "slack".into(),
            pid: Some(778),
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
        assert!(policy
            .evaluate_batch(
                SessionMode::MainDesktop,
                &[ActionOp::Key {
                    combo: "Return".into(),
                }],
                std::slice::from_ref(&chat_win),
                &[],
                None,
            )
            .requires_confirmation);
        assert!(policy
            .evaluate_batch(
                SessionMode::MainDesktop,
                &[ActionOp::Click {
                    target: ActionTarget::Query {
                        role: Some(UiRole::Button),
                        name_contains: "发送".into(),
                        near_text: None,
                    },
                    button: MouseButton::Left,
                    prefer_semantic: true,
                }],
                std::slice::from_ref(&chat_win),
                &[],
                None,
            )
            .requires_confirmation);

        // 3. Launching shell/interpreter requires confirmation!
        assert!(policy
            .evaluate_batch(
                SessionMode::MainDesktop,
                &[ActionOp::LaunchApp {
                    command: "bash".into(),
                    args: vec!["-c".into(), "echo hi".into()],
                    isolation_hint: IsolationHint::Auto,
                }],
                &[],
                &[],
                None,
            )
            .requires_confirmation);

        // 4. Focusing secret app (even ProtonPass not in protected_window_classes) is Blocked!
        let v_sec = policy.evaluate_batch(
            SessionMode::MainDesktop,
            &[ActionOp::FocusWindow {
                window_id: None,
                title_contains: Some("ProtonPass".into()),
            }],
            &[],
            &[],
            None,
        );
        assert_eq!(v_sec.risk_level, RiskLevel::Blocked);

        // 5. ShowOnly is consistently Blocked!
        let mut show_cfg = cfg.safety;
        show_cfg.acting_policy = ActingPolicy::ShowOnly;
        let show_pol = PolicyEngine::new(show_cfg).unwrap();
        let v_show = show_pol.evaluate_batch(
            SessionMode::MainDesktop,
            &[ActionOp::Click {
                target: ActionTarget::Point { x: 1, y: 1 },
                button: MouseButton::Left,
                prefer_semantic: false,
            }],
            &[],
            &[],
            None,
        );
        assert_eq!(v_show.risk_level, RiskLevel::Blocked);

        // 6. Unknown config key in policy TOML is rejected (deny_unknown_fields)!
        let bad_toml_path =
            std::env::temp_dir().join(format!("skydive-bad-cfg-{}.toml", uuid::Uuid::new_v4()));
        std::fs::write(&bad_toml_path, "[local_planner]\nenable = true\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&bad_toml_path, std::fs::Permissions::from_mode(0o600));
        }
        assert!(SkydiveConfig::load_with_optional_override(Some(&bad_toml_path)).is_err());
        let _ = std::fs::remove_file(&bad_toml_path);
    }
}
