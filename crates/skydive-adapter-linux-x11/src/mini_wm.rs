use crate::x11_conn::X11Atoms;
use skydive_core::{Result, SkydiveError};
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    AtomEnum, ConfigureWindowAux, ConnectionExt, EventMask, PropMode, SetMode, StackMode, Window,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperExt;

/// Minimal native Rust EWMH Window Manager for Xephyr Sandbox displays.
/// Blocks on poll(X11_FD) for 0% idle CPU and handles MapRequest, ConfigureRequest,
/// _NET_CLIENT_LIST, _NET_ACTIVE_WINDOW, _NET_CLOSE_WINDOW, and _NET_MOVERESIZE_WINDOW.
pub struct MiniWm {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl MiniWm {
    pub fn start(display_name: String) -> Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_c = stop.clone();
        let (ready_tx, ready_rx) = mpsc::channel::<Result<()>>();

        let handle = thread::Builder::new()
            .name("skydive-miniwm".into())
            .spawn(move || {
                run_wm_loop(&display_name, stop_c, ready_tx);
            })
            .map_err(|e| SkydiveError::Io(format!("mini_wm thread spawn failed: {e}")))?;

        ready_rx
            .recv_timeout(Duration::from_secs(3))
            .map_err(|_| SkydiveError::Timeout("mini_wm init timeout".into()))??;

        Ok(Self {
            stop,
            handle: Some(handle),
        })
    }
}

