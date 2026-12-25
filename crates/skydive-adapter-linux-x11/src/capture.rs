use crate::x11_conn::X11Context;
use skydive_core::{RawFrame, Rect, Result, SettleOptions, SkydiveError};
use std::os::fd::AsRawFd;
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use x11rb::connection::Connection;
use x11rb::protocol::damage::{self, ReportLevel};
use x11rb::protocol::shm::{self, Seg};
use x11rb::protocol::xproto::{ConnectionExt as XProtoExt, ImageFormat};
use x11rb::protocol::Event;

struct ShmSegment {
    seg: Seg,
    ptr: *mut u8,
    capacity: usize,
    conn: Arc<x11rb::rust_connection::RustConnection>,
}

// Safety: X11 shared memory pointer access is serialized behind Mutex<Option<ShmSegment>>.
unsafe impl Send for ShmSegment {}

impl ShmSegment {
    fn allocate(
        conn: Arc<x11rb::rust_connection::RustConnection>,
        capacity: usize,
    ) -> Result<Self> {
        let shmid = unsafe {
            libc::shmget(
                libc::IPC_PRIVATE,
                capacity,
                libc::IPC_CREAT | 0o600,
            )
        };
        if shmid < 0 {
            return Err(SkydiveError::Io(format!(
                "shmget({capacity}) failed: {}",
                std::io::Error::last_os_error()
            )));
        }

        let raw_ptr = unsafe { libc::shmat(shmid, ptr::null(), 0) };
        if raw_ptr == (-1isize as *mut libc::c_void) {
            unsafe { libc::shmctl(shmid, libc::IPC_RMID, ptr::null_mut()) };
            return Err(SkydiveError::Io(format!(
                "shmat failed: {}",
                std::io::Error::last_os_error()
            )));
        }

        let seg = match conn.generate_id() {
            Ok(s) => s,
            Err(e) => {
                unsafe {
                    libc::shmctl(shmid, libc::IPC_RMID, ptr::null_mut());
                    libc::shmdt(raw_ptr);
                }
                return Err(SkydiveError::Io(e.to_string()));
            }
        };
        let attach_res = match shm::attach(&*conn, seg, shmid as u32, false) {
            Ok(cookie) => cookie.check(),
            Err(e) => {
                unsafe {
                    libc::shmctl(shmid, libc::IPC_RMID, ptr::null_mut());
                    libc::shmdt(raw_ptr);
                }
                return Err(SkydiveError::Io(e.to_string()));
            }
        };

        // Mark IPC_RMID immediately after X server attach so kernel auto-reclaims even on SIGKILL.
        unsafe { libc::shmctl(shmid, libc::IPC_RMID, ptr::null_mut()) };

        if let Err(e) = attach_res {
            unsafe { libc::shmdt(raw_ptr) };
            return Err(SkydiveError::Io(format!("MIT-SHM attach failed: {e}")));
        }

        Ok(Self {
            seg,
            ptr: raw_ptr as *mut u8,
            capacity,
            conn,
        })
    }
}

impl Drop for ShmSegment {
    fn drop(&mut self) {
        let _ = shm::detach(&*self.conn, self.seg);
        let _ = self.conn.flush();
        unsafe {
            libc::shmdt(self.ptr as *const libc::c_void);
        }
    }
}

/// On-demand MIT-SHM screen capture + event-driven X11 DAMAGE settle detector.
pub struct ShmDamageCapture {
    ctx: Arc<X11Context>,
    shm: Mutex<Option<ShmSegment>>,
    shm_supported: bool,
    damage_supported: bool,
}

impl ShmDamageCapture {
    pub fn new(ctx: Arc<X11Context>) -> Self {
        let shm_supported = shm::query_version(&*ctx.conn)
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some();
        let damage_supported = damage::query_version(&*ctx.conn, 1, 1)
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some();
        Self {
            ctx,
            shm: Mutex::new(None),
            shm_supported,
            damage_supported,
        }
    }

