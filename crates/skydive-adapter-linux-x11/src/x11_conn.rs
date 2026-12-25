use skydive_core::{
    Point, Rect, Result, ScreenGeometry, SessionMode, SkydiveError, WindowInfo, WindowStateOp,
};
use std::os::fd::AsRawFd;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    self, Atom, AtomEnum, ClientMessageEvent, ConnectionExt, CreateWindowAux, EventMask, PropMode,
    Window, WindowClass,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

#[derive(Debug, Clone)]
pub struct X11Atoms {
    pub net_client_list: Atom,
    pub net_client_list_stacking: Atom,
    pub net_active_window: Atom,
    pub net_wm_name: Atom,
    pub utf8_string: Atom,
    pub wm_class: Atom,
    pub net_wm_pid: Atom,
    pub net_wm_state: Atom,
    pub net_wm_state_hidden: Atom,
    pub net_wm_state_max_v: Atom,
    pub net_wm_state_max_h: Atom,
    pub net_wm_state_above: Atom,
    pub net_wm_state_skip_taskbar: Atom,
    pub net_wm_state_skip_pager: Atom,
    pub net_wm_window_type: Atom,
    pub net_wm_window_type_dock: Atom,
    pub net_wm_window_type_desktop: Atom,
    pub net_wm_window_type_dialog: Atom,
    pub net_wm_window_type_popup_menu: Atom,
    pub net_wm_window_type_dropdown_menu: Atom,
    pub net_wm_window_type_tooltip: Atom,
    pub net_close_window: Atom,
    pub net_moveresize_window: Atom,
    pub clipboard: Atom,
    pub targets: Atom,
    pub incr: Atom,
    pub text: Atom,
    pub wm_protocols: Atom,
    pub wm_delete_window: Atom,
    pub skydive_ts: Atom,
}