impl Drop for MiniWm {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn run_wm_loop(
    display_name: &str,
    stop: Arc<AtomicBool>,
    ready_tx: mpsc::Sender<Result<()>>,
) {
    let init = (|| -> Result<(RustConnection, Window, u16, u16, X11Atoms)> {
        let (conn, screen_num) = RustConnection::connect(Some(display_name))
            .map_err(|e| SkydiveError::BackendUnavailable(format!("mini_wm connect: {e}")))?;
        let scr = &conn.setup().roots[screen_num];
        let root = scr.root;
        let w = scr.width_in_pixels;
        let h = scr.height_in_pixels;
        let atoms = X11Atoms::intern_all(&conn)?;

        conn.change_window_attributes(
            root,
            &x11rb::protocol::xproto::ChangeWindowAttributesAux::new().event_mask(
                EventMask::SUBSTRUCTURE_REDIRECT
                    | EventMask::SUBSTRUCTURE_NOTIFY
                    | EventMask::PROPERTY_CHANGE,
            ),
        )
        .map_err(|e| SkydiveError::Io(e.to_string()))?
        .check()
        .map_err(|e| SkydiveError::BackendUnavailable(format!("mini_wm redirect failed: {e}")))?;

        // Publish supported EWMH hints
        let supported = [
            atoms.net_client_list,
            atoms.net_active_window,
            atoms.net_wm_name,
            atoms.net_wm_state,
            atoms.net_wm_state_hidden,
            atoms.net_wm_state_max_h,
            atoms.net_wm_state_max_v,
            atoms.net_close_window,
            atoms.net_moveresize_window,
        ];
        if let Ok(net_supported) = conn.intern_atom(false, b"_NET_SUPPORTED") {
            if let Ok(r) = net_supported.reply() {
                let _ = conn.change_property32(
                    PropMode::REPLACE,
                    root,
                    r.atom,
                    AtomEnum::ATOM,
                    &supported,
                );
            }
        }
        let _ = conn.flush();
        Ok((conn, root, w, h, atoms))
    })();

    let (conn, root, scr_w, scr_h, atoms) = match init {
        Ok(v) => {
            let _ = ready_tx.send(Ok(()));
            v
        }
        Err(e) => {
            let _ = ready_tx.send(Err(e));
            return;
        }
    };

    let mut managed: Vec<Window> = Vec::new();
    let mut active: Window = 0;
    let fd = conn.stream().as_raw_fd();

    while !stop.load(Ordering::Relaxed) {
        let mut dirty_list = false;
        while let Ok(Some(ev)) = conn.poll_for_event() {
            match ev {
                Event::MapRequest(mr) => {
                    let win = mr.window;
                    let is_override = conn
                        .get_window_attributes(win)
                        .ok()
                        .and_then(|c| c.reply().ok())
                        .map(|a| a.override_redirect)
                        .unwrap_or(false);
                    if is_override {
                        let _ = conn.map_window(win);
                        continue;
                    }
                    // Give newly mapped windows a sensible framed placement if unpositioned.
                    if let Ok(c) = conn.get_geometry(win) {
                        if let Ok(geom) = c.reply() {
                            let target_w = geom.width.max(480).min(scr_w.saturating_sub(40));
                            let target_h = geom.height.max(360).min(scr_h.saturating_sub(40));
                            let offset = ((managed.len() as u16) * 28) % 140;
                            let x = (20 + offset) as i32;
                            let y = (20 + offset) as i32;
                            let _ = conn.configure_window(
                                win,
                                &ConfigureWindowAux::new()
                                    .x(x)
                                    .y(y)
                                    .width(target_w as u32)
                                    .height(target_h as u32),
                            );
                        }
                    }
                    let _ = conn.change_save_set(SetMode::INSERT, win);
                    let _ = conn.map_window(win);
                    let _ = conn.set_input_focus(
                        x11rb::protocol::xproto::InputFocus::POINTER_ROOT,
                        win,
                        x11rb::CURRENT_TIME,
                    );
                    if !managed.contains(&win) {
                        managed.push(win);
                    }
                    active = win;
                    dirty_list = true;
                }
                Event::ConfigureRequest(cr) => {
                    use x11rb::protocol::xproto::ConfigWindow;
                    let mut aux = ConfigureWindowAux::new();
                    if cr.value_mask.contains(ConfigWindow::X) {
                        aux = aux.x(cr.x as i32);
                    }
                    if cr.value_mask.contains(ConfigWindow::Y) {
                        aux = aux.y(cr.y as i32);
                    }
                    if cr.value_mask.contains(ConfigWindow::WIDTH) {
                        aux = aux.width(cr.width as u32);
                    }
                    if cr.value_mask.contains(ConfigWindow::HEIGHT) {
                        aux = aux.height(cr.height as u32);
                    }
                    let _ = conn.configure_window(cr.window, &aux);
                }
                Event::DestroyNotify(dn) => {
                    if let Some(pos) = managed.iter().position(|&w| w == dn.window) {
                        managed.remove(pos);
                        if active == dn.window {
                            active = managed.last().copied().unwrap_or(0);
                            if active != 0 {
                                let _ = conn.set_input_focus(
                                    x11rb::protocol::xproto::InputFocus::POINTER_ROOT,
                                    active,
                                    x11rb::CURRENT_TIME,
                                );
                            }
                        }
                        dirty_list = true;
                    }
                }
                Event::UnmapNotify(un) => {
                    if let Some(pos) = managed.iter().position(|&w| w == un.window) {
                        managed.remove(pos);
                        if active == un.window {
                            active = managed.last().copied().unwrap_or(0);
                        }
                        dirty_list = true;
                    }
                }
                Event::ClientMessage(cm) => {
                    let data = cm.data.as_data32();
                    if cm.type_ == atoms.net_active_window {
                        let win = cm.window;
                        if managed.contains(&win) {
                            let _ = conn.configure_window(
                                win,
                                &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
                            );
                            let _ = conn.set_input_focus(
                                x11rb::protocol::xproto::InputFocus::POINTER_ROOT,
                                win,
                                x11rb::CURRENT_TIME,
                            );
                            active = win;
                            dirty_list = true;
                        }
                    } else if cm.type_ == atoms.net_moveresize_window {
                        let win = cm.window;
                        let _ = conn.configure_window(
                            win,
                            &ConfigureWindowAux::new()
                                .x(data[1] as i32)
                                .y(data[2] as i32)
                                .width(data[3].max(1))
                                .height(data[4].max(1)),
                        );
                    } else if cm.type_ == atoms.net_close_window {
                        let win = cm.window;
                        let del = x11rb::protocol::xproto::ClientMessageEvent::new(
                            32,
                            win,
                            atoms.wm_protocols,
                            [atoms.wm_delete_window, x11rb::CURRENT_TIME, 0, 0, 0],
                        );
                        let _ = conn.send_event(
                            false,
                            win,
                            EventMask::NO_EVENT,
                            del,
                        );
                    } else if cm.type_ == atoms.net_wm_state {
                        let win = cm.window;
                        let action = data[0]; // 0=remove, 1=add
                        let prop1 = data[1];
                        let prop2 = data[2];
                        if prop1 == atoms.net_wm_state_max_v || prop2 == atoms.net_wm_state_max_h {
                            if action == 1 {
                                let _ = conn.configure_window(
                                    win,
                                    &ConfigureWindowAux::new()
                                        .x(0)
                                        .y(0)
                                        .width(scr_w as u32)
                                        .height(scr_h as u32),
                                );
                            }
                        }
                    }
                }
                _ => {}
            }
        }

        if dirty_list {
            let _ = conn.change_property32(
                PropMode::REPLACE,
                root,
                atoms.net_client_list,
                AtomEnum::WINDOW,
                &managed,
            );
            let _ = conn.change_property32(
                PropMode::REPLACE,
                root,
                atoms.net_active_window,
                AtomEnum::WINDOW,
                &[active],
            );
        }
        let _ = conn.flush();

        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        unsafe {
            libc::poll(&mut pfd, 1, 150);
        }
    }
}