    pub fn supports_shm(&self) -> bool {
        self.shm_supported
    }

    pub fn supports_damage(&self) -> bool {
        self.damage_supported
    }

    pub fn capture_frame(&self, region: Option<Rect>) -> Result<RawFrame> {
        let geom = self.ctx.screen_geometry();
        let full = Rect {
            x: 0,
            y: 0,
            width: geom.width,
            height: geom.height,
        };
        let rect = match region {
            Some(r) => {
                let c = r.clamp_to(full);
                if !c.is_non_empty() {
                    return Err(SkydiveError::InvalidInput("empty capture region".into()));
                }
                c
            }
            None => full,
        };

        let needed = (rect.width as usize) * (rect.height as usize) * 4;
        if self.shm_supported {
            if let Ok(frame) = self.capture_via_shm(rect, needed, full) {
                return Ok(frame);
            }
        }
        self.capture_via_get_image(rect)
    }

    fn capture_via_shm(&self, rect: Rect, needed: usize, full: Rect) -> Result<RawFrame> {
        let mut guard = self.shm.lock().map_err(|_| SkydiveError::Io("shm lock poisoned".into()))?;
        let full_capacity = ((full.width as usize) * (full.height as usize) * 4).max(needed);

        let needs_alloc = match guard.as_ref() {
            Some(seg) => seg.capacity < needed,
            None => true,
        };
        if needs_alloc {
            *guard = None;
            let seg = ShmSegment::allocate(self.ctx.conn.clone(), full_capacity)?;
            *guard = Some(seg);
        }

        let seg = guard.as_ref().expect("shm segment initialized");
        let reply = shm::get_image(
            &*self.ctx.conn,
            self.ctx.root,
            rect.x as i16,
            rect.y as i16,
            rect.width as u16,
            rect.height as u16,
            !0u32,
            ImageFormat::Z_PIXMAP.into(),
            seg.seg,
            0,
        )
        .map_err(|e| SkydiveError::Io(format!("shm::get_image send failed: {e}")))?
        .reply()
        .map_err(|e| SkydiveError::Io(format!("shm::get_image reply failed: {e}")))?;

        let byte_len = reply.size as usize;
        if byte_len < needed || byte_len > seg.capacity {
            return Err(SkydiveError::Io(format!(
                "unexpected shm image size {byte_len} (expected >= {needed})"
            )));
        }

        let src = unsafe { std::slice::from_raw_parts(seg.ptr, needed) };
        let rgba = bgra_to_rgba(src);

        Ok(RawFrame {
            width: rect.width,
            height: rect.height,
            rgba,
            captured_at_ms: now_ms(),
            dirty_rects: Vec::new(),
        })
    }

    fn capture_via_get_image(&self, rect: Rect) -> Result<RawFrame> {
        let reply = self
            .ctx
            .conn
            .get_image(
                ImageFormat::Z_PIXMAP,
                self.ctx.root,
                rect.x as i16,
                rect.y as i16,
                rect.width as u16,
                rect.height as u16,
                !0u32,
            )
            .map_err(|e| SkydiveError::Io(e.to_string()))?
            .reply()
            .map_err(|e| SkydiveError::Io(e.to_string()))?;

        let rgba = bgra_to_rgba(&reply.data);
        Ok(RawFrame {
            width: rect.width,
            height: rect.height,
            rgba,
            captured_at_ms: now_ms(),
            dirty_rects: Vec::new(),
        })
    }