impl X11Atoms {
    pub fn intern_all(conn: &RustConnection) -> Result<Self> {
        // Pipeline all intern_atom requests in a single X11 RTT.
        let c_client_list = conn.intern_atom(false, b"_NET_CLIENT_LIST");
        let c_stacking = conn.intern_atom(false, b"_NET_CLIENT_LIST_STACKING");
        let c_active = conn.intern_atom(false, b"_NET_ACTIVE_WINDOW");
        let c_wm_name = conn.intern_atom(false, b"_NET_WM_NAME");
        let c_utf8 = conn.intern_atom(false, b"UTF8_STRING");
        let c_wm_class = conn.intern_atom(false, b"WM_CLASS");
        let c_wm_pid = conn.intern_atom(false, b"_NET_WM_PID");
        let c_wm_state = conn.intern_atom(false, b"_NET_WM_STATE");
        let c_hidden = conn.intern_atom(false, b"_NET_WM_STATE_HIDDEN");
        let c_max_v = conn.intern_atom(false, b"_NET_WM_STATE_MAXIMIZED_VERT");
        let c_max_h = conn.intern_atom(false, b"_NET_WM_STATE_MAXIMIZED_HORZ");
        let c_above = conn.intern_atom(false, b"_NET_WM_STATE_ABOVE");
        let c_skip_tb = conn.intern_atom(false, b"_NET_WM_STATE_SKIP_TASKBAR");
        let c_skip_pg = conn.intern_atom(false, b"_NET_WM_STATE_SKIP_PAGER");
        let c_wtype = conn.intern_atom(false, b"_NET_WM_WINDOW_TYPE");
        let c_dock = conn.intern_atom(false, b"_NET_WM_WINDOW_TYPE_DOCK");
        let c_desktop = conn.intern_atom(false, b"_NET_WM_WINDOW_TYPE_DESKTOP");
        let c_dialog = conn.intern_atom(false, b"_NET_WM_WINDOW_TYPE_DIALOG");
        let c_popup = conn.intern_atom(false, b"_NET_WM_WINDOW_TYPE_POPUP_MENU");
        let c_dropdown = conn.intern_atom(false, b"_NET_WM_WINDOW_TYPE_DROPDOWN_MENU");
        let c_tooltip = conn.intern_atom(false, b"_NET_WM_WINDOW_TYPE_TOOLTIP");
        let c_close = conn.intern_atom(false, b"_NET_CLOSE_WINDOW");
        let c_moveresize = conn.intern_atom(false, b"_NET_MOVERESIZE_WINDOW");
        let c_clip = conn.intern_atom(false, b"CLIPBOARD");
        let c_targets = conn.intern_atom(false, b"TARGETS");
        let c_incr = conn.intern_atom(false, b"INCR");
        let c_text = conn.intern_atom(false, b"TEXT");
        let c_protocols = conn.intern_atom(false, b"WM_PROTOCOLS");
        let c_del = conn.intern_atom(false, b"WM_DELETE_WINDOW");
        let c_ts = conn.intern_atom(false, b"SKYDIVE_TS");

        let reply = |c: std::result::Result<
            x11rb::cookie::Cookie<'_, RustConnection, xproto::InternAtomReply>,
            x11rb::errors::ConnectionError,
        >|
         -> Result<Atom> {
            c.map_err(|e| SkydiveError::Io(format!("intern_atom failed: {e}")))?
                .reply()
                .map(|r| r.atom)
                .map_err(|e| SkydiveError::Io(format!("intern_atom reply failed: {e}")))
        };

        Ok(Self {
            net_client_list: reply(c_client_list)?,
            net_client_list_stacking: reply(c_stacking)?,
            net_active_window: reply(c_active)?,
            net_wm_name: reply(c_wm_name)?,
            utf8_string: reply(c_utf8)?,
            wm_class: reply(c_wm_class)?,
            net_wm_pid: reply(c_wm_pid)?,
            net_wm_state: reply(c_wm_state)?,
            net_wm_state_hidden: reply(c_hidden)?,
            net_wm_state_max_v: reply(c_max_v)?,
            net_wm_state_max_h: reply(c_max_h)?,
            net_wm_state_above: reply(c_above)?,
            net_wm_state_skip_taskbar: reply(c_skip_tb)?,
            net_wm_state_skip_pager: reply(c_skip_pg)?,
            net_wm_window_type: reply(c_wtype)?,
            net_wm_window_type_dock: reply(c_dock)?,
            net_wm_window_type_desktop: reply(c_desktop)?,
            net_wm_window_type_dialog: reply(c_dialog)?,
            net_wm_window_type_popup_menu: reply(c_popup)?,
            net_wm_window_type_dropdown_menu: reply(c_dropdown)?,
            net_wm_window_type_tooltip: reply(c_tooltip)?,
            net_close_window: reply(c_close)?,
            net_moveresize_window: reply(c_moveresize)?,
            clipboard: reply(c_clip)?,
            targets: reply(c_targets)?,
            incr: reply(c_incr)?,
            text: reply(c_text)?,
            wm_protocols: reply(c_protocols)?,
            wm_delete_window: reply(c_del)?,
            skydive_ts: reply(c_ts)?,
        })
    }
}

struct TimestampHelper {
    conn: RustConnection,
    win: Window,
    atom: Atom,
}

impl Drop for TimestampHelper {
    fn drop(&mut self) {
        let _ = self.conn.destroy_window(self.win);
        let _ = self.conn.flush();
    }
}

pub struct X11Context {
    pub display_name: String,
    pub mode: SessionMode,
    pub conn: Arc<RustConnection>,
    pub screen_num: usize,
    pub root: Window,
    pub atoms: X11Atoms,
    ts_helper: Mutex<Option<TimestampHelper>>,
}

impl X11Context {
    pub fn connect(display_name: Option<&str>, mode: SessionMode) -> Result<Arc<Self>> {
        let (conn, screen_num) = RustConnection::connect(display_name).map_err(|e| {
            SkydiveError::BackendUnavailable(format!(
                "X11 connect({display_name:?}) failed: {e}"
            ))
        })?;
        let root = conn.setup().roots[screen_num].root;
        let atoms = X11Atoms::intern_all(&conn)?;
        let disp = display_name
            .map(|s| s.to_string())
            .or_else(|| std::env::var("DISPLAY").ok())
            .unwrap_or_else(|| ":0".to_string());
        Ok(Arc::new(Self {
            display_name: disp,
            mode,
            conn: Arc::new(conn),
            screen_num,
            root,
            atoms,
            ts_helper: Mutex::new(None),
        }))
    }

