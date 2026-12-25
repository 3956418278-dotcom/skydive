use crate::clipboard::X11ClipboardGuard;
use crate::x11_conn::X11Context;
use async_trait::async_trait;
use evdev::uinput::{VirtualDevice, VirtualDeviceBuilder};
use evdev::{AttributeSet, EventType, InputEvent, Key, RelativeAxisType};
use skydive_core::{InputDriver, MouseButton, Point, Result, SkydiveError, TypeInputMode};
use std::collections::HashSet;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::protocol::xinput::{
    self, ChangeMode, DeviceType, HierarchyChange, HierarchyChangeData,
    HierarchyChangeDataAddMaster, HierarchyChangeDataAttachSlave, HierarchyChangeDataDetachSlave,
    HierarchyChangeDataRemoveMaster,
};
use x11rb::protocol::xproto::{ConnectionExt as XProtoExt, InputFocus};
use x11rb::protocol::xtest::ConnectionExt as XTestExt;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

const CORE_POINTER_ID: u16 = 2;
const CORE_KEYBOARD_ID: u16 = 3;

fn fp1616(v: i32) -> i32 {
    v << 16
}

fn fp1616_to_i32(v: i32) -> i32 {
    v >> 16
}

/// Remove ONLY leftover `skydive` MPX master devices & detach `skydive-v*` slaves.
/// Never touches Virtual core devices or any unrelated virtual devices (like `local-agent-*`).
pub fn cleanup_skydive_mpx(ctx: &X11Context) -> Result<usize> {
    let _ = xinput::xi_query_version(&*ctx.conn, 2, 2)
        .map_err(|e| SkydiveError::Io(e.to_string()))?
        .reply();
    let devices = xinput::xi_query_device(&*ctx.conn, xinput::Device::ALL)
        .map_err(|e| SkydiveError::Io(e.to_string()))?
        .reply()
        .map_err(|e| SkydiveError::Io(e.to_string()))?;

    let mut detach_changes = Vec::new();
    let mut remove_changes = Vec::new();
    for info in &devices.infos {
        if info.deviceid == CORE_POINTER_ID || info.deviceid == CORE_KEYBOARD_ID {
            continue;
        }
        let name = String::from_utf8_lossy(&info.name);
        let lower = name.to_ascii_lowercase();
        let is_slave = matches!(
            info.type_,
            DeviceType::SLAVE_POINTER | DeviceType::SLAVE_KEYBOARD
        );
        if is_slave && (lower == "skydive-vpointer" || lower == "skydive-vkeyboard") && info.attachment != 0 {
            detach_changes.push(HierarchyChange {
                len: 2,
                data: HierarchyChangeData::DetachSlave(HierarchyChangeDataDetachSlave {
                    deviceid: info.deviceid,
                }),
            });
            continue;
        }
        let is_master = matches!(
            info.type_,
            DeviceType::MASTER_POINTER | DeviceType::MASTER_KEYBOARD
        );
        // Only remove master devices created by Skydive ("skydive pointer" / "skydive keyboard").
        if is_master && lower.starts_with("skydive") && info.type_ == DeviceType::MASTER_POINTER {
            remove_changes.push(HierarchyChange {
                len: 3,
                data: HierarchyChangeData::RemoveMaster(HierarchyChangeDataRemoveMaster {
                    deviceid: info.deviceid,
                    return_mode: ChangeMode::FLOAT,
                    return_pointer: CORE_POINTER_ID,
                    return_keyboard: CORE_KEYBOARD_ID,
                }),
            });
        }
    }

    if !detach_changes.is_empty() {
        let _ = xinput::xi_change_hierarchy(&*ctx.conn, &detach_changes)
            .ok()
            .and_then(|c| c.check().ok());
    }

    let removed = remove_changes.len();
    if !remove_changes.is_empty() {
        xinput::xi_change_hierarchy(&*ctx.conn, &remove_changes)
            .map_err(|e| SkydiveError::Io(e.to_string()))?
            .check()
            .map_err(|e| SkydiveError::Io(format!("cleanup RemoveMaster failed: {e}")))?;
    }
    let _ = ctx.conn.sync();
    Ok(removed)
}

#[derive(Debug, Default)]
struct MpxLeaseState {
    master_ptr_id: Option<u16>,
    master_kbd_id: Option<u16>,
    saved_active_window: Option<u32>,
    saved_focus_window: Option<u32>,
    target_focused_window: Option<u32>,
    in_session: bool,
}

/// Ephemeral MPX Master Pointer + Keyboard + persistent /dev/uinput floating virtual slaves on `:0`.
/// While idle, virtual slaves stay `[floating slave]` and ZERO second master cursor exists on screen.
pub struct MpxInputDriver {
    ctx: Arc<X11Context>,
    clipboard: Arc<X11ClipboardGuard>,
    slave_ptr_id: u16,
    slave_kbd_id: u16,
    lease: Mutex<MpxLeaseState>,
    vpointer: Mutex<VirtualDevice>,
    vkeyboard: Mutex<VirtualDevice>,
    held_pointer_buttons: Mutex<HashSet<u16>>,
    held_keys: Mutex<HashSet<u16>>,
}

impl MpxInputDriver {
    pub fn create(ctx: Arc<X11Context>, clipboard: Arc<X11ClipboardGuard>) -> Result<Arc<Self>> {
        let _ = cleanup_skydive_mpx(&ctx);

        let _ = xinput::xi_query_version(&*ctx.conn, 2, 2)
            .map_err(|e| SkydiveError::Io(e.to_string()))?
            .reply()
            .map_err(|e| SkydiveError::BackendUnavailable(format!("XI2 unavailable: {e}")))?;

        // Create /dev/uinput virtual pointer and keyboard once.
        let vpointer = build_virtual_pointer()?;
        let vkeyboard = build_virtual_keyboard()?;

        // Wait boundedly for Xorg/libinput hotplug to register slave devices, then immediately FLOAT them
        // so ZERO extra master cursor or keyboard focus interference exists while idle!
        let (slave_ptr_id, slave_kbd_id) =
            wait_for_uinput_slaves(&ctx, Duration::from_secs(3))?;

        let detach_changes = [
            HierarchyChange {
                len: 2,
                data: HierarchyChangeData::DetachSlave(HierarchyChangeDataDetachSlave {
                    deviceid: slave_ptr_id,
                }),
            },
            HierarchyChange {
                len: 2,
                data: HierarchyChangeData::DetachSlave(HierarchyChangeDataDetachSlave {
                    deviceid: slave_kbd_id,
                }),
            },
        ];
        xinput::xi_change_hierarchy(&*ctx.conn, &detach_changes)
            .map_err(|e| SkydiveError::Io(e.to_string()))?
            .check()
            .map_err(|e| {
                SkydiveError::BackendUnavailable(format!("MPX initial DetachSlave failed: {e}"))
            })?;
        let _ = ctx.conn.sync();

        Ok(Arc::new(Self {
            ctx,
            clipboard,
            slave_ptr_id,
            slave_kbd_id,
            lease: Mutex::new(MpxLeaseState::default()),
            vpointer: Mutex::new(vpointer),
            vkeyboard: Mutex::new(vkeyboard),
            held_pointer_buttons: Mutex::new(HashSet::new()),
            held_keys: Mutex::new(HashSet::new()),
        }))
    }