    /// Event-driven X11 DAMAGE settle detector:
    /// - Scopes to target window (or active window) to ignore unrelated desktop/panel repaints.
    /// - Optionally clips to `opts.region`.
    /// - Uses `ReportLevel::BOUNDING_BOX` + `HotspotDenoiser` so high-FPS local animations
    ///   (e.g. sidebar Lottie spinners, blinking carets) do not force full timeout waits while
    ///   meaningful page/dialog updates still wait for quiet settlement.
    pub fn wait_settled(
        &self,
        quiet_ms: u64,
        timeout_ms: u64,
        opts: SettleOptions,
        cancel: &AtomicBool,
    ) -> Result<bool> {
        if !self.damage_supported {
            let start = Instant::now();
            let target = Duration::from_millis(quiet_ms.min(timeout_ms));
            while start.elapsed() < target {
                if cancel.load(Ordering::SeqCst) {
                    return Ok(false);
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            return Ok(true);
        }

        // Open a dedicated temporary connection so DAMAGE events don't contend with other X11 replies.
        let (dconn, screen_num) =
            x11rb::rust_connection::RustConnection::connect(Some(&self.ctx.display_name))
                .map_err(|e| SkydiveError::Io(format!("damage conn failed: {e}")))?;
        let root = dconn.setup().roots[screen_num].root;
        let _ = damage::query_version(&dconn, 1, 1)
            .map_err(|e| SkydiveError::Io(e.to_string()))?
            .reply();

        // Pick window-scoped drawable when available (explicit window_id -> active window -> root).
        let screen_geom = self.ctx.screen_geometry();
        let candidate_win = opts
            .window_id
            .map(|w| w as u32)
            .or_else(|| self.ctx.active_window_id());

        let mut target_drawable = root;
        let mut drawable_origin = (0i32, 0i32);
        let mut drawable_size = (screen_geom.width.max(1), screen_geom.height.max(1));

        if let Some(win) = candidate_win {
            if let (Ok(attrs), Ok(geom), Ok(trans)) = (
                dconn.get_window_attributes(win).and_then(|c| Ok(c.reply())),
                dconn.get_geometry(win).and_then(|c| Ok(c.reply())),
                dconn
                    .translate_coordinates(win, root, 0, 0)
                    .and_then(|c| Ok(c.reply())),
            ) {
                if let (Ok(a), Ok(g), Ok(t)) = (attrs, geom, trans) {
                    if a.map_state == x11rb::protocol::xproto::MapState::VIEWABLE
                        && g.width > 0
                        && g.height > 0
                    {
                        target_drawable = win;
                        drawable_origin = (t.dst_x as i32, t.dst_y as i32);
                        drawable_size = (g.width as u32, g.height as u32);
                    }
                }
            }
        }

        let dmg = dconn
            .generate_id()
            .map_err(|e| SkydiveError::Io(e.to_string()))?;
        if damage::create(&dconn, dmg, target_drawable, ReportLevel::BOUNDING_BOX)
            .ok()
            .and_then(|c| c.check().ok())
            .is_none()
        {
            // Target window may have closed concurrently; fall back cleanly to root.
            drawable_origin = (0, 0);
            drawable_size = (screen_geom.width.max(1), screen_geom.height.max(1));
            damage::create(&dconn, dmg, root, ReportLevel::BOUNDING_BOX)
                .map_err(|e| SkydiveError::Io(e.to_string()))?;
        }
        dconn.flush().map_err(|e| SkydiveError::Io(e.to_string()))?;

        // Convert optional screen-space filter region into drawable-local coordinates.
        let local_bounds = Rect {
            x: 0,
            y: 0,
            width: drawable_size.0,
            height: drawable_size.1,
        };
        let filter_rect = opts.region.and_then(|r| {
            let shifted = Rect {
                x: r.x - drawable_origin.0,
                y: r.y - drawable_origin.1,
                width: r.width,
                height: r.height,
            }
            .clamp_to(local_bounds);
            if shifted.is_non_empty() {
                Some(shifted)
            } else {
                None
            }
        });
        let monitor_rect = filter_rect.unwrap_or(local_bounds);
        let mut denoiser = HotspotDenoiser::new(monitor_rect.width, monitor_rect.height);

        let start = Instant::now();
        let mut last_activity = Instant::now();
        let mut last_subtract = Instant::now() - Duration::from_millis(25);
        let mut has_unsubtracted_damage = false;
        let quiet = Duration::from_millis(quiet_ms);
        let timeout = Duration::from_millis(timeout_ms);
        let fd = dconn.stream().as_raw_fd();

        let settled = loop {
            if cancel.load(Ordering::SeqCst) {
                break false;
            }
            if !has_unsubtracted_damage && last_activity.elapsed() >= quiet {
                break true;
            }
            if start.elapsed() >= timeout {
                break false;
            }

            let mut meaningful_change = false;
            while let Ok(Some(ev)) = dconn.poll_for_event() {
                if let Event::DamageNotify(dn) = ev {
                    has_unsubtracted_damage = true;
                    let raw_rect = Rect {
                        x: dn.area.x as i32,
                        y: dn.area.y as i32,
                        width: dn.area.width as u32,
                        height: dn.area.height as u32,
                    };
                    let clipped = match filter_rect {
                        Some(fr) => raw_rect.clamp_to(fr),
                        None => raw_rect.clamp_to(local_bounds),
                    };
                    if clipped.is_non_empty()
                        && denoiser.is_meaningful_change(clipped, Instant::now())
                    {
                        meaningful_change = true;
                    }
                }
            }

            if meaningful_change {
                last_activity = Instant::now();
            }
            if has_unsubtracted_damage && last_subtract.elapsed() >= Duration::from_millis(18) {
                let _ = damage::subtract(&dconn, dmg, 0u32, 0u32);
                let _ = dconn.flush();
                last_subtract = Instant::now();
                has_unsubtracted_damage = false;
                continue;
            }

            let remaining_quiet = quiet.saturating_sub(last_activity.elapsed());
            let remaining_total = timeout.saturating_sub(start.elapsed());
            let wait_ms = remaining_quiet
                .min(remaining_total)
                .min(Duration::from_millis(20))
                .as_millis() as i32;

            let mut pfd = libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            };
            unsafe {
                libc::poll(&mut pfd, 1, wait_ms.max(1));
            }
        };

        let _ = damage::destroy(&dconn, dmg);
        let _ = dconn.flush();
        Ok(settled)
    }
}

#[derive(Debug, Clone)]
struct AnimationHotspot {
    bounds: Rect,
    hits: u32,
    last_seen: Instant,
}

/// Filters micro-repaints (carets/clocks) and suppresses recurring localized animations
/// (e.g. 165 FPS Lottie spinners) while passing through real UI transitions.
struct HotspotDenoiser {
    monitor_w: u32,
    monitor_h: u32,
    total_area: u64,
    hotspots: Vec<AnimationHotspot>,
}

impl HotspotDenoiser {
    fn new(monitor_w: u32, monitor_h: u32) -> Self {
        let w = monitor_w.max(1);
        let h = monitor_h.max(1);
        Self {
            monitor_w: w,
            monitor_h: h,
            total_area: (w as u64) * (h as u64),
            hotspots: Vec::with_capacity(8),
        }
    }

