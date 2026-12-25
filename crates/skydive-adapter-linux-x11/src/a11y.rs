use async_trait::async_trait;
use skydive_core::{
    A11yFocusHint, A11yProvider, A11ySnapshot, A11yWalkBudget, RawFrame, Rect, Result,
    SkydiveError, UiNode, UiRole,
};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tokio::time::timeout;
use tracing::{debug, info, warn};
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Type, Value};
use zbus::{Connection, MessageStream};

const CALL_TIMEOUT: Duration = Duration::from_millis(80);
const MAX_CONCURRENT_DBUS: usize = 24;

// Exact AT-SPI2 StateType bit positions from `atspi-constants.h` (ATSPI_STATE_INVALID = 0):
// ACTIVE = 1, ARMED = 2, BUSY = 3, CHECKED = 4, COLLAPSED = 5, DEFUNCT = 6,
// EDITABLE = 7, ENABLED = 8, FOCUSED = 12, SELECTED = 23, SHOWING = 25, VISIBLE = 30
const STATE_ACTIVE_BIT: u32 = 1 << 1;
const STATE_BUSY_BIT: u32 = 1 << 3;
const STATE_CHECKED_BIT: u32 = 1 << 4;
const STATE_DEFUNCT_BIT: u32 = 1 << 6;
const STATE_EDITABLE_BIT: u32 = 1 << 7;
const STATE_ENABLED_BIT: u32 = 1 << 8;
const STATE_FOCUSED_BIT: u32 = 1 << 12;
const STATE_SHOWING_BIT: u32 = 1 << 25;
const STATE_VISIBLE_BIT: u32 = 1 << 30;

// Exact AT-SPI2 Role constants from `atspi-constants.h` / `Atspi-2.0.gir`:
const ROLE_ALERT: u32 = 2;
const ROLE_CHECK_BOX: u32 = 7;
const ROLE_CHECK_MENU_ITEM: u32 = 8;
const ROLE_COMBO_BOX: u32 = 11;
const ROLE_DIALOG: u32 = 16;
const ROLE_FILLER: u32 = 20;
const ROLE_FRAME: u32 = 23;
const ROLE_INTERNAL_FRAME: u32 = 28;
const ROLE_LABEL: u32 = 29;
const ROLE_LAYERED_PANE: u32 = 30;
const ROLE_LIST: u32 = 31;
const ROLE_LIST_ITEM: u32 = 32;
const ROLE_MENU: u32 = 33;
const ROLE_MENU_BAR: u32 = 34;
const ROLE_MENU_ITEM: u32 = 35;
const ROLE_PAGE_TAB: u32 = 37;
const ROLE_PAGE_TAB_LIST: u32 = 38;
const ROLE_PANEL: u32 = 39;
const ROLE_PASSWORD_TEXT: u32 = 40;
const ROLE_POPUP_MENU: u32 = 41;
const ROLE_PUSH_BUTTON: u32 = 43;
const ROLE_RADIO_BUTTON: u32 = 44;
const ROLE_RADIO_MENU_ITEM: u32 = 45;
const ROLE_ROOT_PANE: u32 = 46;
const ROLE_SCROLL_BAR: u32 = 48;
const ROLE_SCROLL_PANE: u32 = 49;
const ROLE_SEPARATOR: u32 = 50;
const ROLE_SLIDER: u32 = 51;
const ROLE_SPIN_BUTTON: u32 = 52;
const ROLE_SPLIT_PANE: u32 = 53;
const ROLE_TABLE: u32 = 55;
const ROLE_TABLE_CELL: u32 = 56;
const ROLE_TEXT: u32 = 61;
const ROLE_TOGGLE_BUTTON: u32 = 62;
const ROLE_TOOL_BAR: u32 = 63;
const ROLE_TREE: u32 = 65;
const ROLE_TREE_TABLE: u32 = 66;
const ROLE_WINDOW: u32 = 69;
const ROLE_PARAGRAPH: u32 = 73;
const ROLE_APPLICATION: u32 = 75;
const ROLE_ENTRY: u32 = 79;
const ROLE_DOCUMENT_FRAME: u32 = 82;
const ROLE_HEADING: u32 = 83;
const ROLE_PAGE: u32 = 84;
const ROLE_SECTION: u32 = 85;
const ROLE_FORM: u32 = 87;
const ROLE_LINK: u32 = 88;
const ROLE_TREE_ITEM: u32 = 91;
const ROLE_DOCUMENT_WEB: u32 = 95;
const ROLE_GROUPING: u32 = 99;
const ROLE_ARTICLE: u32 = 109;
const ROLE_LANDMARK: u32 = 110;
const ROLE_STATIC: u32 = 116;

#[derive(serde::Deserialize, Type)]
struct RawExtents(i32, i32, i32, i32);

#[derive(Debug, Clone)]
struct CachedTree {
    buses: HashSet<String>,
    window_title: Option<String>,
    region: Option<Rect>,
    include_text: bool,
    include_menus: bool,
    nodes: Vec<UiNode>,
    closed_menus: Vec<UiNode>,
    dialog_text: Option<String>,
    page_loading: bool,
    cached_at: Instant,
    stale: bool,
}

#[derive(Debug, Default)]
struct FreshnessState {
    cached: HashMap<u32, CachedTree>,
    bus_to_pid: HashMap<String, u32>,
    /// Per-bus monotonic invalidation sequence (avoids global cross-PID cache poisoning!).
    bus_seq: HashMap<String, u64>,
    /// Global sequence bumped only on cross-app window activate/create/destroy events.
    window_seq: u64,
    last_notif_epoch_ms: u64,
}

/// Native zbus AT-SPI2 client upgraded with Skyfall's core mechanisms:
/// - PID-direct app resolution via concurrent `GetConnectionUnixProcessID`
/// - Event-driven `TreeFreshness` cache invalidated by AT-SPI2 D-Bus signals (0 ms warm reads!)
/// - Bounded concurrent active-window-first & toolbar-first traversal (5-10x faster cold walks)
/// - Static text & heading capture for Skyfall-style `WindowText` reading
/// - Switch checked state, dialog context, unnamed editable fields, browser loading state
/// - On-demand closed menu bar walker (`ClosedMenus`)
/// - Readback-verified `set_text` with `clear_first` support
pub struct AtSpiClient {
    custom_session_bus: Option<String>,
    conn: tokio::sync::Mutex<Option<(Connection, String)>>,
    monitor_running: Arc<std::sync::atomic::AtomicBool>,
    freshness: Arc<StdMutex<FreshnessState>>,
    notif_count: Arc<AtomicU64>,
    idle_ttl_ms: u64,
    active_ttl_ms: u64,
    last_status_note: tokio::sync::Mutex<Option<String>>,
}

impl AtSpiClient {
    pub fn new(custom_session_bus: Option<String>) -> Self {
        Self::new_with_ttls(custom_session_bus, 2000, 10_000)
    }

    pub fn new_with_ttls(
        custom_session_bus: Option<String>,
        idle_ttl_ms: u64,
        active_ttl_ms: u64,
    ) -> Self {
        Self {
            custom_session_bus,
            conn: tokio::sync::Mutex::new(None),
            monitor_running: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            freshness: Arc::new(StdMutex::new(FreshnessState::default())),
            notif_count: Arc::new(AtomicU64::new(0)),
            idle_ttl_ms: idle_ttl_ms.max(250),
            active_ttl_ms: active_ttl_ms.max(idle_ttl_ms.max(250)),
            last_status_note: tokio::sync::Mutex::new(None),
        }
    }

    async fn set_note(&self, note: Option<String>) {
        let mut guard = self.last_status_note.lock().await;
        *guard = note;
    }

    async fn invalidate_conn(&self) {
        let mut guard = self.conn.lock().await;
        *guard = None;
    }

    fn effective_ttl_ms(&self, state: &FreshnessState) -> u64 {
        let now = now_epoch_ms();
        if state.last_notif_epoch_ms > 0
            && now.saturating_sub(state.last_notif_epoch_ms) < 1000
        {
            self.active_ttl_ms
        } else {
            self.idle_ttl_ms
        }
    }

    async fn ensure_signal_monitor(&self, a11y_addr: &str) {
        if self
            .monitor_running
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return;
        }
        let addr = a11y_addr.to_string();
        let freshness = self.freshness.clone();
        let notif_count = self.notif_count.clone();
        let running_flag = self.monitor_running.clone();