    pub fn master_pointer_id(&self) -> Option<u16> {
        self.lease.lock().unwrap().master_ptr_id
    }

    pub fn core_pointer_pos(&self) -> Result<Point> {
        query_xi_pointer(&self.ctx, CORE_POINTER_ID)
    }

    pub fn skydive_pointer_pos(&self) -> Result<Point> {
        let mp = self
            .lease
            .lock()
            .unwrap()
            .master_ptr_id
            .ok_or_else(|| SkydiveError::BackendUnavailable("skydive MPX not currently active".into()))?;
        query_xi_pointer(&self.ctx, mp)
    }

    /// Activate ephemeral MPX master devices synchronously; returns `((mp, mk), newly_created)`.
    fn ensure_mpx_active_inner(&self) -> Result<((u16, u16), bool)> {
        let mut lease = self
            .lease
            .lock()
            .map_err(|_| SkydiveError::Io("mpx lease lock poisoned".into()))?;
        if let (Some(mp), Some(mk)) = (lease.master_ptr_id, lease.master_kbd_id) {
            return Ok(((mp, mk), false));
        }

        if !lease.in_session {
            lease.saved_active_window = self.ctx.active_window_id();
            lease.saved_focus_window = self.ctx.current_core_focus();
        }

        let name = b"skydive".to_vec();
        let add_len = 2 + ((name.len() as u16 + 3) / 4);
        let add = HierarchyChange {
            len: add_len,
            data: HierarchyChangeData::AddMaster(HierarchyChangeDataAddMaster {
                send_core: true,
                enable: true,
                name,
            }),
        };
        xinput::xi_change_hierarchy(&*self.ctx.conn, &[add])
            .map_err(|e| SkydiveError::Io(e.to_string()))?
            .check()
            .map_err(|e| SkydiveError::BackendUnavailable(format!("MPX AddMaster failed: {e}")))?;

        let (mp, mk) = find_skydive_masters(&self.ctx)?;
        let attach_changes = [
            HierarchyChange {
                len: 2,
                data: HierarchyChangeData::AttachSlave(HierarchyChangeDataAttachSlave {
                    deviceid: self.slave_ptr_id,
                    master: mp,
                }),
            },
            HierarchyChange {
                len: 2,
                data: HierarchyChangeData::AttachSlave(HierarchyChangeDataAttachSlave {
                    deviceid: self.slave_kbd_id,
                    master: mk,
                }),
            },
        ];
        xinput::xi_change_hierarchy(&*self.ctx.conn, &attach_changes)
            .map_err(|e| SkydiveError::Io(e.to_string()))?
            .check()
            .map_err(|e| {
                SkydiveError::BackendUnavailable(format!("MPX AttachSlave failed: {e}"))
            })?;
        let _ = self.ctx.conn.sync();

        let focus_win = lease
            .target_focused_window
            .or_else(|| self.ctx.active_window_id());
        if let Some(w) = focus_win {
            let _ = xinput::xi_set_focus(&*self.ctx.conn, w, x11rb::CURRENT_TIME, mk);
            let _ = self.ctx.conn.flush();
        }

        lease.master_ptr_id = Some(mp);
        lease.master_kbd_id = Some(mk);
        Ok(((mp, mk), true))
    }

    async fn ensure_mpx_active(&self) -> Result<(u16, u16)> {
        let ((mp, mk), created) = self.ensure_mpx_active_inner()?;
        if created {
            // Allow Xorg/libinput a brief settle without blocking a Tokio worker thread.
            tokio::time::sleep(Duration::from_millis(35)).await;
        }
        Ok((mp, mk))
    }

    fn deactivate_mpx_sync(&self) {
        self.release_all_sync();

        let (mp_opt, saved_active, saved_focus, target_focus) = {
            let mut lease = match self.lease.lock() {
                Ok(l) => l,
                Err(_) => return,
            };
            let mp = lease.master_ptr_id.take();
            lease.master_kbd_id = None;
            lease.in_session = false;
            let sa = lease.saved_active_window.take();
            let sf = lease.saved_focus_window.take();
            let tf = lease.target_focused_window.take();
            (mp, sa, sf, tf)
        };

        let Some(mp) = mp_opt else {
            return;
        };

        let detach_changes = [
            HierarchyChange {
                len: 2,
                data: HierarchyChangeData::DetachSlave(HierarchyChangeDataDetachSlave {
                    deviceid: self.slave_ptr_id,
                }),
            },
            HierarchyChange {
                len: 2,
                data: HierarchyChangeData::DetachSlave(HierarchyChangeDataDetachSlave {
                    deviceid: self.slave_kbd_id,
                }),
            },
        ];
        let _ = xinput::xi_change_hierarchy(&*self.ctx.conn, &detach_changes)
            .ok()
            .and_then(|c| c.check().ok());

        let remove = HierarchyChange {
            len: 3,
            data: HierarchyChangeData::RemoveMaster(HierarchyChangeDataRemoveMaster {
                deviceid: mp,
                return_mode: ChangeMode::FLOAT,
                return_pointer: CORE_POINTER_ID,
                return_keyboard: CORE_KEYBOARD_ID,
            }),
        };
        let _ = xinput::xi_change_hierarchy(&*self.ctx.conn, &[remove])
            .ok()
            .and_then(|c| c.check().ok());
        let _ = self.ctx.conn.sync();

        // Give KWin a brief slice to settle hierarchy change, then reconcile active/focus window.
        // If this session explicitly focused a target window, preserve THAT window rather than
        // reverting to `saved_active` from before the batch.
        std::thread::sleep(Duration::from_millis(15));
        if let Some(target_win) = target_focus {
            if self.ctx.active_window_id() != Some(target_win) {
                let _ = self.ctx.focus_window(target_win as u64);
            } else {
                let ts = self.ctx.fetch_server_timestamp();
                let _ = self
                    .ctx
                    .conn
                    .set_input_focus(InputFocus::POINTER_ROOT, target_win, ts);
                let _ = self.ctx.conn.flush();
            }
        } else if let Some(cur) = self.ctx.active_window_id() {
            let ts = self.ctx.fetch_server_timestamp();
            let _ = self
                .ctx
                .conn
                .set_input_focus(InputFocus::POINTER_ROOT, cur, ts);
            let _ = self.ctx.conn.flush();
        } else if let Ok(windows) = self.ctx.list_windows() {
            let is_viewable_normal = |wid: u32| -> bool {
                windows
                    .iter()
                    .any(|w| w.id == wid as u64 && !w.minimized)
            };
            let target = saved_active
                .filter(|&w| is_viewable_normal(w))
                .or_else(|| saved_focus.filter(|&w| is_viewable_normal(w)))
                .or_else(|| {
                    windows
                        .iter()
                        .find(|w| !w.minimized && w.app_class != "plasmashell")
                        .map(|w| w.id as u32)
                })
                .or_else(|| windows.iter().find(|w| !w.minimized).map(|w| w.id as u32));
            if let Some(win) = target {
                let _ = self.ctx.focus_window(win as u64);
            }
        }
    }