    pub fn screen_geometry(&self) -> ScreenGeometry {
        let scr = &self.conn.setup().roots[self.screen_num];
        ScreenGeometry {
            width: scr.width_in_pixels as u32,
            height: scr.height_in_pixels as u32,
            scale_factor: 1.0,
        }
    }

    pub fn active_window_id(&self) -> Option<Window> {
        let reply = self
            .conn
            .get_property(
                false,
                self.root,
                self.atoms.net_active_window,
                AtomEnum::WINDOW,
                0,
                1,
            )
            .ok()?
            .reply()
            .ok()?;
        let res = reply.value32()?.next().filter(|&w| w != 0);
        res
    }

    /// Pipelined window listing: sends all X11 queries for all windows in one batch
    /// instead of 8 serial round-trips per window (~8-15x faster on multi-window desktops).
    pub fn list_windows(&self) -> Result<Vec<WindowInfo>> {
        self.list_windows_internal(false, false)
    }

    fn list_windows_internal(&self, stacking: bool, include_docks: bool) -> Result<Vec<WindowInfo>> {
        let active_cookie = self.conn.get_property(
            false,
            self.root,
            self.atoms.net_active_window,
            AtomEnum::WINDOW,
            0,
            1,
        );
        let prop = if stacking {
            self.atoms.net_client_list_stacking
        } else {
            self.atoms.net_client_list
        };
        let list_cookie = self
            .conn
            .get_property(false, self.root, prop, AtomEnum::WINDOW, 0, 1024)
            .map_err(|e| SkydiveError::Io(e.to_string()))?;

        let active = active_cookie
            .ok()
            .and_then(|c| c.reply().ok())
            .and_then(|r| r.value32()?.next())
            .filter(|&w| w != 0);

        let list_reply = list_cookie
            .reply()
            .map_err(|e| SkydiveError::Io(e.to_string()))?;

        let mut win_ids: Vec<Window> = list_reply
            .value32()
            .map(|it| it.filter(|&w| w != 0).collect())
            .unwrap_or_default();

        // Fallback to _NET_CLIENT_LIST if WM doesn't populate _NET_CLIENT_LIST_STACKING.
        if stacking && win_ids.is_empty() {
            let fallback = self
                .conn
                .get_property(
                    false,
                    self.root,
                    self.atoms.net_client_list,
                    AtomEnum::WINDOW,
                    0,
                    1024,
                )
                .map_err(|e| SkydiveError::Io(e.to_string()))?
                .reply()
                .map_err(|e| SkydiveError::Io(e.to_string()))?;
            win_ids = fallback
                .value32()
                .map(|it| it.filter(|&w| w != 0).collect())
                .unwrap_or_default();
        }

        if win_ids.is_empty() {
            return Ok(Vec::new());
        }

        // Batch ALL requests for ALL windows before waiting for any reply (1 X11 RTT total).
        let mut cookies = Vec::with_capacity(win_ids.len());
        for &win in &win_ids {
            let attrs = self.conn.get_window_attributes(win).ok();
            let wtype = self
                .conn
                .get_property(
                    false,
                    win,
                    self.atoms.net_wm_window_type,
                    AtomEnum::ATOM,
                    0,
                    16,
                )
                .ok();
            let geom = self.conn.get_geometry(win).ok();
            let trans = self.conn.translate_coordinates(win, self.root, 0, 0).ok();
            let net_name = self
                .conn
                .get_property(
                    false,
                    win,
                    self.atoms.net_wm_name,
                    self.atoms.utf8_string,
                    0,
                    256,
                )
                .ok();
            let wm_name = self
                .conn
                .get_property(false, win, AtomEnum::WM_NAME, AtomEnum::STRING, 0, 256)
                .ok();
            let wm_class = self
                .conn
                .get_property(false, win, self.atoms.wm_class, AtomEnum::STRING, 0, 128)
                .ok();
            let pid = self
                .conn
                .get_property(false, win, self.atoms.net_wm_pid, AtomEnum::CARDINAL, 0, 1)
                .ok();
            let state = self
                .conn
                .get_property(false, win, self.atoms.net_wm_state, AtomEnum::ATOM, 0, 32)
                .ok();
            cookies.push((
                win, attrs, wtype, geom, trans, net_name, wm_name, wm_class, pid, state,
            ));
        }
        let _ = self.conn.flush();

        let mut windows = Vec::with_capacity(cookies.len());
        for (win, attrs_c, wtype_c, geom_c, trans_c, net_name_c, wm_name_c, wm_class_c, pid_c, state_c) in
            cookies
        {
            let Some(attrs) = attrs_c.and_then(|c| c.reply().ok()) else {
                continue;
            };
            let wtype = wtype_c.and_then(|c| c.reply().ok());
            let geom = geom_c.and_then(|c| c.reply().ok());
            let trans = trans_c.and_then(|c| c.reply().ok());
            let net_name = net_name_c.and_then(|c| c.reply().ok());
            let wm_name = wm_name_c.and_then(|c| c.reply().ok());
            let wm_class = wm_class_c.and_then(|c| c.reply().ok());
            let pid_r = pid_c.and_then(|c| c.reply().ok());
            let state_r = state_c.and_then(|c| c.reply().ok());

            if attrs.override_redirect {
                continue;
            }
            if let Some(wt) = wtype {
                if let Some(mut atoms) = wt.value32() {
                    if atoms.any(|a| {
                        a == self.atoms.net_wm_window_type_desktop
                            || (!include_docks && a == self.atoms.net_wm_window_type_dock)
                    }) {
                        continue;
                    }
                }
            }

            let (Some(geom), Some(trans)) = (geom, trans) else {
                continue;
            };

            let app_class = wm_class
                .map(|r| {
                    let parts: Vec<&[u8]> = r
                        .value
                        .split(|&b| b == 0)
                        .filter(|p| !p.is_empty())
                        .collect();
                    parts
                        .last()
                        .map(|last| String::from_utf8_lossy(last).into_owned())
                        .unwrap_or_default()
                })
                .unwrap_or_default();

            if app_class.eq_ignore_ascii_case("skydive-overlay") {
                continue;
            }

            let title = net_name
                .filter(|r| !r.value.is_empty())
                .map(|r| String::from_utf8_lossy(&r.value).into_owned())
                .or_else(|| wm_name.map(|r| String::from_utf8_lossy(&r.value).into_owned()))
                .unwrap_or_default();

            let pid = pid_r.and_then(|r| r.value32()?.next());
            let minimized = state_r
                .and_then(|r| {
                    r.value32()
                        .map(|mut it| it.any(|a| a == self.atoms.net_wm_state_hidden))
                })
                .unwrap_or(false)
                || attrs.map_state != xproto::MapState::VIEWABLE;

            windows.push(WindowInfo {
                id: win as u64,
                title,
                app_class,
                pid,
                bounds: Rect {
                    x: trans.dst_x as i32,
                    y: trans.dst_y as i32,
                    width: geom.width as u32,
                    height: geom.height as u32,
                },
                focused: active == Some(win),
                minimized,
                mode: self.mode,
            });
        }

        Ok(windows)
    }