        tokio::spawn(async move {
            struct MonitorResetGuard {
                flag: Arc<std::sync::atomic::AtomicBool>,
                freshness: Arc<StdMutex<FreshnessState>>,
            }
            impl Drop for MonitorResetGuard {
                fn drop(&mut self) {
                    self.flag.store(false, Ordering::SeqCst);
                    if let Ok(mut st) = self.freshness.lock() {
                        for c in st.cached.values_mut() {
                            c.stale = true;
                        }
                    }
                }
            }
            let _reset_guard = MonitorResetGuard {
                flag: running_flag,
                freshness: freshness.clone(),
            };

            let Ok(builder) = zbus::connection::Builder::address(addr.as_str()) else {
                return;
            };
            let Ok(mconn) = builder.build().await else {
                return;
            };

            // Register structural AT-SPI2 events only (skipping global text-changed/bounds-changed
            // avoids system-wide D-Bus event storms from streaming terminals/browsers while
            // explicit post-action `invalidate_cache()` handles typing/clicking instantaneously!).
            for ev in [
                "object:children-changed",
                "object:selection-changed",
                "object:state-changed:checked",
                "object:state-changed:focused",
                "object:state-changed:showing",
                "object:state-changed:busy",
                "object:state-changed:selected",
                "object:state-changed:expanded",
                "object:state-changed:enabled",
                "object:property-change:accessible-name",
                "object:property-change:accessible-value",
                "window:activate",
                "window:create",
                "window:destroy",
                "document:load-complete",
            ] {
                let _ = timeout(
                    Duration::from_millis(120),
                    mconn.call_method(
                        Some("org.a11y.atspi.Registry"),
                        "/org/a11y/atspi/registry",
                        Some("org.a11y.atspi.Registry"),
                        "RegisterEvent",
                        &(ev,),
                    ),
                )
                .await;
            }

            for rule in [
                "type='signal',interface='org.a11y.atspi.Event.Object'",
                "type='signal',interface='org.a11y.atspi.Event.Window'",
                "type='signal',interface='org.a11y.atspi.Event.Document'",
                "type='signal',interface='org.freedesktop.DBus',member='NameOwnerChanged'",
            ] {
                let _ = mconn
                    .call_method(
                        Some("org.freedesktop.DBus"),
                        "/org/freedesktop/DBus",
                        Some("org.freedesktop.DBus"),
                        "AddMatch",
                        &(rule,),
                    )
                    .await;
            }

            use tokio_stream_ext::NextMessage;
            let mut stream = MessageStream::from(&mconn);
            while let Some(msg_res) = stream.next_msg().await {
                let Ok(msg) = msg_res else {
                    break;
                };
                let hdr = msg.header();
                let iface = hdr.interface().map(|i| i.as_str()).unwrap_or("");
                if !iface.starts_with("org.a11y.atspi.Event.") && iface != "org.freedesktop.DBus" {
                    continue;
                }
                let sender = hdr.sender().map(|s| s.as_str().to_string());
                notif_count.fetch_add(1, Ordering::SeqCst);
                if let Ok(mut st) = freshness.lock() {
                    st.last_notif_epoch_ms = now_epoch_ms();
                    if iface == "org.freedesktop.DBus" {
                        // Surgical NameOwnerChanged handling: only remove departed owner and
                        // invalidate caches referencing that specific bus!
                        if let Ok((name, old_owner, new_owner)) =
                            msg.body().deserialize::<(String, String, String)>()
                        {
                            let departed = if !old_owner.is_empty() {
                                old_owner
                            } else if new_owner.is_empty() {
                                name
                            } else {
                                String::new()
                            };
                            if !departed.is_empty() {
                                st.bus_to_pid.remove(&departed);
                                *st.bus_seq.entry(departed.clone()).or_insert(0) += 1;
                                for c in st.cached.values_mut() {
                                    if c.buses.contains(&departed) {
                                        c.stale = true;
                                    }
                                }
                            }
                        }
                    } else if iface == "org.a11y.atspi.Event.Window" {
                        // Window activation/create/destroy affects focus/stacking across apps.
                        st.window_seq = st.window_seq.saturating_add(1);
                        for c in st.cached.values_mut() {
                            c.stale = true;
                        }
                    } else if let Some(bus) = sender {
                        *st.bus_seq.entry(bus.clone()).or_insert(0) += 1;
                        let mut matched_any = false;
                        for entry in st.cached.values_mut() {
                            if entry.buses.contains(&bus) {
                                entry.stale = true;
                                matched_any = true;
                            }
                        }
                        if !matched_any {
                            if let Some(&pid) = st.bus_to_pid.get(&bus) {
                                if let Some(entry) = st.cached.get_mut(&pid) {
                                    entry.stale = true;
                                }
                                // Known bus of a different PID -> do NOT invalidate unrelated apps!
                                matched_any = true;
                            }
                        }
                        if !matched_any {
                            for c in st.cached.values_mut() {
                                c.stale = true;
                            }
                        }
                    }
                }
            }
            debug!("AT-SPI2 signal monitor stream ended; monitor_running reset for reconnect");
        });
    }

    async fn get_conn(&self) -> Result<Connection> {
        let mut guard = self.conn.lock().await;
        if let Some((c, addr)) = guard.as_ref() {
            let conn_clone = c.clone();
            let addr_clone = addr.clone();
            drop(guard);
            // Re-arm monitor if it previously dropped (just an atomic compare_exchange when running).
            self.ensure_signal_monitor(&addr_clone).await;
            return Ok(conn_clone);
        }

        let session = match &self.custom_session_bus {
            Some(addr) => {
                let b = zbus::connection::Builder::address(addr.as_str()).map_err(|e| {
                    SkydiveError::BackendUnavailable(format!("session bus {addr}: {e}"))
                })?;
                timeout(Duration::from_millis(800), b.build())
                    .await
                    .map_err(|_| SkydiveError::Timeout(format!("session bus {addr} connect timeout")))?
                    .map_err(|e| SkydiveError::BackendUnavailable(format!("session bus {addr}: {e}")))?
            }
            None => timeout(Duration::from_millis(800), Connection::session())
                .await
                .map_err(|_| SkydiveError::Timeout("session bus connect timeout".into()))?
                .map_err(|e| SkydiveError::BackendUnavailable(format!("session bus: {e}")))?,
        };

        ensure_a11y_enabled(&session).await;

        let reply = timeout(
            Duration::from_millis(400),
            session.call_method(
                Some("org.a11y.Bus"),
                "/org/a11y/bus",
                Some("org.a11y.Bus"),
                "GetAddress",
                &(),
            ),
        )
        .await
        .map_err(|_| SkydiveError::Timeout("org.a11y.Bus.GetAddress timeout".into()))?
        .map_err(|e| SkydiveError::BackendUnavailable(format!("a11y GetAddress: {e}")))?;

        let a11y_addr: String = reply
            .body()
            .deserialize()
            .map_err(|e| SkydiveError::Io(format!("a11y GetAddress body: {e}")))?;

        if let Some(sock_path) = extract_unix_path(&a11y_addr) {
            if !Path::new(&sock_path).exists() {
                let msg = format!(
                    "AT-SPI2 socket '{sock_path}' does not exist (stale bus; run: systemctl --user restart at-spi-dbus-bus.service)"
                );
                warn!("{msg}");
                self.set_note(Some(msg.clone())).await;
                return Err(SkydiveError::BackendUnavailable(msg));
            }
        }

        let a11y_builder = zbus::connection::Builder::address(a11y_addr.as_str())
            .map_err(|e| SkydiveError::BackendUnavailable(format!("a11y bus addr: {e}")))?;
        let a11y_conn = timeout(Duration::from_millis(800), a11y_builder.build())
            .await
            .map_err(|_| SkydiveError::Timeout(format!("a11y bus connect timeout ({a11y_addr})")))?
            .map_err(|e| {
                SkydiveError::BackendUnavailable(format!("a11y bus connect ({a11y_addr}): {e}"))
            })?;

        *guard = Some((a11y_conn.clone(), a11y_addr.clone()));
        drop(guard);

        self.ensure_signal_monitor(&a11y_addr).await;
        Ok(a11y_conn)
    }

    async fn resolve_target_apps(
        &self,
        conn: &Connection,
        hint: Option<&A11yFocusHint>,
    ) -> Result<Vec<(i32, u32, String, String)>> {
        let root_children = get_children(
            conn,
            "org.a11y.atspi.Registry",
            "/org/a11y/atspi/accessible/root",
        )
        .await?;

        if root_children.is_empty() {
            return Ok(Vec::new());
        }

        // Concurrently resolve PID and Name for all registered apps in 1 parallel wave (~2-4ms total!).
        let target_pid = hint.and_then(|h| h.active_window_pid);
        let active_class_lower = hint
            .and_then(|h| h.active_window_class.as_deref())
            .map(|s| s.to_ascii_lowercase());
        let active_title_lower = hint
            .and_then(|h| h.active_window_title.as_deref())
            .map(|s| s.to_ascii_lowercase());

        let mut join_set = JoinSet::new();
        for (bus, path) in root_children {
            let c = conn.clone();
            join_set.spawn(async move {
                let (pid_res, name_res) = tokio::join!(
                    get_connection_pid(&c, &bus),
                    get_name(&c, &bus, &path),
                );
                (bus, path, pid_res.unwrap_or(0), name_res.unwrap_or_default())
            });
        }

        let mut ranked: Vec<(i32, u32, String, String)> = Vec::new();
        let mut bus_map: HashMap<String, u32> = HashMap::new();
        while let Some(res) = join_set.join_next().await {
            let Ok((bus, path, pid, app_name)) = res else {
                continue;
            };
            if pid > 0 {
                bus_map.insert(bus.clone(), pid);
            }
            let app_lower = app_name.to_ascii_lowercase();
            let mut score = 0i32;
            if let Some(tp) = target_pid {
                if pid == tp && pid > 0 {
                    score += 1000;
                }
            }
            if let Some(ref cls) = active_class_lower {
                if !app_lower.is_empty() && (app_lower.contains(cls) || cls.contains(&app_lower)) {
                    score += 150;
                }
            }
            if let Some(ref title) = active_title_lower {
                if !app_lower.is_empty() && title.contains(&app_lower) {
                    score += 60;
                }
            }
            // Deprioritize background desktop daemons when looking for an app window.
            if matches!(
                app_lower.as_str(),
                "kwin"
                    | "kded5"
                    | "ksmserver"
                    | "kglobalaccel"
                    | "klauncher"
                    | "kaccess"
                    | "activitymanager"
                    | "org_kde_powerdevil"
                    | "kscreen_backend_launcher"
                    | "xembedsniproxy"
                    | "gmenudbusmenuproxy"
                    | "discover.notifier"
                    | "xdg-desktop-portal-gtk"
                    | "xdg-desktop-portal-kde"
            ) {
                score -= 500;
            }
            ranked.push((score, pid, bus, path));
        }

        if let Ok(mut st) = self.freshness.lock() {
            for (b, p) in bus_map {
                st.bus_to_pid.insert(b, p);
            }
        }

        ranked.sort_by(|a, b| b.0.cmp(&a.0));
        Ok(ranked)
    }

    async fn walk_closed_menus_for_bus(
        conn: &Connection,
        bus: &str,
        app_path: &str,
        budget_ms: u64,
    ) -> Vec<UiNode> {
        let deadline = Instant::now() + Duration::from_millis(budget_ms);
        let Ok(app_children) = get_children(conn, bus, app_path).await else {
            return Vec::new();
        };

        // Find MenuBar nodes inside the app's focused/first windows (shallow search depth <= 4).
        let mut menu_bars: Vec<(String, String)> = Vec::new();
        let mut search: VecDeque<(String, String, usize)> = app_children
            .into_iter()
            .take(4)
            .map(|(b, p)| (b, p, 0))
            .collect();

        while let Some((b, p, d)) = search.pop_front() {
            if Instant::now() >= deadline || menu_bars.len() >= 2 {
                break;
            }
            if p.ends_with("/null") {
                continue;
            }
            let role = get_role(conn, &b, &p).await.unwrap_or(0);
            if role == 34 {
                // ATSPI_ROLE_MENU_BAR = 34
                menu_bars.push((b, p));
                continue;
            }
            if d < 4 && is_atspi_container_role(role) {
                if let Ok(ch) = get_children(conn, &b, &p).await {
                    for (cb, cp) in ch.into_iter().take(24) {
                        if !cp.ends_with("/null") {
                            search.push_back((cb, cp, d + 1));
                        }
                    }
                }
            }
        }

        let mut commands = Vec::new();
        for (mb_bus, mb_path) in menu_bars {
            let Ok(top_items) = get_children(conn, &mb_bus, &mb_path).await else {
                continue;
            };
            for (tb, tp) in top_items.into_iter().take(16) {
                if Instant::now() >= deadline {
                    break;
                }
                let (tname, textents, tchildren) = tokio::join!(
                    get_name(conn, &tb, &tp),
                    get_extents(conn, &tb, &tp),
                    get_children(conn, &tb, &tp),
                );
                let top_name = clean_label(&tname.unwrap_or_default());
                if top_name.is_empty() {
                    continue;
                }
                let anchor_bounds = textents.unwrap_or(Rect {
                    x: 0,
                    y: 0,
                    width: 40,
                    height: 24,
                });
                if let Ok(sub) = tchildren {
                    collect_menu_items(
                        conn,
                        sub,
                        vec![top_name],
                        anchor_bounds,
                        0,
                        deadline,
                        &mut commands,
                    )
                    .await;
                }
            }
        }
        commands
    }
}