    async fn warp_skydive_pointer(&self, pt: Point) -> Result<()> {
        let (mp, _) = self.ensure_mpx_active().await?;
        let geom = self.ctx.screen_geometry();
        let x = pt.x.clamp(0, geom.width.saturating_sub(1) as i32);
        let y = pt.y.clamp(0, geom.height.saturating_sub(1) as i32);
        xinput::xi_warp_pointer(
            &*self.ctx.conn,
            0u32,
            self.ctx.root,
            0,
            0,
            0,
            0,
            fp1616(x),
            fp1616(y),
            mp,
        )
        .map_err(|e| SkydiveError::Io(e.to_string()))?;
        self.ctx
            .conn
            .flush()
            .map_err(|e| SkydiveError::Io(e.to_string()))?;
        Ok(())
    }

    fn emit_pointer_button(&self, btn: Key, down: bool) -> Result<()> {
        {
            let mut held = self.held_pointer_buttons.lock().unwrap();
            if down {
                held.insert(btn.code());
            } else {
                held.remove(&btn.code());
            }
        }
        let mut dev = self
            .vpointer
            .lock()
            .map_err(|_| SkydiveError::Io("vpointer lock poisoned".into()))?;
        dev.emit(&[InputEvent::new(EventType::KEY, btn.code(), if down { 1 } else { 0 })])
            .map_err(|e| SkydiveError::Io(format!("uinput pointer emit failed: {e}")))
    }

    fn emit_pointer_rel(&self, axis: RelativeAxisType, value: i32) -> Result<()> {
        let mut dev = self
            .vpointer
            .lock()
            .map_err(|_| SkydiveError::Io("vpointer lock poisoned".into()))?;
        dev.emit(&[InputEvent::new(EventType::RELATIVE, axis.0, value)])
            .map_err(|e| SkydiveError::Io(format!("uinput rel emit failed: {e}")))
    }

    fn emit_key(&self, key: Key, down: bool) -> Result<()> {
        {
            let mut held = self.held_keys.lock().unwrap();
            if down {
                held.insert(key.code());
            } else {
                held.remove(&key.code());
            }
        }
        let mut dev = self
            .vkeyboard
            .lock()
            .map_err(|_| SkydiveError::Io("vkeyboard lock poisoned".into()))?;
        dev.emit(&[InputEvent::new(EventType::KEY, key.code(), if down { 1 } else { 0 })])
            .map_err(|e| SkydiveError::Io(format!("uinput key emit failed: {e}")))
    }

    async fn tap_key_with_mods(&self, mods: &[Key], key: Key) -> Result<()> {
        for &m in mods {
            self.emit_key(m, true)?;
        }
        if !mods.is_empty() {
            tokio::time::sleep(Duration::from_millis(8)).await;
        }
        self.emit_key(key, true)?;
        tokio::time::sleep(Duration::from_millis(8)).await;
        self.emit_key(key, false)?;
        if !mods.is_empty() {
            tokio::time::sleep(Duration::from_millis(6)).await;
        }
        for &m in mods.iter().rev() {
            self.emit_key(m, false)?;
        }
        tokio::time::sleep(Duration::from_millis(4)).await;
        Ok(())
    }

    fn release_all_sync(&self) {
        let btns: Vec<u16> = self.held_pointer_buttons.lock().unwrap().drain().collect();
        if let Ok(mut dev) = self.vpointer.lock() {
            for code in btns {
                let _ = dev.emit(&[InputEvent::new(EventType::KEY, code, 0)]);
            }
        }
        let keys: Vec<u16> = self.held_keys.lock().unwrap().drain().collect();
        if let Ok(mut dev) = self.vkeyboard.lock() {
            for code in keys {
                let _ = dev.emit(&[InputEvent::new(EventType::KEY, code, 0)]);
            }
        }
    }
}

impl Drop for MpxInputDriver {
    fn drop(&mut self) {
        self.deactivate_mpx_sync();
        let _ = cleanup_skydive_mpx(&self.ctx);
    }
}

#[async_trait]
impl InputDriver for MpxInputDriver {
    async fn begin_session(&self) -> Result<()> {
        let mut lease = self
            .lease
            .lock()
            .map_err(|_| SkydiveError::Io("mpx lease lock poisoned".into()))?;
        lease.in_session = true;
        lease.saved_active_window = self.ctx.active_window_id();
        lease.saved_focus_window = self.ctx.current_core_focus();
        lease.target_focused_window = None;
        Ok(())
    }

    async fn end_session(&self) -> Result<()> {
        tokio::task::block_in_place(|| self.deactivate_mpx_sync());
        Ok(())
    }

    async fn move_to(&self, pt: Point) -> Result<()> {
        self.warp_skydive_pointer(pt).await
    }

    async fn click(&self, pt: Point, button: MouseButton, count: u8) -> Result<()> {
        self.warp_skydive_pointer(pt).await?;
        tokio::time::sleep(Duration::from_millis(8)).await;
        let btn = mouse_btn_to_evdev(button);
        for i in 0..count.max(1) {
            self.emit_pointer_button(btn, true)?;
            tokio::time::sleep(Duration::from_millis(12)).await;
            self.emit_pointer_button(btn, false)?;
            if i + 1 < count {
                tokio::time::sleep(Duration::from_millis(35)).await;
            }
        }
        Ok(())
    }