    fn is_meaningful_change(&mut self, rect: Rect, now: Instant) -> bool {
        let area = (rect.width as u64) * (rect.height as u64);
        if area == 0 {
            return false;
        }
        // Ignore tiny repaints such as blinking text cursors or small status indicators.
        if rect.width <= 40 && rect.height <= 40 && area <= 1024 {
            return false;
        }

        // Expire stale hotspots after 1.2s of silence.
        self.hotspots
            .retain(|h| now.saturating_duration_since(h.last_seen) <= Duration::from_millis(1200));

        // Large repaint (>15% area or spanning >60% of width/height): always meaningful.
        let is_local = area * 100 <= self.total_area * 15
            && (rect.width as u64) * 100 <= (self.monitor_w as u64) * 60
            && (rect.height as u64) * 100 <= (self.monitor_h as u64) * 60;
        if !is_local {
            return true;
        }

        // Check if this localized repaint falls inside/overlaps a tracked hotspot.
        for hs in &mut self.hotspots {
            if rects_match_hotspot(hs.bounds, rect, self.total_area) {
                hs.bounds = union_rect(hs.bounds, rect);
                hs.hits = hs.hits.saturating_add(1);
                hs.last_seen = now;
                // First 2 repaints are treated as real UI updates; 3rd+ consecutive hit in same
                // localized region is classified as an ongoing animation and suppressed.
                return hs.hits < 3;
            }
        }

        if self.hotspots.len() >= 8 {
            self.hotspots.remove(0);
        }
        self.hotspots.push(AnimationHotspot {
            bounds: rect,
            hits: 1,
            last_seen: now,
        });
        true
    }
}

fn union_rect(a: Rect, b: Rect) -> Rect {
    let x0 = a.x.min(b.x);
    let y0 = a.y.min(b.y);
    let x1 = (a.x + a.width as i32).max(b.x + b.width as i32);
    let y1 = (a.y + a.height as i32).max(b.y + b.height as i32);
    Rect {
        x: x0,
        y: y0,
        width: (x1 - x0).max(0) as u32,
        height: (y1 - y0).max(0) as u32,
    }
}

fn rects_match_hotspot(hs: Rect, cand: Rect, total_area: u64) -> bool {
    let pad = 16i32;
    let expanded = Rect {
        x: hs.x - pad,
        y: hs.y - pad,
        width: hs.width.saturating_add((pad * 2) as u32),
        height: hs.height.saturating_add((pad * 2) as u32),
    };
    let inter = expanded.clamp_to(cand);
    if !inter.is_non_empty() {
        return false;
    }
    let merged = union_rect(hs, cand);
    let merged_area = (merged.width as u64) * (merged.height as u64);
    merged_area * 100 <= total_area * 18
}

fn bgra_to_rgba(bgra: &[u8]) -> Vec<u8> {
    let n = bgra.len();
    let mut out = Vec::with_capacity(n);
    // Avoid zero-filling 8MB before overwriting: write directly into spare capacity.
    let pixels = n / 4;
    let src_ptr = bgra.as_ptr();
    let dst_ptr: *mut u8 = out.as_mut_ptr();
    unsafe {
        for i in 0..pixels {
            let off = i * 4;
            *dst_ptr.add(off) = *src_ptr.add(off + 2);
            *dst_ptr.add(off + 1) = *src_ptr.add(off + 1);
            *dst_ptr.add(off + 2) = *src_ptr.add(off);
            *dst_ptr.add(off + 3) = 255;
        }
        out.set_len(pixels * 4);
    }
    out
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn denoiser_suppresses_caret_and_recurring_sidebar_animation() {
        let mut d = HotspotDenoiser::new(1920, 1080);
        let t0 = Instant::now();

        // Blinking caret (2x18) is ignored immediately.
        assert!(!d.is_meaningful_change(
            Rect { x: 400, y: 200, width: 2, height: 18 },
            t0
        ));

        // 165 FPS Lottie sidebar widget (160x160): first 2 ticks pass, 3rd+ suppressed.
        let lottie = Rect { x: 1700, y: 120, width: 160, height: 160 };
        assert!(d.is_meaningful_change(lottie, t0 + Duration::from_millis(10)));
        assert!(d.is_meaningful_change(lottie, t0 + Duration::from_millis(30)));
        assert!(!d.is_meaningful_change(lottie, t0 + Duration::from_millis(50)));
        assert!(!d.is_meaningful_change(
            Rect { x: 1704, y: 122, width: 156, height: 158 },
            t0 + Duration::from_millis(70)
        ));

        // Large page navigation repaint always passes through.
        assert!(d.is_meaningful_change(
            Rect { x: 0, y: 80, width: 1600, height: 950 },
            t0 + Duration::from_millis(90)
        ));
    }
}