async fn collect_menu_items(
    conn: &Connection,
    items: Vec<(String, String)>,
    path_prefix: Vec<String>,
    anchor_bounds: Rect,
    depth: usize,
    deadline: Instant,
    out: &mut Vec<UiNode>,
) {
    if depth >= 4 || items.len() > 60 || Instant::now() >= deadline || out.len() >= 200 {
        return;
    }
    // Concurrent bounded wave traversal (~10x faster on large menu bars like LibreOffice/VS Code).
    let mut queue: VecDeque<(String, String, Vec<String>, usize)> = items
        .into_iter()
        .map(|(b, p)| (b, p, path_prefix.clone(), depth))
        .collect();

    while !queue.is_empty() && Instant::now() < deadline && out.len() < 200 {
        let mut wave: Vec<(usize, String, String, Vec<String>, usize)> = Vec::new();
        while wave.len() < 16 {
            let Some((b, p, pref, d)) = queue.pop_front() else {
                break;
            };
            wave.push((wave.len(), b, p, pref, d));
        }

        let mut js = JoinSet::new();
        for (idx, b, p, pref, d) in wave {
            let c = conn.clone();
            js.spawn(async move {
                let (role_r, name_r, state_r, children_r) = tokio::join!(
                    get_role(&c, &b, &p),
                    get_name(&c, &b, &p),
                    get_state_bits(&c, &b, &p),
                    get_children(&c, &b, &p),
                );
                (
                    idx,
                    b,
                    p,
                    pref,
                    d,
                    role_r.unwrap_or(0),
                    clean_label(&name_r.unwrap_or_default()),
                    state_r.unwrap_or(0),
                    children_r.unwrap_or_default(),
                )
            });
        }

        let mut ordered = Vec::new();
        while let Some(res) = js.join_next().await {
            if let Ok(item) = res {
                ordered.push(item);
            }
        }
        ordered.sort_by_key(|x| x.0);

        for (_, b, p, prefix, d, role, name, state, children) in ordered {
            if out.len() >= 200 {
                break;
            }
            // ATSPI_ROLE_MENU = 33, POPUP_MENU = 41, MENU_ITEM = 35, CHECK_MENU_ITEM = 8, RADIO_MENU_ITEM = 45
            if matches!(role, 33 | 41) && !children.is_empty() && d < 3 && children.len() <= 60 {
                let mut next_prefix = prefix;
                if !name.is_empty()
                    && next_prefix.last().map(|s| s.as_str()) != Some(name.as_str())
                {
                    next_prefix.push(name);
                }
                for (cb, cp) in children {
                    if !cp.ends_with("/null") {
                        queue.push_back((cb, cp, next_prefix.clone(), d + 1));
                    }
                }
                continue;
            }

            if matches!(role, 35 | 8 | 45) && !name.is_empty() {
                if !children.is_empty() && d < 3 && children.len() <= 60 {
                    let mut next_prefix = prefix;
                    next_prefix.push(name);
                    for (cb, cp) in children {
                        if !cp.ends_with("/null") {
                            queue.push_back((cb, cp, next_prefix.clone(), d + 1));
                        }
                    }
                    continue;
                }
                let enabled = (state & STATE_ENABLED_BIT) != 0 || state == 0;
                out.push(UiNode {
                    id: String::new(),
                    backend_ref: format!("{b}|{p}"),
                    role: UiRole::MenuItem,
                    name,
                    value: None,
                    bounds: anchor_bounds,
                    enabled,
                    focused: false,
                    actions: vec!["click".to_string()],
                    window_id: None,
                    checked: if matches!(role, 8 | 45) {
                        Some((state & STATE_CHECKED_BIT) != 0)
                    } else {
                        None
                    },
                    menu_path: Some(prefix),
                    dialog_context: None,
                    scroll_bounds: None,
                    is_static_text: false,
                    is_heading: false,
                });
            }
        }
    }
}

#[async_trait]
impl A11yProvider for AtSpiClient {
    async fn snapshot_tree(&self, budget: &A11yWalkBudget) -> Result<Vec<UiNode>> {
        let rich = self.snapshot_rich(budget, None).await?;
        Ok(rich.nodes)
    }

    async fn snapshot_tree_with_hint(
        &self,
        budget: &A11yWalkBudget,
        hint: Option<&A11yFocusHint>,
    ) -> Result<Vec<UiNode>> {
        let rich = self.snapshot_rich(budget, hint).await?;
        Ok(rich.nodes)
    }