    async fn drag(
        &self,
        from: Point,
        to: Point,
        duration_ms: u64,
        cancel: &AtomicBool,
    ) -> Result<()> {
        self.warp_skydive_pointer(from).await?;
        tokio::time::sleep(Duration::from_millis(15)).await;
        self.emit_pointer_button(Key::BTN_LEFT, true)?;
        let steps = (duration_ms / 16).clamp(6, 40);
        for s in 1..=steps {
            if cancel.load(Ordering::SeqCst) {
                self.emit_pointer_button(Key::BTN_LEFT, false)?;
                return Err(SkydiveError::EmergencyStopped { completed_steps: 0 });
            }
            let t = s as f32 / steps as f32;
            let x = from.x + ((to.x - from.x) as f32 * t).round() as i32;
            let y = from.y + ((to.y - from.y) as f32 * t).round() as i32;
            self.warp_skydive_pointer(Point { x, y }).await?;
            tokio::time::sleep(Duration::from_millis((duration_ms / steps).max(8))).await;
        }
        self.emit_pointer_button(Key::BTN_LEFT, false)?;
        Ok(())
    }

    async fn draw_polyline(
        &self,
        points: &[Point],
        step_ms: u64,
        cancel: &AtomicBool,
    ) -> Result<()> {
        if points.len() < 2 {
            return Ok(());
        }
        self.warp_skydive_pointer(points[0]).await?;
        tokio::time::sleep(Duration::from_millis(12)).await;
        self.emit_pointer_button(Key::BTN_LEFT, true)?;
        let pause = Duration::from_millis(step_ms.clamp(4, 50));
        for &pt in &points[1..] {
            if cancel.load(Ordering::SeqCst) {
                self.emit_pointer_button(Key::BTN_LEFT, false)?;
                return Err(SkydiveError::EmergencyStopped { completed_steps: 0 });
            }
            self.warp_skydive_pointer(pt).await?;
            tokio::time::sleep(pause).await;
        }
        self.emit_pointer_button(Key::BTN_LEFT, false)?;
        Ok(())
    }

    async fn scroll(&self, pt: Point, dx: i32, dy: i32) -> Result<()> {
        self.warp_skydive_pointer(pt).await?;
        tokio::time::sleep(Duration::from_millis(8)).await;
        if dy != 0 {
            self.emit_pointer_rel(RelativeAxisType::REL_WHEEL, dy)?;
        }
        if dx != 0 {
            self.emit_pointer_rel(RelativeAxisType::REL_HWHEEL, dx)?;
        }
        Ok(())
    }

    async fn type_text(
        &self,
        text: &str,
        target_window_class: Option<&str>,
        mode: TypeInputMode,
        cancel: &AtomicBool,
    ) -> Result<()> {
        if text.is_empty() {
            return Ok(());
        }
        let _ = self.ensure_mpx_active().await?;

        let use_keys = matches!(mode, TypeInputMode::Keys) && is_pure_ascii_typable(text);
        if !use_keys {
            // Default (Auto / Paste): preserve user's clipboard atomically and paste.
            // Bypasses IME (fcitx5 / ibus), works for URLs/ASCII/CJK, and avoids dropped leading chars.
            let paste_combo = if is_terminal_class(target_window_class) {
                "Ctrl+Shift+v"
            } else {
                "Ctrl+v"
            };
            let this = self;
            let paste_res = this
                .clipboard
                .with_preserved_clipboard(text, || async move {
                    this.key_combo(paste_combo).await
                })
                .await;
            if paste_res.is_ok() || !is_pure_ascii_typable(text) {
                return paste_res;
            }
        }

        // Explicit `keys` mode (or clipboard fallback): temporarily deactivate fcitx5 IME while typing.
        let _ime_guard = tokio::task::block_in_place(Fcitx5ImeGuard::pause_if_active);
        tokio::time::sleep(Duration::from_millis(15)).await;
        for ch in text.chars() {
            if cancel.load(Ordering::SeqCst) {
                self.release_all_sync();
                return Err(SkydiveError::EmergencyStopped { completed_steps: 0 });
            }
            if let Some((mods, key)) = ascii_char_to_evdev(ch) {
                self.tap_key_with_mods(&mods, key).await?;
                tokio::time::sleep(Duration::from_millis(6)).await;
            }
        }
        Ok(())
    }

    async fn key_combo(&self, combo: &str) -> Result<()> {
        let _ = self.ensure_mpx_active().await?;
        let (mods, key) = parse_key_combo_evdev(combo)?;
        self.tap_key_with_mods(&mods, key).await
    }

    async fn focus_device_to_window(&self, window_id: u64) -> Result<()> {
        let mk_opt = {
            let mut lease = self
                .lease
                .lock()
                .map_err(|_| SkydiveError::Io("mpx lease lock poisoned".into()))?;
            if lease.in_session {
                lease.target_focused_window = Some(window_id as u32);
            }
            lease.master_kbd_id
        };
        if let Some(mk) = mk_opt {
            let _ = xinput::xi_set_focus(
                &*self.ctx.conn,
                window_id as u32,
                x11rb::CURRENT_TIME,
                mk,
            );
            let _ = self.ctx.conn.flush();
        }
        Ok(())
    }

    async fn release_all(&self) -> Result<()> {
        self.release_all_sync();
        Ok(())
    }

    async fn verify_cursor_isolation(&self) -> Result<bool> {
        let devices = xinput::xi_query_device(&*self.ctx.conn, xinput::Device::ALL)
            .map_err(|e| SkydiveError::Io(e.to_string()))?
            .reply()
            .map_err(|e| SkydiveError::Io(e.to_string()))?;

        let ptr_isolated = devices.infos.iter().any(|d| {
            d.deviceid == self.slave_ptr_id
                && d.attachment != CORE_POINTER_ID
        });
        let kbd_isolated = devices.infos.iter().any(|d| {
            d.deviceid == self.slave_kbd_id
                && d.attachment != CORE_KEYBOARD_ID
        });
        let in_session = self.lease.lock().map(|l| l.in_session).unwrap_or(false);
        let no_stale_master = in_session
            || !devices.infos.iter().any(|d| {
                matches!(
                    d.type_,
                    DeviceType::MASTER_POINTER | DeviceType::MASTER_KEYBOARD
                ) && String::from_utf8_lossy(&d.name)
                    .to_ascii_lowercase()
                    .starts_with("skydive")
            });
        Ok(ptr_isolated && kbd_isolated && no_stale_master)
    }
}

/// Isolated XTest + warp_pointer driver for the Xephyr Sandbox display `:N`.
pub struct XTestInputDriver {
    ctx: Arc<X11Context>,
    clipboard: Arc<X11ClipboardGuard>,
    held_buttons: Mutex<HashSet<u8>>,
    held_keycodes: Mutex<HashSet<u8>>,
}

impl XTestInputDriver {
    pub fn new(ctx: Arc<X11Context>, clipboard: Arc<X11ClipboardGuard>) -> Arc<Self> {
        Arc::new(Self {
            ctx,
            clipboard,
            held_buttons: Mutex::new(HashSet::new()),
            held_keycodes: Mutex::new(HashSet::new()),
        })
    }