    /// Skyfall-style occlusion check: returns the topmost viewable window (including Dock panels
    /// and unrelated sibling windows of the same multi-window process) covering `pt` above `target_window_id`.
    pub fn window_covering_point(
        &self,
        pt: Point,
        target_window_id: Option<u64>,
    ) -> Result<Option<WindowInfo>> {
        let stacking = self.list_windows_internal(true, true)?;
        // Stacking is bottom-to-top; iterate top-to-bottom.
        for win in stacking.into_iter().rev() {
            if win.minimized || !win.bounds.contains(pt) {
                continue;
            }
            if let Some(tid) = target_window_id {
                if win.id == tid {
                    return Ok(None);
                }
                // Only treat another window above `tid` as non-occluding if it is an explicit
                // transient/dialog/popup belonging to `tid` (not an unrelated Chrome/VSCode window!).
                if self.is_transient_or_popup_of(win.id as Window, tid as Window) {
                    return Ok(None);
                }
                return Ok(Some(win));
            } else {
                if win.focused {
                    return Ok(None);
                }
                return Ok(Some(win));
            }
        }
        Ok(None)
    }

    fn is_transient_or_popup_of(&self, win: Window, target: Window) -> bool {
        if let Ok(c) = self
            .conn
            .get_property(false, win, AtomEnum::WM_TRANSIENT_FOR, AtomEnum::WINDOW, 0, 1)
        {
            if let Ok(r) = c.reply() {
                if r.value32().and_then(|mut it| it.next()) == Some(target) {
                    return true;
                }
            }
        }
        if let Ok(c) = self.conn.get_property(
            false,
            win,
            self.atoms.net_wm_window_type,
            AtomEnum::ATOM,
            0,
            8,
        ) {
            if let Ok(r) = c.reply() {
                if let Some(mut atoms) = r.value32() {
                    if atoms.any(|a| {
                        a == self.atoms.net_wm_window_type_popup_menu
                            || a == self.atoms.net_wm_window_type_dropdown_menu
                            || a == self.atoms.net_wm_window_type_tooltip
                    }) {
                        return true;
                    }
                }
            }
        }
        false
    }