    async fn snapshot_rich(
        &self,
        budget: &A11yWalkBudget,
        hint: Option<&A11yFocusHint>,
    ) -> Result<A11ySnapshot> {
        let walk_t0 = Instant::now();
        let force_fresh = hint.map(|h| h.force_fresh).unwrap_or(false);
        let include_text = hint.map(|h| h.include_text).unwrap_or(false);
        let include_menus = hint.map(|h| h.include_menus).unwrap_or(false);
        let target_pid = hint.and_then(|h| h.active_window_pid);
        let target_title = hint.and_then(|h| h.active_window_title.as_deref());
        let target_region = hint.and_then(|h| h.region);

        // Fast path: TreeFreshness cache hit -> 0 ms walk!
        if !force_fresh {
            if let Some(pid) = target_pid {
                if let Ok(st) = self.freshness.lock() {
                    let ttl = self.effective_ttl_ms(&st);
                    if let Some(entry) = st.cached.get(&pid) {
                        let title_ok = match (&entry.window_title, target_title) {
                            (Some(a), Some(b)) => a == b,
                            (None, None) => true,
                            _ => false,
                        };
                        let text_ok = !include_text || entry.include_text;
                        let menus_ok = !include_menus || entry.include_menus;
                        // Superset region reuse: a full-window cache (`entry.region == None`)
                        // satisfies any sub-region request via <0.02ms in-memory filtering!
                        let region_exact = entry.region == target_region;
                        let region_superset = entry.region.is_none() && target_region.is_some();
                        if !entry.stale
                            && title_ok
                            && text_ok
                            && menus_ok
                            && (region_exact || region_superset)
                            && entry.cached_at.elapsed() < Duration::from_millis(ttl)
                        {
                            let nodes = if let (true, Some(r)) = (region_superset, target_region) {
                                entry
                                    .nodes
                                    .iter()
                                    .filter(|n| n.bounds.clamp_to(r).is_non_empty())
                                    .cloned()
                                    .collect()
                            } else {
                                entry.nodes.clone()
                            };
                            return Ok(A11ySnapshot {
                                nodes,
                                closed_menus: entry.closed_menus.clone(),
                                dialog_text: entry.dialog_text.clone(),
                                page_loading: entry.page_loading,
                                cached: true,
                                walk_ms: 0.0,
                                notification_count: self.notif_count.load(Ordering::SeqCst),
                            });
                        }
                    }
                }
            }
        }

        let conn = match self.get_conn().await {
            Ok(c) => c,
            Err(e) => {
                self.set_note(Some(e.to_string())).await;
                return Ok(A11ySnapshot {
                    walk_ms: walk_t0.elapsed().as_secs_f64() * 1000.0,
                    notification_count: self.notif_count.load(Ordering::SeqCst),
                    ..Default::default()
                });
            }
        };

        let (window_seq_before, bus_seq_snapshot) = {
            if let Ok(st) = self.freshness.lock() {
                (st.window_seq, st.bus_seq.clone())
            } else {
                (0, HashMap::new())
            }
        };
        let deadline = Instant::now() + Duration::from_millis(budget.budget_ms);

        let ranked_apps = match self.resolve_target_apps(&conn, hint).await {
            Ok(a) => a,
            Err(e) => {
                self.invalidate_conn().await;
                self.set_note(Some(format!("AT-SPI2 registry GetChildren failed: {e}")))
                    .await;
                return Ok(A11ySnapshot {
                    walk_ms: walk_t0.elapsed().as_secs_f64() * 1000.0,
                    notification_count: self.notif_count.load(Ordering::SeqCst),
                    ..Default::default()
                });
            }
        };

        if ranked_apps.is_empty() {
            self.set_note(Some(
                "AT-SPI2 registry has 0 registered applications (restart target app or launch Chrome with --force-renderer-accessibility)"
                    .to_string(),
            ))
            .await;
            return Ok(A11ySnapshot {
                walk_ms: walk_t0.elapsed().as_secs_f64() * 1000.0,
                notification_count: self.notif_count.load(Ordering::SeqCst),
                ..Default::default()
            });
        }

        // If we matched the target foreground app by PID or class/title, walk ONLY that app
        // (just like Skyfall's liveTree!) so we never waste budget on 22 background desktop daemons.
        let top_score = ranked_apps[0].0;
        let selected_apps: Vec<(u32, String, String)> = if top_score >= 100 {
            ranked_apps
                .into_iter()
                .filter(|(s, _, _, _)| *s >= 100)
                .take(2)
                .map(|(_, pid, bus, path)| (pid, bus, path))
                .collect()
        } else {
            ranked_apps
                .into_iter()
                .filter(|(s, _, _, _)| *s >= 0)
                .take(4)
                .map(|(_, pid, bus, path)| (pid, bus, path))
                .collect()
        };

        let primary_bus = selected_apps
            .first()
            .map(|(_, b, p)| (b.clone(), p.clone()));
        let active_title_lower = target_title.map(|s| s.to_ascii_lowercase());

        // Enqueue top-level windows of selected apps, scoring by title, active state, and visible bounds
        // (Qt/KDE apps often leave main window Name="" while creating hidden "Offscreen" helper frames!).
        let mut frontier: Vec<(String, String, usize, Option<String>, Option<Rect>)> = Vec::new();
        for (_pid, bus, path) in &selected_apps {
            if Instant::now() >= deadline {
                break;
            }
            if let Ok(app_children) = get_children(&conn, bus, path).await {
                let mut wins: Vec<(i32, String, String)> = Vec::new();
                let mut fset = JoinSet::new();
                for (cbus, cpath) in app_children.into_iter().take(16) {
                    if cpath.ends_with("/null") {
                        continue;
                    }
                    let c = conn.clone();
                    fset.spawn(async move {
                        let (name_r, ext_r, st_r) = tokio::join!(
                            get_name(&c, &cbus, &cpath),
                            get_extents(&c, &cbus, &cpath),
                            get_state_bits(&c, &cbus, &cpath),
                        );
                        (
                            cbus,
                            cpath,
                            name_r.unwrap_or_default(),
                            ext_r.unwrap_or_default(),
                            st_r.unwrap_or(0),
                        )
                    });
                }
                while let Some(res) = fset.join_next().await {
                    let Ok((cbus, cpath, wname, wext, wst)) = res else {
                        continue;
                    };
                    let wn = wname.to_ascii_lowercase();
                    if wn == "offscreen" {
                        continue;
                    }
                    let mut wscore = 0i32;
                    if let Some(ref title) = active_title_lower {
                        if !wn.is_empty() && (wn == *title || wn.contains(title) || title.contains(&wn))
                        {
                            wscore += 250;
                        }
                    }
                    if (wst & STATE_ACTIVE_BIT) != 0 {
                        wscore += 120;
                    }
                    if (wst & STATE_SHOWING_BIT) != 0 {
                        wscore += 60;
                    }
                    if wext.is_non_empty() {
                        let area = (wext.width as i64) * (wext.height as i64);
                        wscore += 80 + ((area / 20_000).min(120) as i32);
                        if let Some(reg) = target_region {
                            if wext.clamp_to(reg).is_non_empty() {
                                wscore += 100;
                            }
                        }
                    } else {
                        wscore -= 100;
                    }
                    wins.push((wscore, cbus, cpath));
                }
                wins.sort_by(|a, b| b.0.cmp(&a.0));
                let take_n = if wins.first().map(|w| w.0 >= 300).unwrap_or(false) {
                    1
                } else {
                    3
                };
                for (_ws, cbus, cpath) in wins.into_iter().take(take_n) {
                    frontier.push((cbus, cpath, 1, None, None));
                }
            }
        }

        let clip_bounds = hint.and_then(|h| h.region.or(h.screen_bounds));
        let screen_area = hint
            .and_then(|h| h.screen_bounds)
            .map(|r| (r.width as u64) * (r.height as u64))
            .unwrap_or(0);

        // Concurrent wave-by-wave traversal (preserving sibling order within each wave!).
        let sem = Arc::new(Semaphore::new(MAX_CONCURRENT_DBUS));
        let mut results: Vec<UiNode> = Vec::with_capacity(budget.max_nodes.min(256));
        let mut seen_keys: HashSet<(String, i32, i32, u32, u32, String)> = HashSet::new();
        let mut active_dialog_text: Option<String> = None;
        let mut page_loading = false;
        let mut visited_count = 0usize;
        let max_visits = (budget.max_nodes * 6).max(1200);

        while !frontier.is_empty()
            && results.len() < budget.max_nodes
            && visited_count < max_visits
            && Instant::now() < deadline
        {
            let batch_len = frontier.len().min(64);
            let wave: Vec<_> = frontier.drain(..batch_len).collect();
            visited_count += wave.len();

            let mut tasks = JoinSet::new();
            for (order_idx, (bus, path, depth, dlg_ctx, scroll_rect)) in wave.into_iter().enumerate() {
                if depth > budget.max_depth {
                    continue;
                }
                let c = conn.clone();
                let s = sem.clone();
                let max_depth = budget.max_depth;
                tasks.spawn(async move {
                    let _permit = s.acquire_owned().await.ok()?;
                    let (state_res, role_res, name_res, extents_res) = tokio::join!(
                        get_state_bits(&c, &bus, &path),
                        get_role(&c, &bus, &path),
                        get_name(&c, &bus, &path),
                        get_extents(&c, &bus, &path),
                    );
                    let state_opt = state_res.ok();
                    let state_bits = state_opt.unwrap_or(0);
                    if (state_bits & STATE_DEFUNCT_BIT) != 0 {
                        return None;
                    }
                    let role_num = role_res.unwrap_or(0);
                    let is_container = is_atspi_container_role(role_num);

                    // Skip closed menus (0x0), null paths, and hidden 0x0 containers (Qt creates huge hidden filler subtrees!).
                    let bounds = extents_res.unwrap_or_default();
                    if matches!(role_num, ROLE_MENU | ROLE_POPUP_MENU) && !bounds.is_non_empty() {
                        return None;
                    }
                    if let Some(bits) = state_opt {
                        let showing = (bits & STATE_SHOWING_BIT) != 0;
                        let visible = (bits & STATE_VISIBLE_BIT) != 0;
                        if bits != 0 && !showing && !visible {
                            if !is_container {
                                return None;
                            }
                            if !bounds.is_non_empty()
                                && !matches!(
                                    role_num,
                                    ROLE_FRAME
                                        | ROLE_WINDOW
                                        | ROLE_APPLICATION
                                        | ROLE_DOCUMENT_FRAME
                                        | ROLE_DOCUMENT_WEB
                                )
                            {
                                return None;
                            }
                        }
                    }

                    let role = map_atspi_role_with_state(role_num, state_bits);
                    let name = clean_label(&name_res.unwrap_or_default());

                    // Fetch extra metadata only when needed (saves massive D-Bus traffic!).
                    let is_text_like = matches!(role, UiRole::TextField | UiRole::ComboBox)
                        || is_static_text_role(role_num, state_bits);
                    let is_interactive_role = role.is_interactive();

                    let (actions, value, children) = tokio::join!(
                        async {
                            if is_interactive_role || (!is_container && !name.is_empty()) {
                                get_actions(&c, &bus, &path).await.unwrap_or_default()
                            } else {
                                Vec::new()
                            }
                        },
                        async {
                            if is_text_like && role != UiRole::PasswordField {
                                get_text_value(&c, &bus, &path).await
                            } else {
                                None
                            }
                        },
                        async {
                            // Don't descend into leaf controls or static text.
                            if depth < max_depth && !is_leaf_role(role_num) {
                                get_children(&c, &bus, &path).await.unwrap_or_default()
                            } else {
                                Vec::new()
                            }
                        }
                    );

                    Some(FetchedNode {
                        order_idx,
                        bus,
                        path,
                        depth,
                        role_num,
                        role,
                        name,
                        value,
                        bounds,
                        state_opt,
                        state_bits,
                        actions,
                        children,
                        dlg_ctx,
                        scroll_rect,
                    })
                });
            }

            let mut fetched: Vec<FetchedNode> = Vec::with_capacity(batch_len);
            while let Some(res) = tasks.join_next().await {
                if let Ok(Some(node)) = res {
                    fetched.push(node);
                }
            }
            fetched.sort_by_key(|n| n.order_idx);

            let mut next_priority: Vec<(String, String, usize, Option<String>, Option<Rect>)> =
                Vec::new();
            let mut next_normal: Vec<(String, String, usize, Option<String>, Option<Rect>)> =
                Vec::new();

            for node in fetched {
                if results.len() >= budget.max_nodes {
                    break;
                }

                // Track browser page loading state (DocumentWeb=95 / DocumentFrame=82 STATE_BUSY).
                if matches!(node.role_num, ROLE_DOCUMENT_FRAME | ROLE_DOCUMENT_WEB)
                    && (node.state_bits & STATE_BUSY_BIT) != 0
                {
                    page_loading = true;
                }

                // Track dialog/alert context even when dialog Name is empty (common in GTK/Qt/Web!).
                let mut child_dlg = node.dlg_ctx.clone();
                if matches!(node.role_num, ROLE_ALERT | ROLE_DIALOG) {
                    child_dlg = Some(node.name.clone());
                    if !node.name.is_empty() && active_dialog_text.is_none() {
                        active_dialog_text = Some(node.name.clone());
                    }
                } else if child_dlg.is_some() && is_static_text_role(node.role_num, node.state_bits) {
                    let txt = node
                        .value
                        .as_deref()
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or(&node.name);
                    if !txt.trim().is_empty() {
                        let cleaned = clean_label(txt);
                        let combined = match &active_dialog_text {
                            Some(existing) if existing.len() < 400 => {
                                format!("{existing} {cleaned}")
                            }
                            Some(existing) => existing.clone(),
                            None => cleaned,
                        };
                        active_dialog_text = Some(combined.clone());
                        child_dlg = Some(combined);
                    }
                }

                // Track enclosing ScrollPane (ATSPI_ROLE_SCROLL_PANE = 49) viewport bounds.
                let child_scroll = if node.role_num == ROLE_SCROLL_PANE && node.bounds.is_non_empty() {
                    Some(node.bounds)
                } else {
                    node.scroll_rect
                };

                let is_container = is_atspi_container_role(node.role_num);
                let in_view = node.bounds.is_non_empty()
                    && clip_bounds
                        .map(|cb| node.bounds.clamp_to(cb).is_non_empty())
                        .unwrap_or(true);
                let too_huge_bg = screen_area > 0
                    && ((node.bounds.width as u64) * (node.bounds.height as u64)) * 100
                        >= screen_area * 95
                    && !matches!(node.role, UiRole::TextField | UiRole::PasswordField);

                let is_heading = node.role_num == ROLE_HEADING;
                let is_static_text = is_static_text_role(node.role_num, node.state_bits);
                let is_switch_role = matches!(
                    node.role_num,
                    ROLE_CHECK_BOX
                        | ROLE_CHECK_MENU_ITEM
                        | ROLE_RADIO_BUTTON
                        | ROLE_RADIO_MENU_ITEM
                        | ROLE_TOGGLE_BUTTON
                ) || node.role.is_switch_like();

                if in_view && !too_huge_bg {
                    let mut include_interactive = node.role.is_interactive();
                    if !include_interactive
                        && !is_container
                        && has_clickable_action(&node.actions)
                    {
                        include_interactive = true;
                    }

                    let effective_name = if !node.name.is_empty() {
                        node.name.clone()
                    } else if matches!(node.role, UiRole::PasswordField) {
                        "Password".to_string()
                    } else if matches!(node.role, UiRole::TextField) {
                        // Skyfall WindowText: include unnamed editable text fields so agents can type in blank notes!
                        "unnamed".to_string()
                    } else if is_static_text || is_heading {
                        node.value
                            .as_deref()
                            .map(clean_label)
                            .unwrap_or_default()
                    } else {
                        String::new()
                    };

                    if include_interactive && !effective_name.is_empty() {
                        let dedup_key = (
                            node.role.short_tag().to_string(),
                            node.bounds.x,
                            node.bounds.y,
                            node.bounds.width,
                            node.bounds.height,
                            effective_name.clone(),
                        );
                        if seen_keys.insert(dedup_key) {
                            let checked = if is_switch_role {
                                Some((node.state_bits & STATE_CHECKED_BIT) != 0)
                            } else {
                                None
                            };
                            results.push(UiNode {
                                id: String::new(),
                                backend_ref: format!("{}|{}", node.bus, node.path),
                                role: node.role.clone(),
                                name: effective_name,
                                value: if node.role == UiRole::PasswordField {
                                    None
                                } else {
                                    node.value.clone()
                                },
                                bounds: node.bounds,
                                enabled: (node.state_bits & STATE_ENABLED_BIT) != 0
                                    || node.state_opt.is_none(),
                                focused: (node.state_bits & STATE_FOCUSED_BIT) != 0,
                                actions: node.actions.clone(),
                                window_id: None,
                                checked,
                                menu_path: None,
                                dialog_context: child_dlg.clone(),
                                scroll_bounds: child_scroll,
                                is_static_text: false,
                                is_heading: false,
                            });
                        }
                    } else if include_text && (is_static_text || is_heading) && !effective_name.is_empty() {
                        let dedup_key = (
                            if is_heading { "heading" } else { "text" }.to_string(),
                            node.bounds.x,
                            node.bounds.y,
                            node.bounds.width,
                            node.bounds.height,
                            effective_name.clone(),
                        );
                        if seen_keys.insert(dedup_key) {
                            results.push(UiNode {
                                id: String::new(),
                                backend_ref: format!("{}|{}", node.bus, node.path),
                                role: UiRole::Other(if is_heading {
                                    "heading".into()
                                } else {
                                    "static_text".into()
                                }),
                                name: effective_name,
                                value: None,
                                bounds: node.bounds,
                                enabled: true,
                                focused: false,
                                actions: Vec::new(),
                                window_id: None,
                                checked: None,
                                menu_path: None,
                                dialog_context: child_dlg.clone(),
                                scroll_bounds: child_scroll,
                                is_static_text: !is_heading,
                                is_heading,
                            });
                        }
                    }
                }

                // Queue children: prioritize ToolBar/MenuBar/Frame children (Skyfall AXWalk).
                let child_cap = if matches!(node.role_num, ROLE_TABLE | ROLE_TREE | ROLE_TREE_TABLE | ROLE_LIST) {
                    // Table / Tree / TreeTable / List: cap children to avoid 20,000-row stalls.
                    48
                } else {
                    80
                };
                for (cbus, cpath) in node.children.into_iter().take(child_cap) {
                    if cpath.ends_with("/null") {
                        continue;
                    }
                    let item = (
                        cbus,
                        cpath,
                        node.depth + 1,
                        child_dlg.clone(),
                        child_scroll,
                    );
                    if matches!(node.role_num, ROLE_TOOL_BAR | ROLE_MENU_BAR | ROLE_FRAME) && node.depth <= 2 {
                        next_priority.push(item);
                    } else {
                        next_normal.push(item);
                    }
                }
            }

            // Priority items go to front of frontier, normal items follow.
            if !next_priority.is_empty() {
                next_priority.extend(next_normal);
                next_priority.extend(frontier);
                frontier = next_priority;
            } else {
                frontier.extend(next_normal);
            }
        }

        // Backfill collected active_dialog_text onto dialog buttons that were visited while dialog name was empty!
        if let Some(ref dlg) = active_dialog_text {
            for n in &mut results {
                if n.dialog_context
                    .as_deref()
                    .map(|d| d.trim().is_empty())
                    .unwrap_or(false)
                {
                    n.dialog_context = Some(dlg.clone());
                }
            }
        }

        // Optionally collect closed menu bar commands (Skyfall ClosedMenus).
        let closed_menus = if include_menus {
            if let Some((ref mbus, ref mpath)) = primary_bus {
                Self::walk_closed_menus_for_bus(&conn, mbus, mpath, 250).await
            } else {
                Vec::new()
            }
        } else {
            Vec::new()
        };

        let walk_ms = walk_t0.elapsed().as_secs_f64() * 1000.0;
        let notif_after = self.notif_count.load(Ordering::SeqCst);

        // Cache into TreeFreshness keyed by target_pid AND tracking walked bus names (Flatpak/Snap safe!).
        // Only mark `stale` if a window event or an event on ONE OF OUR walked buses arrived mid-walk!
        if let Some(pid) = target_pid {
            let walked_buses: HashSet<String> = selected_apps.iter().map(|(_, b, _)| b.clone()).collect();
            if let Ok(mut st) = self.freshness.lock() {
                let mutated_mid_walk = st.window_seq != window_seq_before
                    || walked_buses.iter().any(|b| {
                        st.bus_seq.get(b).copied().unwrap_or(0)
                            != bus_seq_snapshot.get(b).copied().unwrap_or(0)
                    });
                if st.cached.len() > 16 {
                    st.cached.clear();
                }
                st.cached.insert(
                    pid,
                    CachedTree {
                        buses: walked_buses,
                        window_title: target_title.map(|s| s.to_string()),
                        region: target_region,
                        include_text,
                        include_menus,
                        nodes: results.clone(),
                        closed_menus: closed_menus.clone(),
                        dialog_text: active_dialog_text.clone(),
                        page_loading,
                        cached_at: Instant::now(),
                        stale: mutated_mid_walk,
                    },
                );
            }
        }

        if results.is_empty() {
            self.set_note(Some(
                "AT-SPI2 connected but returned 0 interactive nodes for current window (Chrome may require --force-renderer-accessibility or relaunch after IsEnabled=true)"
                    .to_string(),
            ))
            .await;
        } else {
            self.set_note(None).await;
        }

        Ok(A11ySnapshot {
            nodes: results,
            closed_menus,
            dialog_text: active_dialog_text,
            page_loading,
            cached: false,
            walk_ms,
            notification_count: notif_after,
        })
    }