    fn warp(&self, pt: Point) -> Result<()> {
        let geom = self.ctx.screen_geometry();
        let x = pt.x.clamp(0, geom.width.saturating_sub(1) as i32) as i16;
        let y = pt.y.clamp(0, geom.height.saturating_sub(1) as i32) as i16;
        self.ctx
            .conn
            .warp_pointer(0u32, self.ctx.root, 0, 0, 0, 0, x, y)
            .map_err(|e| SkydiveError::Io(e.to_string()))?;
        self.ctx
            .conn
            .flush()
            .map_err(|e| SkydiveError::Io(e.to_string()))?;
        Ok(())
    }

    fn fake_button(&self, btn: u8, down: bool) -> Result<()> {
        {
            let mut h = self.held_buttons.lock().unwrap();
            if down {
                h.insert(btn);
            } else {
                h.remove(&btn);
            }
        }
        let ev_type = if down {
            x11rb::protocol::xproto::BUTTON_PRESS_EVENT
        } else {
            x11rb::protocol::xproto::BUTTON_RELEASE_EVENT
        };
        self.ctx
            .conn
            .xtest_fake_input(ev_type, btn, 0, self.ctx.root, 0, 0, 0)
            .map_err(|e| SkydiveError::Io(e.to_string()))?;
        self.ctx
            .conn
            .flush()
            .map_err(|e| SkydiveError::Io(e.to_string()))?;
        Ok(())
    }

    fn fake_keycode(&self, keycode: u8, down: bool) -> Result<()> {
        {
            let mut h = self.held_keycodes.lock().unwrap();
            if down {
                h.insert(keycode);
            } else {
                h.remove(&keycode);
            }
        }
        let ev_type = if down {
            x11rb::protocol::xproto::KEY_PRESS_EVENT
        } else {
            x11rb::protocol::xproto::KEY_RELEASE_EVENT
        };
        self.ctx
            .conn
            .xtest_fake_input(ev_type, keycode, 0, self.ctx.root, 0, 0, 0)
            .map_err(|e| SkydiveError::Io(e.to_string()))?;
        Ok(())
    }

    async fn tap_evdev_combo(&self, mods: &[Key], key: Key) -> Result<()> {
        // In X11 with evdev XKB, X11 keycode == Linux evdev code + 8.
        for &m in mods {
            self.fake_keycode((m.code() + 8) as u8, true)?;
        }
        if !mods.is_empty() {
            let _ = self.ctx.conn.flush();
            tokio::time::sleep(Duration::from_millis(8)).await;
        }
        self.fake_keycode((key.code() + 8) as u8, true)?;
        let _ = self.ctx.conn.flush();
        tokio::time::sleep(Duration::from_millis(8)).await;
        self.fake_keycode((key.code() + 8) as u8, false)?;
        if !mods.is_empty() {
            let _ = self.ctx.conn.flush();
            tokio::time::sleep(Duration::from_millis(6)).await;
        }
        for &m in mods.iter().rev() {
            self.fake_keycode((m.code() + 8) as u8, false)?;
        }
        self.ctx
            .conn
            .flush()
            .map_err(|e| SkydiveError::Io(e.to_string()))?;
        Ok(())
    }

    fn release_all_sync(&self) {
        let btns: Vec<u8> = self.held_buttons.lock().unwrap().drain().collect();
        for b in btns {
            let _ = self.ctx.conn.xtest_fake_input(
                x11rb::protocol::xproto::BUTTON_RELEASE_EVENT,
                b,
                0,
                self.ctx.root,
                0,
                0,
                0,
            );
        }
        let keys: Vec<u8> = self.held_keycodes.lock().unwrap().drain().collect();
        for k in keys {
            let _ = self.ctx.conn.xtest_fake_input(
                x11rb::protocol::xproto::KEY_RELEASE_EVENT,
                k,
                0,
                self.ctx.root,
                0,
                0,
                0,
            );
        }
        let _ = self.ctx.conn.flush();
    }
}

#[async_trait]
impl InputDriver for XTestInputDriver {
    async fn move_to(&self, pt: Point) -> Result<()> {
        self.warp(pt)
    }

    async fn click(&self, pt: Point, button: MouseButton, count: u8) -> Result<()> {
        self.warp(pt)?;
        tokio::time::sleep(Duration::from_millis(8)).await;
        let btn = match button {
            MouseButton::Left => 1,
            MouseButton::Middle => 2,
            MouseButton::Right => 3,
        };
        for i in 0..count.max(1) {
            self.fake_button(btn, true)?;
            tokio::time::sleep(Duration::from_millis(12)).await;
            self.fake_button(btn, false)?;
            if i + 1 < count {
                tokio::time::sleep(Duration::from_millis(35)).await;
            }
        }
        Ok(())
    }

    async fn drag(
        &self,
        from: Point,
        to: Point,
        duration_ms: u64,
        cancel: &AtomicBool,
    ) -> Result<()> {
        self.warp(from)?;
        tokio::time::sleep(Duration::from_millis(15)).await;
        self.fake_button(1, true)?;
        let steps = (duration_ms / 16).clamp(6, 40);
        for s in 1..=steps {
            if cancel.load(Ordering::SeqCst) {
                self.fake_button(1, false)?;
                return Err(SkydiveError::EmergencyStopped { completed_steps: 0 });
            }
            let t = s as f32 / steps as f32;
            let x = from.x + ((to.x - from.x) as f32 * t).round() as i32;
            let y = from.y + ((to.y - from.y) as f32 * t).round() as i32;
            self.warp(Point { x, y })?;
            tokio::time::sleep(Duration::from_millis((duration_ms / steps).max(8))).await;
        }
        self.fake_button(1, false)?;
        Ok(())
    }

    async fn draw_polyline(
        &self,
        points: &[Point],
        step_ms: u64,
        cancel: &AtomicBool,
    ) -> Result<()> {
        if points.len() < 2 {
            return Ok(());
        }
        self.warp(points[0])?;
        tokio::time::sleep(Duration::from_millis(12)).await;
        self.fake_button(1, true)?;
        let pause = Duration::from_millis(step_ms.clamp(4, 50));
        for &pt in &points[1..] {
            if cancel.load(Ordering::SeqCst) {
                self.fake_button(1, false)?;
                return Err(SkydiveError::EmergencyStopped { completed_steps: 0 });
            }
            self.warp(pt)?;
            tokio::time::sleep(pause).await;
        }
        self.fake_button(1, false)?;
        Ok(())
    }