    fn is_minimized(&self, win: Window) -> bool {
        let Ok(c) = self.conn.get_property(
            false,
            win,
            self.atoms.net_wm_state,
            AtomEnum::ATOM,
            0,
            32,
        ) else {
            return false;
        };
        let Ok(r) = c.reply() else {
            return false;
        };
        r.value32()
            .map(|mut it| it.any(|a| a == self.atoms.net_wm_state_hidden))
            .unwrap_or(false)
    }

    /// Fast server timestamp fetch reusing a cached helper connection + 1x1 window
    /// instead of opening a new X11 connection per `focus_window`.
    pub fn fetch_server_timestamp(&self) -> u32 {
        let mut guard = match self.ts_helper.lock() {
            Ok(g) => g,
            Err(_) => return x11rb::CURRENT_TIME,
        };

        if guard.is_none() {
            if let Ok((tconn, snum)) = RustConnection::connect(Some(&self.display_name)) {
                let troot = tconn.setup().roots[snum].root;
                let init_ids = (|| -> Option<(Window, Atom)> {
                    let tw = tconn.generate_id().ok()?;
                    let atom = tconn.intern_atom(false, b"SKYDIVE_TS").ok()?.reply().ok()?.atom;
                    let aux = CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE);
                    tconn
                        .create_window(
                            0,
                            tw,
                            troot,
                            0,
                            0,
                            1,
                            1,
                            0,
                            WindowClass::INPUT_OUTPUT,
                            0,
                            &aux,
                        )
                        .ok()?;
                    let _ = tconn.flush();
                    Some((tw, atom))
                })();
                if let Some((tw, atom)) = init_ids {
                    *guard = Some(TimestampHelper {
                        conn: tconn,
                        win: tw,
                        atom,
                    });
                }
            }
        }

        let Some(helper) = guard.as_ref() else {
            return x11rb::CURRENT_TIME;
        };

        // Drain any stale PropertyNotify events before triggering a fresh one.
        while let Ok(Some(_)) = helper.conn.poll_for_event() {}

        if helper
            .conn
            .change_property8(
                PropMode::REPLACE,
                helper.win,
                helper.atom,
                AtomEnum::STRING,
                b"",
            )
            .is_err()
            || helper.conn.flush().is_err()
        {
            *guard = None;
            return x11rb::CURRENT_TIME;
        }