    async fn list_closed_menus(&self, pid: u32, budget_ms: u64) -> Result<Vec<UiNode>> {
        let conn = self.get_conn().await?;
        let hint = A11yFocusHint {
            active_window_pid: Some(pid),
            ..Default::default()
        };
        let ranked = self.resolve_target_apps(&conn, Some(&hint)).await?;
        if let Some((_, _, bus, path)) = ranked.into_iter().find(|(_, p, _, _)| *p == pid) {
            return Ok(Self::walk_closed_menus_for_bus(&conn, &bus, &path, budget_ms).await);
        }
        Ok(Vec::new())
    }

    fn notification_count(&self) -> u64 {
        self.notif_count.load(Ordering::SeqCst)
    }

    fn invalidate_cache(&self) {
        if let Ok(mut st) = self.freshness.lock() {
            for entry in st.cached.values_mut() {
                entry.stale = true;
            }
        }
    }

    async fn fallback_elements_from_frame(&self, frame: &RawFrame, region: Rect) -> Vec<UiNode> {
        if !tesseract_available() {
            return Vec::new();
        }
        let rgba = frame.rgba.clone();
        let w = frame.width;
        let h = frame.height;
        let nodes = tokio::task::spawn_blocking(move || run_tesseract_ocr(&rgba, w, h, region))
            .await
            .unwrap_or_default();
        if !nodes.is_empty() {
            self.set_note(Some(format!(
                "AT-SPI2 returned 0 nodes; populated {} elements via local tesseract OCR fallback",
                nodes.len()
            )))
            .await;
        }
        nodes
    }