    async fn scroll(&self, pt: Point, dx: i32, dy: i32) -> Result<()> {
        self.warp(pt)?;
        if dy != 0 {
            let btn = if dy > 0 { 4 } else { 5 };
            for _ in 0..dy.unsigned_abs().min(20) {
                self.fake_button(btn, true)?;
                self.fake_button(btn, false)?;
            }
        }
        if dx != 0 {
            let btn = if dx > 0 { 7 } else { 6 };
            for _ in 0..dx.unsigned_abs().min(20) {
                self.fake_button(btn, true)?;
                self.fake_button(btn, false)?;
            }
        }
        Ok(())
    }

    async fn type_text(
        &self,
        text: &str,
        target_window_class: Option<&str>,
        mode: TypeInputMode,
        cancel: &AtomicBool,
    ) -> Result<()> {
        if text.is_empty() {
            return Ok(());
        }
        let use_keys = matches!(mode, TypeInputMode::Keys) && is_pure_ascii_typable(text);
        if !use_keys {
            let paste_combo = if is_terminal_class(target_window_class) {
                "Ctrl+Shift+v"
            } else {
                "Ctrl+v"
            };
            let this = self;
            let paste_res = this
                .clipboard
                .with_preserved_clipboard(text, || async move {
                    this.key_combo(paste_combo).await
                })
                .await;
            if paste_res.is_ok() || !is_pure_ascii_typable(text) {
                return paste_res;
            }
        }
        for ch in text.chars() {
            if cancel.load(Ordering::SeqCst) {
                self.release_all_sync();
                return Err(SkydiveError::EmergencyStopped { completed_steps: 0 });
            }
            if let Some((mods, key)) = ascii_char_to_evdev(ch) {
                self.tap_evdev_combo(&mods, key).await?;
                tokio::time::sleep(Duration::from_millis(6)).await;
            }
        }
        Ok(())
    }

    async fn key_combo(&self, combo: &str) -> Result<()> {
        let (mods, key) = parse_key_combo_evdev(combo)?;
        self.tap_evdev_combo(&mods, key).await
    }

    async fn focus_device_to_window(&self, window_id: u64) -> Result<()> {
        let _ = self.ctx.focus_window(window_id);
        Ok(())
    }

    async fn release_all(&self) -> Result<()> {
        self.release_all_sync();
        Ok(())
    }

    async fn verify_cursor_isolation(&self) -> Result<bool> {
        Ok(true)
    }
}

fn find_skydive_masters(ctx: &X11Context) -> Result<(u16, u16)> {
    let devices = xinput::xi_query_device(&*ctx.conn, xinput::Device::ALL)
        .map_err(|e| SkydiveError::Io(e.to_string()))?
        .reply()
        .map_err(|e| SkydiveError::Io(e.to_string()))?;

    let mut ptr_id = None;
    let mut kbd_id = None;
    for d in &devices.infos {
        let name = String::from_utf8_lossy(&d.name);
        if name.starts_with("skydive") && d.type_ == DeviceType::MASTER_POINTER {
            ptr_id = Some(d.deviceid);
        } else if name.starts_with("skydive") && d.type_ == DeviceType::MASTER_KEYBOARD {
            kbd_id = Some(d.deviceid);
        }
    }
    match (ptr_id, kbd_id) {
        (Some(p), Some(k)) => Ok((p, k)),
        _ => Err(SkydiveError::BackendUnavailable(
            "failed to locate newly created skydive MPX master devices".into(),
        )),
    }
}

fn wait_for_uinput_slaves(ctx: &X11Context, timeout: Duration) -> Result<(u16, u16)> {
    let deadline = Instant::now() + timeout;
    loop {
        let devices = xinput::xi_query_device(&*ctx.conn, xinput::Device::ALL)
            .map_err(|e| SkydiveError::Io(e.to_string()))?
            .reply()
            .map_err(|e| SkydiveError::Io(e.to_string()))?;

        let mut ptr = None;
        let mut kbd = None;
        for d in &devices.infos {
            let name = String::from_utf8_lossy(&d.name);
            if name == "skydive-vpointer" && d.type_ == DeviceType::SLAVE_POINTER {
                ptr = Some(d.deviceid);
            } else if name == "skydive-vkeyboard" && d.type_ == DeviceType::SLAVE_KEYBOARD {
                kbd = Some(d.deviceid);
            }
        }
        if let (Some(p), Some(k)) = (ptr, kbd) {
            return Ok((p, k));
        }
        if Instant::now() >= deadline {
            return Err(SkydiveError::Timeout(
                "timed out waiting for Xorg to register skydive uinput slaves".into(),
            ));
        }
        std::thread::sleep(Duration::from_millis(30));
    }
}

pub fn query_xi_pointer(ctx: &X11Context, device_id: u16) -> Result<Point> {
    let r = xinput::xi_query_pointer(&*ctx.conn, ctx.root, device_id)
        .map_err(|e| SkydiveError::Io(e.to_string()))?
        .reply()
        .map_err(|e| SkydiveError::Io(e.to_string()))?;
    Ok(Point {
        x: fp1616_to_i32(r.root_x),
        y: fp1616_to_i32(r.root_y),
    })
}

fn build_virtual_pointer() -> Result<VirtualDevice> {
    let mut rel = AttributeSet::<RelativeAxisType>::new();
    rel.insert(RelativeAxisType::REL_X);
    rel.insert(RelativeAxisType::REL_Y);
    rel.insert(RelativeAxisType::REL_WHEEL);
    rel.insert(RelativeAxisType::REL_HWHEEL);

    let mut keys = AttributeSet::<Key>::new();
    keys.insert(Key::BTN_LEFT);
    keys.insert(Key::BTN_RIGHT);
    keys.insert(Key::BTN_MIDDLE);

    VirtualDeviceBuilder::new()
        .map_err(|e| SkydiveError::BackendUnavailable(format!("/dev/uinput open failed: {e}")))?
        .name("skydive-vpointer")
        .with_relative_axes(&rel)
        .map_err(|e| SkydiveError::Io(e.to_string()))?
        .with_keys(&keys)
        .map_err(|e| SkydiveError::Io(e.to_string()))?
        .build()
        .map_err(|e| SkydiveError::Io(format!("uinput vpointer build failed: {e}")))
}

fn build_virtual_keyboard() -> Result<VirtualDevice> {
    let mut keys = AttributeSet::<Key>::new();
    for code in 1u16..=248u16 {
        // Never advertise hardware power/sleep/wakeup/suspend keys on virtual keyboard.
        if matches!(code, 116 | 142 | 143 | 205) {
            continue;
        }
        let k = Key::new(code);
        keys.insert(k);
    }
    VirtualDeviceBuilder::new()
        .map_err(|e| SkydiveError::BackendUnavailable(format!("/dev/uinput open failed: {e}")))?
        .name("skydive-vkeyboard")
        .with_keys(&keys)
        .map_err(|e| SkydiveError::Io(e.to_string()))?
        .build()
        .map_err(|e| SkydiveError::Io(format!("uinput vkeyboard build failed: {e}")))
}