        let deadline = Instant::now() + Duration::from_millis(80);
        let fd = helper.conn.stream().as_raw_fd();
        while Instant::now() < deadline {
            while let Ok(Some(ev)) = helper.conn.poll_for_event() {
                if let Event::PropertyNotify(pn) = ev {
                    if pn.window == helper.win {
                        return pn.time;
                    }
                }
            }
            let mut pfd = libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            };
            unsafe {
                libc::poll(&mut pfd, 1, 10);
            }
        }
        x11rb::CURRENT_TIME
    }

    pub fn current_core_focus(&self) -> Option<Window> {
        let reply = self.conn.get_input_focus().ok()?.reply().ok()?;
        if reply.focus > 1 {
            Some(reply.focus)
        } else {
            None
        }
    }

    pub fn focus_window(&self, window_id: u64) -> Result<()> {
        let win = window_id as Window;
        let send_mask =
            xproto::EventMask::SUBSTRUCTURE_REDIRECT | xproto::EventMask::SUBSTRUCTURE_NOTIFY;

        if self.is_minimized(win) {
            let unhide = ClientMessageEvent::new(
                32,
                win,
                self.atoms.net_wm_state,
                [0, self.atoms.net_wm_state_hidden, 0, 2, 0],
            );
            let _ = self.conn.send_event(false, self.root, send_mask, unhide);
            let _ = self.conn.map_window(win);
        }

        let _ = self.conn.configure_window(
            win,
            &xproto::ConfigureWindowAux::new().stack_mode(xproto::StackMode::ABOVE),
        );

        let cur_active = self.active_window_id().unwrap_or(0);
        let ts = self.fetch_server_timestamp();
        let event = ClientMessageEvent::new(
            32,
            win,
            self.atoms.net_active_window,
            [2, ts, cur_active, 0, 0],
        );
        self.conn
            .send_event(false, self.root, send_mask, event)
            .map_err(|e| SkydiveError::Io(e.to_string()))?;
        let _ = self
            .conn
            .set_input_focus(xproto::InputFocus::POINTER_ROOT, win, ts);
        self.conn.flush().map_err(|e| SkydiveError::Io(e.to_string()))?;

        let deadline = Instant::now() + Duration::from_millis(240);
        let retry_at = Instant::now() + Duration::from_millis(90);
        let mut retried = false;
        while Instant::now() < deadline {
            if self.active_window_id() == Some(win) {
                std::thread::sleep(Duration::from_millis(16));
                return Ok(());
            }
            if !retried && Instant::now() >= retry_at {
                retried = true;
                let retry_ev = ClientMessageEvent::new(
                    32,
                    win,
                    self.atoms.net_active_window,
                    [
                        2,
                        x11rb::CURRENT_TIME,
                        self.active_window_id().unwrap_or(0),
                        0,
                        0,
                    ],
                );
                let _ = self.conn.send_event(false, self.root, send_mask, retry_ev);
                let _ = self.conn.set_input_focus(
                    xproto::InputFocus::POINTER_ROOT,
                    win,
                    x11rb::CURRENT_TIME,
                );
                let _ = self.conn.flush();
            }
            std::thread::sleep(Duration::from_millis(12));
        }

        let _ = self.conn.set_input_focus(
            xproto::InputFocus::POINTER_ROOT,
            win,
            x11rb::CURRENT_TIME,
        );
        let _ = self.conn.flush();
        std::thread::sleep(Duration::from_millis(16));
        Ok(())
    }

    pub fn move_resize_window(&self, window_id: u64, rect: Rect) -> Result<()> {
        let win = window_id as Window;
        let flags = (0b1111u32 << 8) | (2u32 << 12);
        let event = ClientMessageEvent::new(
            32,
            win,
            self.atoms.net_moveresize_window,
            [
                flags,
                rect.x.max(0) as u32,
                rect.y.max(0) as u32,
                rect.width.max(1),
                rect.height.max(1),
            ],
        );
        self.conn
            .send_event(
                false,
                self.root,
                xproto::EventMask::SUBSTRUCTURE_REDIRECT | xproto::EventMask::SUBSTRUCTURE_NOTIFY,
                event,
            )
            .map_err(|e| SkydiveError::Io(e.to_string()))?;
        self.conn.flush().map_err(|e| SkydiveError::Io(e.to_string()))?;
        Ok(())
    }

    pub fn set_window_state(&self, window_id: u64, state: WindowStateOp) -> Result<()> {
        let win = window_id as Window;
        match state {
            WindowStateOp::Minimize => {
                let ev = ClientMessageEvent::new(
                    32,
                    win,
                    self.atoms.net_wm_state,
                    [1, self.atoms.net_wm_state_hidden, 0, 2, 0],
                );
                self.conn
                    .send_event(
                        false,
                        self.root,
                        xproto::EventMask::SUBSTRUCTURE_REDIRECT
                            | xproto::EventMask::SUBSTRUCTURE_NOTIFY,
                        ev,
                    )
                    .map_err(|e| SkydiveError::Io(e.to_string()))?;
            }
            WindowStateOp::Maximize => {
                let ev = ClientMessageEvent::new(
                    32,
                    win,
                    self.atoms.net_wm_state,
                    [
                        1,
                        self.atoms.net_wm_state_max_v,
                        self.atoms.net_wm_state_max_h,
                        2,
                        0,
                    ],
                );
                self.conn
                    .send_event(
                        false,
                        self.root,
                        xproto::EventMask::SUBSTRUCTURE_REDIRECT
                            | xproto::EventMask::SUBSTRUCTURE_NOTIFY,
                        ev,
                    )
                    .map_err(|e| SkydiveError::Io(e.to_string()))?;
            }
            WindowStateOp::Restore => {
                let ev = ClientMessageEvent::new(
                    32,
                    win,
                    self.atoms.net_wm_state,
                    [
                        0,
                        self.atoms.net_wm_state_max_v,
                        self.atoms.net_wm_state_max_h,
                        2,
                        0,
                    ],
                );
                self.conn
                    .send_event(
                        false,
                        self.root,
                        xproto::EventMask::SUBSTRUCTURE_REDIRECT
                            | xproto::EventMask::SUBSTRUCTURE_NOTIFY,
                        ev,
                    )
                    .map_err(|e| SkydiveError::Io(e.to_string()))?;
                let _ = self.focus_window(window_id);
            }
        }
        self.conn.flush().map_err(|e| SkydiveError::Io(e.to_string()))?;
        Ok(())
    }

    pub fn close_window(&self, window_id: u64) -> Result<()> {
        let win = window_id as Window;
        let ev = ClientMessageEvent::new(
            32,
            win,
            self.atoms.net_close_window,
            [x11rb::CURRENT_TIME, 2, 0, 0, 0],
        );
        self.conn
            .send_event(
                false,
                self.root,
                xproto::EventMask::SUBSTRUCTURE_REDIRECT | xproto::EventMask::SUBSTRUCTURE_NOTIFY,
                ev,
            )
            .map_err(|e| SkydiveError::Io(e.to_string()))?;
        self.conn.flush().map_err(|e| SkydiveError::Io(e.to_string()))?;
        Ok(())
    }

    pub fn set_window_class(&self, win: Window, instance: &str, class: &str) {
        let mut val = Vec::new();
        val.extend_from_slice(instance.as_bytes());
        val.push(0);
        val.extend_from_slice(class.as_bytes());
        val.push(0);
        let _ = self.conn.change_property8(
            PropMode::REPLACE,
            win,
            AtomEnum::WM_CLASS,
            AtomEnum::STRING,
            &val,
        );
    }

    pub fn spawn_app_child(
        &self,
        command: &str,
        args: &[String],
        extra_env: &[(String, String)],
    ) -> Result<std::process::Child> {
        let mut cmd = Command::new(command);
        cmd.args(args)
            .env("DISPLAY", &self.display_name)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        cmd.spawn()
            .map_err(|e| SkydiveError::Io(format!("failed to launch '{command}': {e}")))
    }

    /// Spawn an app and reap its exit status in a lightweight background thread so
    /// short-lived launchers (`xdg-open`, wrapper scripts) never leave `<defunct>` zombies.
    pub fn launch_app(
        &self,
        command: &str,
        args: &[String],
        extra_env: &[(String, String)],
    ) -> Result<Option<u32>> {
        let mut child = self.spawn_app_child(command, args, extra_env)?;
        let pid = child.id();
        let _ = std::thread::Builder::new()
            .name("skydive-reaper".into())
            .spawn(move || {
                let _ = child.wait();
            });
        Ok(Some(pid))
    }
}