    async fn resolve_node(&self, backend_ref: &str) -> Result<Option<UiNode>> {
        if backend_ref.starts_with("ocr|") {
            return Ok(None);
        }
        let Some((bus, path)) = backend_ref.split_once('|') else {
            return Ok(None);
        };
        let Ok(conn) = self.get_conn().await else {
            return Ok(None);
        };
        let (state_bits, role_num, name, extents, actions) = tokio::join!(
            get_state_bits(&conn, bus, path),
            get_role(&conn, bus, path),
            get_name(&conn, bus, path),
            get_extents(&conn, bus, path),
            get_actions(&conn, bus, path),
        );
        let state_bits = state_bits.unwrap_or(0);
        if (state_bits & STATE_DEFUNCT_BIT) != 0 {
            return Ok(None);
        }
        let role_num = role_num.unwrap_or(0);
        let role = map_atspi_role_with_state(role_num, state_bits);
        let bounds = extents.unwrap_or_default();
        // Closed menu items have 0x0 bounds but are still valid live nodes for DoAction!
        if !bounds.is_non_empty() && role != UiRole::MenuItem {
            return Ok(None);
        }
        let is_switch = matches!(
            role_num,
            ROLE_CHECK_BOX
                | ROLE_CHECK_MENU_ITEM
                | ROLE_RADIO_BUTTON
                | ROLE_RADIO_MENU_ITEM
                | ROLE_TOGGLE_BUTTON
        ) || role.is_switch_like();

        Ok(Some(UiNode {
            id: String::new(),
            backend_ref: backend_ref.to_string(),
            role,
            name: clean_label(&name.unwrap_or_default()),
            value: None,
            bounds,
            enabled: (state_bits & STATE_ENABLED_BIT) != 0 || state_bits == 0,
            focused: (state_bits & STATE_FOCUSED_BIT) != 0,
            actions: actions.unwrap_or_default(),
            window_id: None,
            checked: if is_switch {
                Some((state_bits & STATE_CHECKED_BIT) != 0)
            } else {
                None
            },
            menu_path: None,
            dialog_context: None,
            scroll_bounds: None,
            is_static_text: false,
            is_heading: false,
        }))
    }

    async fn invoke_action(&self, backend_ref: &str, action_name: &str) -> Result<bool> {
        if backend_ref.starts_with("ocr|") {
            return Ok(false);
        }
        let Some((bus, path)) = backend_ref.split_once('|') else {
            return Ok(false);
        };
        let conn = self.get_conn().await?;
        let actions = get_actions(&conn, bus, path).await.unwrap_or_default();
        let Some(idx) = actions
            .iter()
            .position(|a| a.eq_ignore_ascii_case(action_name))
        else {
            return Ok(false);
        };
        let msg = timeout(
            CALL_TIMEOUT,
            conn.call_method(
                Some(bus),
                path,
                Some("org.a11y.atspi.Action"),
                "DoAction",
                &(idx as i32),
            ),
        )
        .await
        .map_err(|_| SkydiveError::Timeout("atspi DoAction timeout".into()))?
        .map_err(|e| SkydiveError::Io(e.to_string()))?;
        let ok: bool = msg.body().deserialize().unwrap_or(false);
        if ok {
            self.invalidate_cache();
        }
        Ok(ok)
    }

    /// Skyfall-style readback-verified semantic text insertion (`AXActions.insert` / `insertionLanded`).
    /// Never blindly reports success when Chromium/Qt ignores EditableText writes!
    async fn set_text(&self, backend_ref: &str, text: &str, clear_first: bool) -> Result<bool> {
        if backend_ref.starts_with("ocr|") {
            return Ok(false);
        }
        let Some((bus, path)) = backend_ref.split_once('|') else {
            return Ok(false);
        };
        let conn = self.get_conn().await?;

        // Refuse semantic overwrite on password fields; let clipboard/keys path handle after confirmation.
        let role_num = get_role(&conn, bus, path).await.unwrap_or(0);
        if role_num == 40 {
            return Ok(false);
        }

        let before = get_text_value(&conn, bus, path).await;

        let write_ok = if clear_first || before.as_deref().map(|s| s.is_empty()).unwrap_or(false) {
            let msg = timeout(
                CALL_TIMEOUT,
                conn.call_method(
                    Some(bus),
                    path,
                    Some("org.a11y.atspi.EditableText"),
                    "SetTextContents",
                    &(text,),
                ),
            )
            .await
            .map_err(|_| SkydiveError::Timeout("atspi SetTextContents timeout".into()))?
            .map_err(|e| SkydiveError::Io(e.to_string()))?;
            msg.body().deserialize().unwrap_or(false)
        } else {
            let pos = before.as_ref().map(|s| s.chars().count() as i32).unwrap_or(0);
            let len = text.chars().count() as i32;
            let msg = timeout(
                CALL_TIMEOUT,
                conn.call_method(
                    Some(bus),
                    path,
                    Some("org.a11y.atspi.EditableText"),
                    "InsertText",
                    &(pos, text, len),
                ),
            )
            .await
            .map_err(|_| SkydiveError::Timeout("atspi InsertText timeout".into()))?
            .map_err(|e| SkydiveError::Io(e.to_string()))?;
            msg.body().deserialize().unwrap_or(false)
        };

        if !write_ok {
            return Ok(false);
        }

        // Readback verification (up to 3 short polls) just like Skyfall's `insertionLanded`.
        if text.is_empty() {
            self.invalidate_cache();
            return Ok(true);
        }
        for attempt in 0..3 {
            if attempt > 0 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            if let Some(after) = get_text_value(&conn, bus, path).await {
                if after.contains(text) {
                    self.invalidate_cache();
                    return Ok(true);
                }
            }
        }
        // Readback did not reflect the text -> return false so executor falls back to click + paste!
        Ok(false)
    }

    async fn status_note(&self) -> Option<String> {
        self.last_status_note.lock().await.clone()
    }
}