fn mouse_btn_to_evdev(btn: MouseButton) -> Key {
    match btn {
        MouseButton::Left => Key::BTN_LEFT,
        MouseButton::Right => Key::BTN_RIGHT,
        MouseButton::Middle => Key::BTN_MIDDLE,
    }
}

fn is_pure_ascii_typable(s: &str) -> bool {
    s.chars()
        .all(|c| c == '\n' || c == '\t' || (c.is_ascii() && !c.is_ascii_control()))
}

/// Temporarily switches fcitx5 out of active CJK composition mode during explicit `keys` typing,
/// then restores the previous active state on Drop. No-op when fcitx5 is absent or already inactive.
struct Fcitx5ImeGuard {
    was_active: bool,
}

impl Fcitx5ImeGuard {
    fn pause_if_active() -> Self {
        let state = Command::new("fcitx5-remote")
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .ok()
            .and_then(|o| {
                if o.status.success() {
                    String::from_utf8_lossy(&o.stdout).trim().parse::<u8>().ok()
                } else {
                    None
                }
            });
        if state == Some(2) {
            let _ = Command::new("fcitx5-remote")
                .arg("-c")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            Self { was_active: true }
        } else {
            Self { was_active: false }
        }
    }
}

impl Drop for Fcitx5ImeGuard {
    fn drop(&mut self) {
        if self.was_active {
            let _ = Command::new("fcitx5-remote")
                .arg("-o")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }
}

fn is_terminal_class(cls: Option<&str>) -> bool {
    let Some(c) = cls else {
        return false;
    };
    let lower = c.to_ascii_lowercase();
    [
        "konsole",
        "alacritty",
        "kitty",
        "gnome-terminal",
        "xterm",
        "wezterm",
        "foot",
        "tilix",
        "xfce4-terminal",
        "ghostty",
        "urxvt",
        "rxvt",
        "terminator",
        "yakuake",
        "guake",
        "sakura",
        "lxterminal",
        "mate-terminal",
        "tabby",
        "hyper",
        "warp",
        "rio",
    ]
    .iter()
    .any(|t| lower.contains(t))
}

fn ascii_char_to_evdev(ch: char) -> Option<(Vec<Key>, Key)> {
    let s = vec![Key::KEY_LEFTSHIFT];
    let n = Vec::new();
    match ch {
        'a' => Some((n, Key::KEY_A)),
        'b' => Some((n, Key::KEY_B)),
        'c' => Some((n, Key::KEY_C)),
        'd' => Some((n, Key::KEY_D)),
        'e' => Some((n, Key::KEY_E)),
        'f' => Some((n, Key::KEY_F)),
        'g' => Some((n, Key::KEY_G)),
        'h' => Some((n, Key::KEY_H)),
        'i' => Some((n, Key::KEY_I)),
        'j' => Some((n, Key::KEY_J)),
        'k' => Some((n, Key::KEY_K)),
        'l' => Some((n, Key::KEY_L)),
        'm' => Some((n, Key::KEY_M)),
        'n' => Some((n, Key::KEY_N)),
        'o' => Some((n, Key::KEY_O)),
        'p' => Some((n, Key::KEY_P)),
        'q' => Some((n, Key::KEY_Q)),
        'r' => Some((n, Key::KEY_R)),
        's' => Some((n, Key::KEY_S)),
        't' => Some((n, Key::KEY_T)),
        'u' => Some((n, Key::KEY_U)),
        'v' => Some((n, Key::KEY_V)),
        'w' => Some((n, Key::KEY_W)),
        'x' => Some((n, Key::KEY_X)),
        'y' => Some((n, Key::KEY_Y)),
        'z' => Some((n, Key::KEY_Z)),
        'A'..='Z' => {
            let (_, k) = ascii_char_to_evdev(ch.to_ascii_lowercase())?;
            Some((s, k))
        }
        '1' => Some((n, Key::KEY_1)),
        '2' => Some((n, Key::KEY_2)),
        '3' => Some((n, Key::KEY_3)),
        '4' => Some((n, Key::KEY_4)),
        '5' => Some((n, Key::KEY_5)),
        '6' => Some((n, Key::KEY_6)),
        '7' => Some((n, Key::KEY_7)),
        '8' => Some((n, Key::KEY_8)),
        '9' => Some((n, Key::KEY_9)),
        '0' => Some((n, Key::KEY_0)),
        '!' => Some((s, Key::KEY_1)),
        '@' => Some((s, Key::KEY_2)),
        '#' => Some((s, Key::KEY_3)),
        '$' => Some((s, Key::KEY_4)),
        '%' => Some((s, Key::KEY_5)),
        '^' => Some((s, Key::KEY_6)),
        '&' => Some((s, Key::KEY_7)),
        '*' => Some((s, Key::KEY_8)),
        '(' => Some((s, Key::KEY_9)),
        ')' => Some((s, Key::KEY_0)),
        '-' => Some((n, Key::KEY_MINUS)),
        '_' => Some((s, Key::KEY_MINUS)),
        '=' => Some((n, Key::KEY_EQUAL)),
        '+' => Some((s, Key::KEY_EQUAL)),
        '[' => Some((n, Key::KEY_LEFTBRACE)),
        '{' => Some((s, Key::KEY_LEFTBRACE)),
        ']' => Some((n, Key::KEY_RIGHTBRACE)),
        '}' => Some((s, Key::KEY_RIGHTBRACE)),
        '\\' => Some((n, Key::KEY_BACKSLASH)),
        '|' => Some((s, Key::KEY_BACKSLASH)),
        ';' => Some((n, Key::KEY_SEMICOLON)),
        ':' => Some((s, Key::KEY_SEMICOLON)),
        '\'' => Some((n, Key::KEY_APOSTROPHE)),
        '"' => Some((s, Key::KEY_APOSTROPHE)),
        ',' => Some((n, Key::KEY_COMMA)),
        '<' => Some((s, Key::KEY_COMMA)),
        '.' => Some((n, Key::KEY_DOT)),
        '>' => Some((s, Key::KEY_DOT)),
        '/' => Some((n, Key::KEY_SLASH)),
        '?' => Some((s, Key::KEY_SLASH)),
        '`' => Some((n, Key::KEY_GRAVE)),
        '~' => Some((s, Key::KEY_GRAVE)),
        ' ' => Some((n, Key::KEY_SPACE)),
        '\n' => Some((n, Key::KEY_ENTER)),
        '\t' => Some((n, Key::KEY_TAB)),
        _ => None,
    }
}

fn parse_modifier_evdev(name: &str) -> Option<Key> {
    match name.to_ascii_lowercase().as_str() {
        "ctrl" | "control" | "control_l" | "ctrl_l" | "lctrl" | "leftctrl" | "primary" => {
            Some(Key::KEY_LEFTCTRL)
        }
        "control_r" | "ctrl_r" | "rctrl" | "rightctrl" => Some(Key::KEY_RIGHTCTRL),
        "shift" | "shift_l" | "lshift" | "leftshift" => Some(Key::KEY_LEFTSHIFT),
        "shift_r" | "rshift" | "rightshift" => Some(Key::KEY_RIGHTSHIFT),
        "alt" | "alt_l" | "lalt" | "leftalt" | "mod1" | "option" => Some(Key::KEY_LEFTALT),
        "alt_r" | "ralt" | "rightalt" | "altgr" | "iso_level3_shift" => Some(Key::KEY_RIGHTALT),
        "super" | "super_l" | "meta" | "meta_l" | "win" | "win_l" | "cmd" | "command" | "mod4" => {
            Some(Key::KEY_LEFTMETA)
        }
        "super_r" | "meta_r" | "win_r" => Some(Key::KEY_RIGHTMETA),
        _ => None,
    }
}

fn parse_key_combo_evdev(combo: &str) -> Result<(Vec<Key>, Key)> {
    let parts: Vec<&str> = combo
        .split('+')
        .map(|p| p.trim())
        .filter(|p| !p.is_empty())
        .collect();
    if parts.is_empty() {
        return Err(SkydiveError::InvalidInput("empty key combo".into()));
    }
    let mut mods = Vec::new();
    for &p in &parts[..parts.len() - 1] {
        let m = parse_modifier_evdev(p).ok_or_else(|| {
            SkydiveError::InvalidInput(format!("unknown modifier '{p}' in '{combo}'"))
        })?;
        if !mods.contains(&m) {
            mods.push(m);
        }
    }
    let last = parts[parts.len() - 1];
    if last.eq_ignore_ascii_case("iso_left_tab") {
        if !mods.contains(&Key::KEY_LEFTSHIFT) {
            mods.push(Key::KEY_LEFTSHIFT);
        }
        return Ok((mods, Key::KEY_TAB));
    }
    let key = named_key_to_evdev(last)
        .or_else(|| parse_modifier_evdev(last))
        .ok_or_else(|| SkydiveError::InvalidInput(format!("unknown key '{last}' in '{combo}'")))?;
    Ok((mods, key))
}

fn named_key_to_evdev(name: &str) -> Option<Key> {
    if name.chars().count() == 1 {
        let ch = name.chars().next()?;
        if let Some((_m, k)) = ascii_char_to_evdev(ch.to_ascii_lowercase()) {
            return Some(k);
        }
    }
    match name.to_ascii_lowercase().as_str() {
        "return" | "enter" | "kp_enter" | "cr" => Some(Key::KEY_ENTER),
        "tab" => Some(Key::KEY_TAB),
        "backspace" | "bs" | "back" => Some(Key::KEY_BACKSPACE),
        "escape" | "esc" => Some(Key::KEY_ESC),
        "space" | "spacebar" => Some(Key::KEY_SPACE),
        "delete" | "del" | "kp_delete" => Some(Key::KEY_DELETE),
        "insert" | "ins" => Some(Key::KEY_INSERT),
        "home" => Some(Key::KEY_HOME),
        "end" => Some(Key::KEY_END),
        "pageup" | "page_up" | "pgup" | "prior" => Some(Key::KEY_PAGEUP),
        "pagedown" | "page_down" | "pgdn" | "next" => Some(Key::KEY_PAGEDOWN),
        "up" | "arrow_up" | "arrowup" => Some(Key::KEY_UP),
        "down" | "arrow_down" | "arrowdown" => Some(Key::KEY_DOWN),
        "left" | "arrow_left" | "arrowleft" => Some(Key::KEY_LEFT),
        "right" | "arrow_right" | "arrowright" => Some(Key::KEY_RIGHT),
        "minus" | "hyphen" => Some(Key::KEY_MINUS),
        "equal" | "equals" | "plus" => Some(Key::KEY_EQUAL),
        "slash" => Some(Key::KEY_SLASH),
        "backslash" => Some(Key::KEY_BACKSLASH),
        "period" | "dot" => Some(Key::KEY_DOT),
        "comma" => Some(Key::KEY_COMMA),
        "semicolon" => Some(Key::KEY_SEMICOLON),
        "apostrophe" | "quote" => Some(Key::KEY_APOSTROPHE),
        "grave" | "backtick" => Some(Key::KEY_GRAVE),
        "bracketleft" | "leftbracket" => Some(Key::KEY_LEFTBRACE),
        "bracketright" | "rightbracket" => Some(Key::KEY_RIGHTBRACE),
        "print" | "printscreen" | "sysrq" => Some(Key::KEY_SYSRQ),
        "menu" => Some(Key::KEY_COMPOSE),
        "f1" => Some(Key::KEY_F1),
        "f2" => Some(Key::KEY_F2),
        "f3" => Some(Key::KEY_F3),
        "f4" => Some(Key::KEY_F4),
        "f5" => Some(Key::KEY_F5),
        "f6" => Some(Key::KEY_F6),
        "f7" => Some(Key::KEY_F7),
        "f8" => Some(Key::KEY_F8),
        "f9" => Some(Key::KEY_F9),
        "f10" => Some(Key::KEY_F10),
        "f11" => Some(Key::KEY_F11),
        "f12" => Some(Key::KEY_F12),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_combo_aliases_normalize_consistently() {
        assert_eq!(
            parse_key_combo_evdev("Control_L+v").unwrap(),
            parse_key_combo_evdev("Ctrl+v").unwrap()
        );
        assert_eq!(
            parse_key_combo_evdev("Control_L+t").unwrap(),
            (vec![Key::KEY_LEFTCTRL], Key::KEY_T)
        );
        assert_eq!(
            parse_key_combo_evdev("Ctrl+Shift+V").unwrap(),
            (vec![Key::KEY_LEFTCTRL, Key::KEY_LEFTSHIFT], Key::KEY_V)
        );
        assert_eq!(
            parse_key_combo_evdev("Enter").unwrap(),
            parse_key_combo_evdev("Return").unwrap()
        );
        assert_eq!(
            parse_key_combo_evdev("ISO_Left_Tab").unwrap(),
            (vec![Key::KEY_LEFTSHIFT], Key::KEY_TAB)
        );
        assert_eq!(
            parse_key_combo_evdev("Super_L").unwrap(),
            (vec![], Key::KEY_LEFTMETA)
        );
        assert_eq!(
            parse_key_combo_evdev("Ctrl+minus").unwrap(),
            (vec![Key::KEY_LEFTCTRL], Key::KEY_MINUS)
        );
    }
}