/// Minimal adapter to poll zbus `MessageStream` without pulling in `futures-util`.
mod tokio_stream_ext {
    use std::future::Future;
    use std::pin::Pin;
    use std::task::{Context, Poll};
    use zbus::export::ordered_stream::OrderedStream;
    use zbus::MessageStream;

    pub trait NextMessage {
        fn next_msg(&mut self) -> NextMsgFuture<'_>;
    }

    impl NextMessage for MessageStream {
        fn next_msg(&mut self) -> NextMsgFuture<'_> {
            NextMsgFuture(self)
        }
    }

    pub struct NextMsgFuture<'a>(&'a mut MessageStream);

    impl Future for NextMsgFuture<'_> {
        type Output = Option<zbus::Result<zbus::Message>>;

        fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
            match Pin::new(&mut *self.0).poll_next_before(cx, None) {
                Poll::Ready(zbus::export::ordered_stream::PollResult::Item { data, .. }) => {
                    Poll::Ready(Some(data))
                }
                Poll::Ready(zbus::export::ordered_stream::PollResult::Terminated) => {
                    Poll::Ready(None)
                }
                Poll::Ready(zbus::export::ordered_stream::PollResult::NoneBefore)
                | Poll::Pending => Poll::Pending,
            }
        }
    }
}

struct FetchedNode {
    order_idx: usize,
    bus: String,
    path: String,
    depth: usize,
    role_num: u32,
    role: UiRole,
    name: String,
    value: Option<String>,
    bounds: Rect,
    state_opt: Option<u32>,
    state_bits: u32,
    actions: Vec<String>,
    children: Vec<(String, String)>,
    dlg_ctx: Option<String>,
    scroll_rect: Option<Rect>,
}

fn clean_label(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(120));
    let mut last_space = false;
    for ch in raw.chars() {
        if ch.is_whitespace() {
            if !out.is_empty() && !last_space {
                out.push(' ');
            }
            last_space = true;
        } else {
            out.push(ch);
            last_space = false;
        }
        if out.chars().count() >= 120 {
            break;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

/// Probe host AT-SPI2 bus status synchronously for `skydive-cli doctor` / health checks.
pub fn probe_atspi_status() -> (bool, String) {
    let out = Command::new("dbus-send")
        .args([
            "--session",
            "--print-reply=literal",
            "--dest=org.a11y.Bus",
            "/org/a11y/bus",
            "org.a11y.Bus.GetAddress",
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output();
    let Ok(out) = out else {
        return (false, "dbus-send unavailable to probe org.a11y.Bus".into());
    };
    if !out.status.success() {
        return (false, "org.a11y.Bus not reachable on session D-Bus".into());
    }
    let addr = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if let Some(sock) = extract_unix_path(&addr) {
        if !Path::new(&sock).exists() {
            return (
                false,
                format!(
                    "AT-SPI2 socket missing at {sock} (run: systemctl --user restart at-spi-dbus-bus.service)"
                ),
            );
        }
    }
    let enabled = Command::new("dbus-send")
        .args([
            "--session",
            "--print-reply=literal",
            "--dest=org.a11y.Bus",
            "/org/a11y/bus",
            "org.freedesktop.DBus.Properties.Get",
            "string:org.a11y.Status",
            "string:IsEnabled",
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).contains("true"))
        .unwrap_or(false);
    (
        true,
        format!(
            "AT-SPI2 bus reachable (IsEnabled={enabled}, TreeFreshness=on, tesseract_ocr_fallback={})",
            tesseract_available()
        ),
    )
}

async fn ensure_a11y_enabled(session: &Connection) {
    for prop in ["IsEnabled", "ScreenReaderEnabled"] {
        let cur = timeout(
            Duration::from_millis(200),
            session.call_method(
                Some("org.a11y.Bus"),
                "/org/a11y/bus",
                Some("org.freedesktop.DBus.Properties"),
                "Get",
                &("org.a11y.Status", prop),
            ),
        )
        .await
        .ok()
        .and_then(|r| r.ok())
        .and_then(|m| m.body().deserialize::<OwnedValue>().ok())
        .and_then(|v| bool::try_from(v).ok());

        if cur == Some(false) {
            let res = timeout(
                Duration::from_millis(200),
                session.call_method(
                    Some("org.a11y.Bus"),
                    "/org/a11y/bus",
                    Some("org.freedesktop.DBus.Properties"),
                    "Set",
                    &("org.a11y.Status", prop, Value::Bool(true)),
                ),
            )
            .await;
            if matches!(res, Ok(Ok(_))) {
                info!("enabled org.a11y.Status.{prop}=true on session D-Bus");
            }
        }
    }
}

fn extract_unix_path(dbus_addr: &str) -> Option<String> {
    let rest = dbus_addr.strip_prefix("unix:")?;
    for part in rest.split(',') {
        if let Some(p) = part.strip_prefix("path=") {
            if !p.is_empty() {
                return Some(p.to_string());
            }
        }
    }
    None
}

pub fn tesseract_available() -> bool {
    static AVAILABLE: OnceLock<bool> = OnceLock::new();
    *AVAILABLE.get_or_init(|| {
        Command::new("tesseract")
            .arg("--version")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    })
}

fn run_tesseract_ocr(rgba: &[u8], width: u32, height: u32, region: Rect) -> Vec<UiNode> {
    if width == 0 || height == 0 || rgba.len() < (width as usize) * (height as usize) * 4 {
        return Vec::new();
    }
    let mut child = match Command::new("tesseract")
        .args(["stdin", "stdout", "--psm", "11", "tsv"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(c) => c,
        Err(_) => return Vec::new(),
    };

    if let Some(mut stdin) = child.stdin.take() {
        let header = format!("P6\n{width} {height}\n255\n");
        let mut ppm = Vec::with_capacity(header.len() + (width as usize) * (height as usize) * 3);
        ppm.extend_from_slice(header.as_bytes());
        for px in rgba.chunks_exact(4) {
            ppm.push(px[0]);
            ppm.push(px[1]);
            ppm.push(px[2]);
        }
        let _ = stdin.write_all(&ppm);
    }

    let Ok(output) = child.wait_with_output() else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }

    let scale_x = region.width as f32 / width as f32;
    let scale_y = region.height as f32 / height as f32;
    let tsv = String::from_utf8_lossy(&output.stdout);

    #[derive(Default)]
    struct LineAcc {
        words: Vec<String>,
        x0: i32,
        y0: i32,
        x1: i32,
        y1: i32,
        initialized: bool,
    }

    let mut lines: BTreeMap<(i32, i32, i32), LineAcc> = BTreeMap::new();
    for line in tsv.lines().skip(1) {
        let cols: Vec<&str> = line.split('\t').collect();
        if cols.len() < 12 {
            continue;
        }
        let conf: f32 = cols[10].trim().parse().unwrap_or(-1.0);
        let text = cols[11].trim();
        if conf < 55.0 || text.is_empty() {
            continue;
        }
        let block: i32 = cols[2].parse().unwrap_or(0);
        let par: i32 = cols[3].parse().unwrap_or(0);
        let lnum: i32 = cols[4].parse().unwrap_or(0);
        let left: i32 = cols[6].parse().unwrap_or(0);
        let top: i32 = cols[7].parse().unwrap_or(0);
        let w: i32 = cols[8].parse().unwrap_or(0);
        let h: i32 = cols[9].parse().unwrap_or(0);
        if w <= 2 || h <= 4 {
            continue;
        }
        let entry = lines.entry((block, par, lnum)).or_default();
        entry.words.push(text.to_string());
        if !entry.initialized {
            entry.x0 = left;
            entry.y0 = top;
            entry.x1 = left + w;
            entry.y1 = top + h;
            entry.initialized = true;
        } else {
            entry.x0 = entry.x0.min(left);
            entry.y0 = entry.y0.min(top);
            entry.x1 = entry.x1.max(left + w);
            entry.y1 = entry.y1.max(top + h);
        }
    }

    let mut nodes = Vec::new();
    for ((b, p, l), acc) in lines {
        if nodes.len() >= 120 {
            break;
        }
        let label = acc.words.join(" ");
        if label.trim().is_empty() {
            continue;
        }
        let sx = region.x + (acc.x0 as f32 * scale_x).round() as i32;
        let sy = region.y + (acc.y0 as f32 * scale_y).round() as i32;
        let sw = ((acc.x1 - acc.x0) as f32 * scale_x).round().max(6.0) as u32;
        let sh = ((acc.y1 - acc.y0) as f32 * scale_y).round().max(6.0) as u32;
        nodes.push(UiNode {
            id: String::new(),
            backend_ref: format!("ocr|{b}:{p}:{l}"),
            role: UiRole::Other("ocr_text".to_string()),
            name: label,
            value: None,
            bounds: Rect {
                x: sx,
                y: sy,
                width: sw,
                height: sh,
            },
            enabled: true,
            focused: false,
            actions: Vec::new(),
            window_id: None,
            checked: None,
            menu_path: None,
            dialog_context: None,
            scroll_bounds: None,
            is_static_text: false,
            is_heading: false,
        });
    }
    nodes
}

fn has_clickable_action(actions: &[String]) -> bool {
    actions.iter().any(|a| {
        let l = a.to_ascii_lowercase();
        matches!(
            l.as_str(),
            "click" | "press" | "activate" | "jump" | "toggle" | "open"
        )
    })
}

fn is_static_text_role(role: u32, state_bits: u32) -> bool {
    matches!(role, ROLE_LABEL | ROLE_PARAGRAPH | ROLE_HEADING | ROLE_STATIC)
        || (role == ROLE_TEXT && (state_bits & STATE_EDITABLE_BIT) == 0)
}

fn is_leaf_role(role: u32) -> bool {
    matches!(
        role,
        ROLE_CHECK_BOX
            | ROLE_CHECK_MENU_ITEM
            | ROLE_ENTRY
            | ROLE_LABEL
            | ROLE_PASSWORD_TEXT
            | ROLE_PUSH_BUTTON
            | ROLE_RADIO_BUTTON
            | ROLE_RADIO_MENU_ITEM
            | ROLE_SCROLL_BAR
            | ROLE_SEPARATOR
            | ROLE_SLIDER
            | ROLE_TOGGLE_BUTTON
            | ROLE_STATIC
    )
}

fn is_atspi_container_role(role: u32) -> bool {
    matches!(
        role,
        ROLE_ALERT
            | ROLE_DIALOG
            | ROLE_FILLER
            | ROLE_FRAME
            | ROLE_INTERNAL_FRAME
            | ROLE_LAYERED_PANE
            | ROLE_LIST
            | ROLE_MENU_BAR
            | ROLE_PAGE_TAB_LIST
            | ROLE_PANEL
            | ROLE_ROOT_PANE
            | ROLE_SCROLL_PANE
            | ROLE_SPLIT_PANE
            | ROLE_TABLE
            | ROLE_TOOL_BAR
            | ROLE_TREE
            | ROLE_TREE_TABLE
            | ROLE_WINDOW
            | ROLE_APPLICATION
            | ROLE_DOCUMENT_FRAME
            | ROLE_PAGE
            | ROLE_SECTION
            | ROLE_FORM
            | ROLE_DOCUMENT_WEB
            | ROLE_GROUPING
            | ROLE_ARTICLE
            | ROLE_LANDMARK
    )
}

async fn get_connection_pid(conn: &Connection, bus: &str) -> Result<u32> {
    let msg = timeout(
        CALL_TIMEOUT,
        conn.call_method(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            Some("org.freedesktop.DBus"),
            "GetConnectionUnixProcessID",
            &(bus,),
        ),
    )
    .await
    .map_err(|_| SkydiveError::Timeout("GetConnectionUnixProcessID".into()))?
    .map_err(|e| SkydiveError::Io(e.to_string()))?;
    msg.body()
        .deserialize()
        .map_err(|e| SkydiveError::Io(e.to_string()))
}

async fn get_children(conn: &Connection, bus: &str, path: &str) -> Result<Vec<(String, String)>> {
    let msg = timeout(
        CALL_TIMEOUT,
        conn.call_method(
            Some(bus),
            path,
            Some("org.a11y.atspi.Accessible"),
            "GetChildren",
            &(),
        ),
    )
    .await
    .map_err(|_| SkydiveError::Timeout("GetChildren".into()))?
    .map_err(|e| SkydiveError::Io(e.to_string()))?;
    let children: Vec<(String, OwnedObjectPath)> = msg
        .body()
        .deserialize()
        .map_err(|e| SkydiveError::Io(e.to_string()))?;
    Ok(children
        .into_iter()
        .map(|(b, p)| (b, p.to_string()))
        .collect())
}

async fn get_name(conn: &Connection, bus: &str, path: &str) -> Result<String> {
    let msg = timeout(
        CALL_TIMEOUT,
        conn.call_method(
            Some(bus),
            path,
            Some("org.freedesktop.DBus.Properties"),
            "Get",
            &("org.a11y.atspi.Accessible", "Name"),
        ),
    )
    .await
    .map_err(|_| SkydiveError::Timeout("Name".into()))?
    .map_err(|e| SkydiveError::Io(e.to_string()))?;
    let val: OwnedValue = msg
        .body()
        .deserialize()
        .map_err(|e| SkydiveError::Io(e.to_string()))?;
    if let Ok(s) = val.downcast_ref::<zbus::zvariant::Str<'_>>() {
        return Ok(s.to_string());
    }
    String::try_from(val).map_err(|e| SkydiveError::Io(e.to_string()))
}

async fn get_role(conn: &Connection, bus: &str, path: &str) -> Result<u32> {
    let msg = timeout(
        CALL_TIMEOUT,
        conn.call_method(
            Some(bus),
            path,
            Some("org.a11y.atspi.Accessible"),
            "GetRole",
            &(),
        ),
    )
    .await
    .map_err(|_| SkydiveError::Timeout("GetRole".into()))?
    .map_err(|e| SkydiveError::Io(e.to_string()))?;
    msg.body()
        .deserialize()
        .map_err(|e| SkydiveError::Io(e.to_string()))
}

async fn get_state_bits(conn: &Connection, bus: &str, path: &str) -> Result<u32> {
    let msg = timeout(
        CALL_TIMEOUT,
        conn.call_method(
            Some(bus),
            path,
            Some("org.a11y.atspi.Accessible"),
            "GetState",
            &(),
        ),
    )
    .await
    .map_err(|_| SkydiveError::Timeout("GetState".into()))?
    .map_err(|e| SkydiveError::Io(e.to_string()))?;
    let states: Vec<u32> = msg
        .body()
        .deserialize()
        .map_err(|e| SkydiveError::Io(e.to_string()))?;
    Ok(states.first().copied().unwrap_or(0))
}

async fn get_extents(conn: &Connection, bus: &str, path: &str) -> Result<Rect> {
    let msg = timeout(
        CALL_TIMEOUT,
        conn.call_method(
            Some(bus),
            path,
            Some("org.a11y.atspi.Component"),
            "GetExtents",
            &(0u32,),
        ),
    )
    .await
    .map_err(|_| SkydiveError::Timeout("GetExtents".into()))?
    .map_err(|e| SkydiveError::Io(e.to_string()))?;
    let RawExtents(x, y, w, h) = msg
        .body()
        .deserialize()
        .map_err(|e| SkydiveError::Io(e.to_string()))?;
    if w <= 0 || h <= 0 || x < -10000 || y < -10000 {
        return Ok(Rect::default());
    }
    Ok(Rect {
        x,
        y,
        width: w as u32,
        height: h as u32,
    })
}

async fn get_actions(conn: &Connection, bus: &str, path: &str) -> Result<Vec<String>> {
    let msg = timeout(
        CALL_TIMEOUT,
        conn.call_method(
            Some(bus),
            path,
            Some("org.a11y.atspi.Action"),
            "GetActions",
            &(),
        ),
    )
    .await
    .map_err(|_| SkydiveError::Timeout("GetActions".into()))?
    .map_err(|e| SkydiveError::Io(e.to_string()))?;
    let list: Vec<(String, String, String)> = msg
        .body()
        .deserialize()
        .map_err(|e| SkydiveError::Io(e.to_string()))?;
    Ok(list.into_iter().map(|(name, _, _)| name).collect())
}

async fn get_text_value(conn: &Connection, bus: &str, path: &str) -> Option<String> {
    let msg = timeout(
        CALL_TIMEOUT,
        conn.call_method(
            Some(bus),
            path,
            Some("org.freedesktop.DBus.Properties"),
            "Get",
            &("org.a11y.atspi.Text", "CharacterCount"),
        ),
    )
    .await
    .ok()?
    .ok()?;
    let val: OwnedValue = msg.body().deserialize().ok()?;
    let count: i32 = i32::try_from(val).ok()?;
    if count <= 0 {
        return Some(String::new());
    }
    let end = count.min(200);
    let tmsg = timeout(
        CALL_TIMEOUT,
        conn.call_method(
            Some(bus),
            path,
            Some("org.a11y.atspi.Text"),
            "GetText",
            &(0i32, end),
        ),
    )
    .await
    .ok()?
    .ok()?;
    tmsg.body().deserialize().ok()
}

fn map_atspi_role_with_state(role: u32, state_bits: u32) -> UiRole {
    match role {
        ROLE_CHECK_BOX | ROLE_CHECK_MENU_ITEM => UiRole::CheckBox,
        ROLE_COMBO_BOX => UiRole::ComboBox,
        ROLE_DIALOG | ROLE_FRAME | ROLE_WINDOW => UiRole::Window,
        ROLE_ENTRY => UiRole::TextField,
        ROLE_TEXT => {
            if (state_bits & STATE_EDITABLE_BIT) != 0 {
                UiRole::TextField
            } else {
                UiRole::Other("static_text".to_string())
            }
        }
        ROLE_LIST_ITEM | ROLE_TABLE_CELL | ROLE_TREE_ITEM => UiRole::ListItem,
        ROLE_MENU | ROLE_MENU_BAR | ROLE_MENU_ITEM | ROLE_RADIO_MENU_ITEM => UiRole::MenuItem,
        ROLE_PAGE_TAB => UiRole::Tab,
        ROLE_PANEL => UiRole::Panel,
        ROLE_PASSWORD_TEXT => UiRole::PasswordField,
        ROLE_PUSH_BUTTON | ROLE_TOGGLE_BUTTON => UiRole::Button,
        ROLE_RADIO_BUTTON => UiRole::RadioButton,
        ROLE_SLIDER | ROLE_SPIN_BUTTON => UiRole::Slider,
        ROLE_LINK => UiRole::Link,
        _ => UiRole::Other(format!("role_{role}")),
    }
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}
