use async_trait::async_trait;
use cosmic_text::{
    fontdb, Attrs, Buffer, Color as CtColor, Family, Metrics, Shaping, SwashCache, Weight,
};
use skydive_core::{
    CursorStyle, OverlayPrimitive, OverlayRenderer, Point, Rect, Result, RgbaColor, SessionState,
    SkydiveError, ToastLevel,
};
use std::path::Path;
use std::ptr;
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};
use tiny_skia::{
    Color, FillRule, LineCap, LineJoin, Paint, PathBuilder, Pixmap, Rect as SkiaRect, Stroke,
    Transform,
};
use x11rb::connection::Connection;
use x11rb::protocol::shape;
use x11rb::protocol::shm::{self, Seg};
use x11rb::protocol::xfixes;
use x11rb::protocol::xproto::{
    self, ColormapAlloc, ConnectionExt as XProtoExt, CreateWindowAux, Gcontext, ImageFormat,
    PropMode, VisualClass, Window, WindowClass,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperExt;

enum OverlayCmd {
    SetGuidance {
        primitives: Vec<OverlayPrimitive>,
        expires_at: Option<Instant>,
    },
    ClearGuidance,
    AddRipple {
        center: Point,
        color: RgbaColor,
    },
    SetCursor {
        point: Point,
        label: String,
        style: CursorStyle,
        color: RgbaColor,
        glide: bool,
    },
    ClearCursor,
    SetStatus {
        state: SessionState,
        text: String,
    },
    ClearStatus,
    ShowToast {
        text: String,
        level: ToastLevel,
        expires_at: Instant,
    },
    SetWarning {
        rect: Rect,
        label: String,
    },
    ClearWarning,
    HideIfEmpty,
    SyncClearTransient {
        done: tokio::sync::oneshot::Sender<()>,
    },
    Shutdown,
}

/// Native X11 32-bit ARGB click-through transparent overlay upgraded with:
/// - MIT-SHM `shm::put_image` + dirty bounding-box uploads (~50-100x faster than fullscreen put_image)
/// - Skyfall-inspired gliding labeled `AgentCursor` (`Tag`, `Ring`, `Glow` styles)
/// - 0% idle CPU when empty (unmapped & parked on `rx.recv()`)
pub struct X11OverlayRenderer {
    tx: mpsc::Sender<OverlayCmd>,
}

impl X11OverlayRenderer {
    pub fn spawn(display_name: Option<String>) -> Result<Arc<Self>> {
        let (tx, rx) = mpsc::channel::<OverlayCmd>();
        let (ready_tx, ready_rx) = mpsc::channel::<Result<()>>();

        thread::Builder::new()
            .name("skydive-overlay".into())
            .spawn(move || {
                run_overlay_loop(display_name.as_deref(), rx, ready_tx);
            })
            .map_err(|e| SkydiveError::Io(format!("overlay thread spawn failed: {e}")))?;

        ready_rx
            .recv_timeout(Duration::from_secs(4))
            .map_err(|_| SkydiveError::Timeout("overlay init timeout".into()))??;

        Ok(Arc::new(Self { tx }))
    }
}

impl Drop for X11OverlayRenderer {
    fn drop(&mut self) {
        let _ = self.tx.send(OverlayCmd::Shutdown);
    }
}

#[async_trait]
impl OverlayRenderer for X11OverlayRenderer {
    async fn set_guidance(&self, primitives: Vec<OverlayPrimitive>, ttl_ms: u64) -> Result<()> {
        let expires_at = if ttl_ms > 0 {
            Some(Instant::now() + Duration::from_millis(ttl_ms))
        } else {
            None
        };
        let _ = self.tx.send(OverlayCmd::SetGuidance {
            primitives,
            expires_at,
        });
        Ok(())
    }

    async fn clear_guidance(&self) -> Result<()> {
        let _ = self.tx.send(OverlayCmd::ClearGuidance);
        Ok(())
    }

    async fn show_ripple(&self, pt: Point, color: RgbaColor) -> Result<()> {
        let _ = self.tx.send(OverlayCmd::AddRipple { center: pt, color });
        Ok(())
    }

    async fn show_cursor(
        &self,
        pt: Point,
        label: &str,
        style: CursorStyle,
        color: RgbaColor,
        glide: bool,
    ) -> Result<()> {
        let _ = self.tx.send(OverlayCmd::SetCursor {
            point: pt,
            label: label.to_string(),
            style,
            color,
            glide,
        });
        Ok(())
    }

    async fn clear_cursor(&self) -> Result<()> {
        let _ = self.tx.send(OverlayCmd::ClearCursor);
        Ok(())
    }

    async fn show_status(&self, state: SessionState, text: &str) -> Result<()> {
        let _ = self.tx.send(OverlayCmd::SetStatus {
            state,
            text: text.to_string(),
        });
        Ok(())
    }

    async fn clear_status(&self) -> Result<()> {
        let _ = self.tx.send(OverlayCmd::ClearStatus);
        Ok(())
    }

    async fn show_toast(&self, text: &str, level: ToastLevel, ttl_ms: u64) -> Result<()> {
        let _ = self.tx.send(OverlayCmd::ShowToast {
            text: text.to_string(),
            level,
            expires_at: Instant::now() + Duration::from_millis(ttl_ms.max(400)),
        });
        Ok(())
    }

    async fn show_warning_box(&self, rect: Rect, label: &str) -> Result<()> {
        let _ = self.tx.send(OverlayCmd::SetWarning {
            rect,
            label: label.to_string(),
        });
        Ok(())
    }

    async fn clear_warning(&self) -> Result<()> {
        let _ = self.tx.send(OverlayCmd::ClearWarning);
        Ok(())
    }

    async fn hide_if_empty(&self) -> Result<()> {
        let _ = self.tx.send(OverlayCmd::HideIfEmpty);
        Ok(())
    }

    async fn sync_clear_transient(&self) -> Result<()> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        if self.tx.send(OverlayCmd::SyncClearTransient { done: tx }).is_ok() {
            let _ = tokio::time::timeout(Duration::from_millis(250), rx).await;
        }
        Ok(())
    }
}

struct ActiveRipple {
    center: Point,
    color: RgbaColor,
    started_at: Instant,
    duration: Duration,
}

struct ActiveToast {
    text: String,
    level: ToastLevel,
    expires_at: Instant,
}

struct ActiveCursor {
    from: Point,
    to: Point,
    label: String,
    style: CursorStyle,
    color: RgbaColor,
    started_at: Instant,
    glide_duration: Duration,
}

impl ActiveCursor {
    fn current_point(&self, now: Instant) -> Point {
        if self.glide_duration.is_zero() {
            return self.to;
        }
        let raw_t = (now.saturating_duration_since(self.started_at).as_secs_f32()
            / self.glide_duration.as_secs_f32())
        .clamp(0.0, 1.0);
        // Smooth cubic ease-out glide (matches Skyfall's easeInOut/easeOut cursor feel).
        let t = 1.0 - (1.0 - raw_t).powi(3);
        Point {
            x: self.from.x + ((self.to.x - self.from.x) as f32 * t).round() as i32,
            y: self.from.y + ((self.to.y - self.from.y) as f32 * t).round() as i32,
        }
    }

    fn is_gliding(&self, now: Instant) -> bool {
        !self.glide_duration.is_zero()
            && now.saturating_duration_since(self.started_at) < self.glide_duration
    }
}

struct OverlayState {
    guidance: Vec<OverlayPrimitive>,
    guidance_started_at: Instant,
    guidance_expires_at: Option<Instant>,
    ripples: Vec<ActiveRipple>,
    cursor: Option<ActiveCursor>,
    status: Option<(SessionState, String)>,
    toast: Option<ActiveToast>,
    warning: Option<(Rect, String)>,
}

impl OverlayState {
    fn new() -> Self {
        Self {
            guidance: Vec::new(),
            guidance_started_at: Instant::now(),
            guidance_expires_at: None,
            ripples: Vec::new(),
            cursor: None,
            status: None,
            toast: None,
            warning: None,
        }
    }

    fn prune_expired(&mut self, now: Instant) -> bool {
        let mut changed = false;
        if let Some(exp) = self.guidance_expires_at {
            if now >= exp {
                self.guidance.clear();
                self.guidance_expires_at = None;
                changed = true;
            }
        }
        let before = self.ripples.len();
        self.ripples
            .retain(|r| now.saturating_duration_since(r.started_at) < r.duration);
        if self.ripples.len() != before {
            changed = true;
        }
        if let Some(t) = &self.toast {
            if now >= t.expires_at {
                self.toast = None;
                changed = true;
            }
        }
        changed
    }

    fn is_empty(&self) -> bool {
        self.guidance.is_empty()
            && self.ripples.is_empty()
            && self.cursor.is_none()
            && self.status.is_none()
            && self.toast.is_none()
            && self.warning.is_none()
    }

    fn has_active_animation(&self, now: Instant) -> bool {
        !self.ripples.is_empty()
            || self
                .cursor
                .as_ref()
                .map(|c| c.is_gliding(now))
                .unwrap_or(false)
            || self
                .guidance
                .iter()
                .any(|p| matches!(p, OverlayPrimitive::HighlightBox { pulse: true, .. }))
    }

    fn next_wakeup(&self, now: Instant) -> Option<Duration> {
        if self.has_active_animation(now) {
            // Smooth 60fps for short cursor glides (<200ms), 30fps for pulses/ripples.
            let gliding = self
                .cursor
                .as_ref()
                .map(|c| c.is_gliding(now))
                .unwrap_or(false);
            return Some(Duration::from_millis(if gliding { 16 } else { 33 }));
        }
        let mut soonest: Option<Instant> = None;
        if let Some(t) = self.guidance_expires_at {
            soonest = Some(t);
        }
        if let Some(toast) = &self.toast {
            soonest = Some(match soonest {
                Some(s) => s.min(toast.expires_at),
                None => toast.expires_at,
            });
        }
        soonest.map(|d| d.saturating_duration_since(now).max(Duration::from_millis(10)))
    }
}

struct OverlayShm {
    seg: Seg,
    ptr: *mut u8,
    capacity: usize,
}

struct X11OverlayWindow {
    conn: RustConnection,
    win: Window,
    gc: Gcontext,
    width: u16,
    height: u16,
    mapped: bool,
    argb32: bool,
    shm: Option<OverlayShm>,
    last_dirty: Rect,
}

impl X11OverlayWindow {
    fn create(display_name: Option<&str>) -> Result<Self> {
        let (conn, screen_num) = RustConnection::connect(display_name)
            .map_err(|e| SkydiveError::BackendUnavailable(format!("overlay X11: {e}")))?;
        let scr = &conn.setup().roots[screen_num];
        let width = scr.width_in_pixels;
        let height = scr.height_in_pixels;

        let argb_visual = scr
            .allowed_depths
            .iter()
            .find(|d| d.depth == 32)
            .and_then(|d| {
                d.visuals
                    .iter()
                    .find(|v| v.class == VisualClass::TRUE_COLOR)
                    .map(|v| v.visual_id)
            });

        let (depth, visual, colormap) = if let Some(vid) = argb_visual {
            let cmap = conn
                .generate_id()
                .map_err(|e| SkydiveError::Io(e.to_string()))?;
            conn.create_colormap(ColormapAlloc::NONE, cmap, scr.root, vid)
                .map_err(|e| SkydiveError::Io(e.to_string()))?;
            (32u8, vid, cmap)
        } else {
            (scr.root_depth, scr.root_visual, scr.default_colormap)
        };

        let win = conn
            .generate_id()
            .map_err(|e| SkydiveError::Io(e.to_string()))?;
        let aux = CreateWindowAux::new()
            .background_pixel(0)
            .border_pixel(0)
            .colormap(colormap)
            .override_redirect(1)
            .save_under(1);

        conn.create_window(
            depth,
            win,
            scr.root,
            0,
            0,
            width,
            height,
            0,
            WindowClass::INPUT_OUTPUT,
            visual,
            &aux,
        )
        .map_err(|e| SkydiveError::Io(format!("overlay create_window failed: {e}")))?;

        let gc = conn
            .generate_id()
            .map_err(|e| SkydiveError::Io(e.to_string()))?;
        conn.create_gc(gc, win, &xproto::CreateGCAux::new())
            .map_err(|e| SkydiveError::Io(e.to_string()))?;

        conn.change_property8(
            PropMode::REPLACE,
            win,
            xproto::AtomEnum::WM_CLASS,
            xproto::AtomEnum::STRING,
            b"skydive-overlay\0SkydiveOverlay\0",
        )
        .map_err(|e| SkydiveError::Io(e.to_string()))?;

        // Empty INPUT shape via XFixes so 100% of mouse clicks pass straight through!
        if xfixes::query_version(&conn, 5, 0)
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some()
        {
            if let Ok(region) = conn.generate_id() {
                let _ = xfixes::create_region(&conn, region, &[]);
                let _ =
                    xfixes::set_window_shape_region(&conn, win, shape::SK::INPUT, 0, 0, region);
                let _ = xfixes::destroy_region(&conn, region);
            }
        }

        // Allocate reusable MIT-SHM segment (marked IPC_RMID immediately -> zero leak even on SIGKILL).
        let shm_buf = if argb_visual.is_some()
            && shm::query_version(&conn)
                .ok()
                .and_then(|c| c.reply().ok())
                .is_some()
        {
            let cap = (width as usize) * (height as usize) * 4;
            allocate_overlay_shm(&conn, cap)
        } else {
            None
        };

        conn.flush().map_err(|e| SkydiveError::Io(e.to_string()))?;

        Ok(Self {
            conn,
            win,
            gc,
            width,
            height,
            mapped: false,
            argb32: argb_visual.is_some(),
            shm: shm_buf,
            last_dirty: Rect::default(),
        })
    }

    fn unmap(&mut self) {
        if self.mapped {
            let _ = self.conn.unmap_window(self.win);
            let _ = self.conn.flush();
            self.mapped = false;
            self.last_dirty = Rect::default();
        }
    }

    /// Dirty-rect MIT-SHM present: only swizzles & blits `prev_dirty ∪ curr_dirty`!
    fn present_dirty(&mut self, pixmap: &Pixmap, curr_dirty: Rect) {
        if !self.argb32 {
            return;
        }
        let screen = Rect {
            x: 0,
            y: 0,
            width: self.width as u32,
            height: self.height as u32,
        };
        let freshly_mapped = !self.mapped;
        if freshly_mapped {
            let _ = self.conn.map_window(self.win);
            let _ = self.conn.configure_window(
                self.win,
                &xproto::ConfigureWindowAux::new().stack_mode(xproto::StackMode::ABOVE),
            );
            self.mapped = true;
        }

        let upload = if freshly_mapped {
            screen
        } else {
            self.last_dirty.union(curr_dirty).clamp_to(screen)
        };
        self.last_dirty = curr_dirty.clamp_to(screen);

        if !upload.is_non_empty() {
            return;
        }

        let pw = pixmap.width() as usize;
        let src = pixmap.data();
        let x0 = upload.x as usize;
        let y0 = upload.y as usize;
        let rw = upload.width as usize;
        let rh = upload.height as usize;

        if let Some(ref shm_buf) = self.shm {
            if pw * (pixmap.height() as usize) * 4 <= shm_buf.capacity {
                // Ensure Xorg has finished reading any prior ShmPutImage before overwriting SHM!
                let _ = self.conn.sync();
                // Swizzle ONLY the dirty rectangle rows into SHM using raw pointer writes.
                let base_ptr = shm_buf.ptr;
                for row in y0..(y0 + rh) {
                    let row_start = (row * pw + x0) * 4;
                    let s_row = &src[row_start..row_start + rw * 4];
                    unsafe {
                        let d_ptr = base_ptr.add(row_start);
                        for i in 0..rw {
                            let o = i * 4;
                            *d_ptr.add(o) = s_row[o + 2];
                            *d_ptr.add(o + 1) = s_row[o + 1];
                            *d_ptr.add(o + 2) = s_row[o];
                            *d_ptr.add(o + 3) = s_row[o + 3];
                        }
                    }
                }
                let _ = shm::put_image(
                    &self.conn,
                    self.win,
                    self.gc,
                    self.width,
                    self.height,
                    upload.x as u16,
                    upload.y as u16,
                    upload.width as u16,
                    upload.height as u16,
                    upload.x as i16,
                    upload.y as i16,
                    32,
                    ImageFormat::Z_PIXMAP.into(),
                    false,
                    shm_buf.seg,
                    0,
                );
                let _ = self.conn.flush();
                return;
            }
        }

        // Fallback without MIT-SHM: upload only the dirty rectangle in 64-row strips.
        let strip_rows = 64usize;
        let mut band = vec![0u8; rw * strip_rows * 4];
        let mut ry = 0usize;
        while ry < rh {
            let rows = (rh - ry).min(strip_rows);
            for r in 0..rows {
                let s_off = ((y0 + ry + r) * pw + x0) * 4;
                let d_off = r * rw * 4;
                let s_row = &src[s_off..s_off + rw * 4];
                let d_row = &mut band[d_off..d_off + rw * 4];
                for (d, s) in d_row.chunks_exact_mut(4).zip(s_row.chunks_exact(4)) {
                    d[0] = s[2];
                    d[1] = s[1];
                    d[2] = s[0];
                    d[3] = s[3];
                }
            }
            let _ = self.conn.put_image(
                ImageFormat::Z_PIXMAP,
                self.win,
                self.gc,
                rw as u16,
                rows as u16,
                x0 as i16,
                (y0 + ry) as i16,
                0,
                32,
                &band[..rw * rows * 4],
            );
            ry += rows;
        }
        let _ = self.conn.flush();
    }
}

impl Drop for X11OverlayWindow {
    fn drop(&mut self) {
        self.unmap();
        if let Some(shm_buf) = self.shm.take() {
            let _ = shm::detach(&self.conn, shm_buf.seg);
            unsafe {
                libc::shmdt(shm_buf.ptr as *const libc::c_void);
            }
        }
        let _ = self.conn.free_gc(self.gc);
        let _ = self.conn.destroy_window(self.win);
        let _ = self.conn.flush();
    }
}

fn allocate_overlay_shm(conn: &RustConnection, capacity: usize) -> Option<OverlayShm> {
    let shmid = unsafe { libc::shmget(libc::IPC_PRIVATE, capacity, libc::IPC_CREAT | 0o600) };
    if shmid < 0 {
        return None;
    }
    let raw_ptr = unsafe { libc::shmat(shmid, ptr::null(), 0) };
    if raw_ptr == (-1isize as *mut libc::c_void) {
        unsafe { libc::shmctl(shmid, libc::IPC_RMID, ptr::null_mut()) };
        return None;
    }
    let seg = match conn.generate_id() {
        Ok(s) => s,
        Err(_) => {
            unsafe {
                libc::shmctl(shmid, libc::IPC_RMID, ptr::null_mut());
                libc::shmdt(raw_ptr);
            }
            return None;
        }
    };
    let attach_res = shm::attach(conn, seg, shmid as u32, true)
        .ok()
        .and_then(|c| c.check().ok());
    // Mark IPC_RMID immediately after attach so kernel reclaims even on SIGKILL.
    unsafe { libc::shmctl(shmid, libc::IPC_RMID, ptr::null_mut()) };
    if attach_res.is_none() {
        unsafe { libc::shmdt(raw_ptr) };
        return None;
    }
    // Zero-init SHM once so transparent areas stay clear.
    unsafe {
        ptr::write_bytes(raw_ptr as *mut u8, 0, capacity);
    }
    Some(OverlayShm {
        seg,
        ptr: raw_ptr as *mut u8,
        capacity,
    })
}

struct TextEngine {
    font_system: cosmic_text::FontSystem,
    swash: SwashCache,
}

impl TextEngine {
    fn new() -> Self {
        let mut db = fontdb::Database::new();
        let candidates = [
            "/usr/share/fonts/opentype/noto/NotoSansCJK-Medium.ttc",
            "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
            "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
            "/usr/share/fonts/truetype/liberation/LiberationSans-Regular.ttf",
        ];
        let mut loaded_any = false;
        for p in candidates {
            if Path::new(p).exists() && db.load_font_file(p).is_ok() {
                loaded_any = true;
            }
        }
        if !loaded_any {
            db.load_system_fonts();
        }
        let font_system = cosmic_text::FontSystem::new_with_locale_and_db("zh-CN".into(), db);
        Self {
            font_system,
            swash: SwashCache::new(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn measure_and_draw(
        &mut self,
        pixmap: &mut Pixmap,
        text: &str,
        x: i32,
        y: i32,
        max_w: f32,
        font_size: f32,
        color: [u8; 4],
        bold: bool,
    ) -> (f32, f32) {
        let line_h = font_size * 1.35;
        let mut buffer = Buffer::new(&mut self.font_system, Metrics::new(font_size, line_h));
        buffer.set_size(&mut self.font_system, Some(max_w), None);
        let mut attrs = Attrs::new().family(Family::SansSerif);
        if bold {
            attrs = attrs.weight(Weight::BOLD);
        }
        buffer.set_text(&mut self.font_system, text, attrs, Shaping::Advanced);
        buffer.shape_until_scroll(&mut self.font_system, false);

        let mut max_line_w = 0.0f32;
        let mut total_h = 0.0f32;
        for run in buffer.layout_runs() {
            max_line_w = max_line_w.max(run.line_w);
            total_h = total_h.max(run.line_y + line_h * 0.35);
        }

        let pw = pixmap.width() as i32;
        let ph = pixmap.height() as i32;
        let data = pixmap.data_mut();
        let ct_color = CtColor::rgba(color[0], color[1], color[2], color[3]);

        buffer.draw(
            &mut self.font_system,
            &mut self.swash,
            ct_color,
            |gx, gy, _w, _h, c| {
                let px = x + gx;
                let py = y + gy;
                if px < 0 || py < 0 || px >= pw || py >= ph {
                    return;
                }
                let a = c.a() as u32;
                if a == 0 {
                    return;
                }
                let off = ((py * pw + px) * 4) as usize;
                let sr = (c.r() as u32 * a) / 255;
                let sg = (c.g() as u32 * a) / 255;
                let sb = (c.b() as u32 * a) / 255;
                let inv_a = 255 - a;
                data[off] = (sr + (data[off] as u32 * inv_a) / 255).min(255) as u8;
                data[off + 1] = (sg + (data[off + 1] as u32 * inv_a) / 255).min(255) as u8;
                data[off + 2] = (sb + (data[off + 2] as u32 * inv_a) / 255).min(255) as u8;
                data[off + 3] = (a + (data[off + 3] as u32 * inv_a) / 255).min(255) as u8;
            },
        );

        (max_line_w, total_h.max(line_h))
    }

    fn measure(&mut self, text: &str, max_w: f32, font_size: f32, bold: bool) -> (f32, f32) {
        let line_h = font_size * 1.35;
        let mut buffer = Buffer::new(&mut self.font_system, Metrics::new(font_size, line_h));
        buffer.set_size(&mut self.font_system, Some(max_w), None);
        let mut attrs = Attrs::new().family(Family::SansSerif);
        if bold {
            attrs = attrs.weight(Weight::BOLD);
        }
        buffer.set_text(&mut self.font_system, text, attrs, Shaping::Advanced);
        buffer.shape_until_scroll(&mut self.font_system, false);
        let mut w = 0.0f32;
        let mut lines = 0usize;
        for run in buffer.layout_runs() {
            w = w.max(run.line_w);
            lines += 1;
        }
        (w, (lines.max(1) as f32) * line_h)
    }
}

fn run_overlay_loop(
    display_name: Option<&str>,
    rx: mpsc::Receiver<OverlayCmd>,
    ready_tx: mpsc::Sender<Result<()>>,
) {
    let mut win = match X11OverlayWindow::create(display_name) {
        Ok(w) => {
            let _ = ready_tx.send(Ok(()));
            w
        }
        Err(e) => {
            let _ = ready_tx.send(Err(e));
            return;
        }
    };

    let mut state = OverlayState::new();
    let mut text_engine = TextEngine::new();
    let mut pixmap = match Pixmap::new(win.width as u32, win.height as u32) {
        Some(p) => p,
        None => return,
    };
    let mut dirty = false;
    let mut last_rendered_rect = Rect::default();
    let mut sync_waiters: Vec<tokio::sync::oneshot::Sender<()>> = Vec::new();

    loop {
        let now = Instant::now();
        if state.prune_expired(now) {
            dirty = true;
        }

        if dirty || (state.has_active_animation(now) && !state.is_empty()) {
            if state.is_empty() {
                clear_pixmap_rect(&mut pixmap, last_rendered_rect);
                last_rendered_rect = Rect::default();
                win.unmap();
            } else {
                clear_pixmap_rect(&mut pixmap, last_rendered_rect);
                let new_dirty = render_state(&mut pixmap, &state, &mut text_engine, now);
                last_rendered_rect = new_dirty;
                win.present_dirty(&pixmap, new_dirty);
            }
            dirty = false;
        }
        if !sync_waiters.is_empty() {
            let _ = win.conn.sync();
            for w in sync_waiters.drain(..) {
                let _ = w.send(());
            }
        }

        // 0% CPU when empty: block indefinitely on rx.recv().
        let cmd = if state.is_empty() {
            match rx.recv() {
                Ok(c) => Some(c),
                Err(_) => break,
            }
        } else if let Some(wait) = state.next_wakeup(Instant::now()) {
            match rx.recv_timeout(wait) {
                Ok(c) => Some(c),
                Err(mpsc::RecvTimeoutError::Timeout) => None,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        } else {
            match rx.recv() {
                Ok(c) => Some(c),
                Err(_) => break,
            }
        };

        if let Some(c) = cmd {
            if !apply_cmd(&mut state, c, &mut sync_waiters) {
                break;
            }
            while let Ok(more) = rx.try_recv() {
                if !apply_cmd(&mut state, more, &mut sync_waiters) {
                    win.unmap();
                    return;
                }
            }
            dirty = true;
        }
    }
    win.unmap();
}

fn clear_pixmap_rect(pixmap: &mut Pixmap, rect: Rect) {
    if !rect.is_non_empty() {
        return;
    }
    let pw = pixmap.width() as usize;
    let ph = pixmap.height() as usize;
    let clamped = rect.clamp_to(Rect {
        x: 0,
        y: 0,
        width: pw as u32,
        height: ph as u32,
    });
    if !clamped.is_non_empty() {
        return;
    }
    let x0 = clamped.x as usize;
    let y0 = clamped.y as usize;
    let rw = clamped.width as usize;
    let rh = clamped.height as usize;
    let data = pixmap.data_mut();
    for row in y0..(y0 + rh) {
        let off = (row * pw + x0) * 4;
        data[off..off + rw * 4].fill(0);
    }
}

fn apply_cmd(
    state: &mut OverlayState,
    cmd: OverlayCmd,
    sync_waiters: &mut Vec<tokio::sync::oneshot::Sender<()>>,
) -> bool {
    match cmd {
        OverlayCmd::Shutdown => return false,
        OverlayCmd::SetGuidance {
            primitives,
            expires_at,
        } => {
            state.guidance = primitives;
            state.guidance_started_at = Instant::now();
            state.guidance_expires_at = expires_at;
        }
        OverlayCmd::ClearGuidance => {
            state.guidance.clear();
            state.guidance_expires_at = None;
        }
        OverlayCmd::AddRipple { center, color } => {
            state.ripples.push(ActiveRipple {
                center,
                color,
                started_at: Instant::now(),
                duration: Duration::from_millis(300),
            });
        }
        OverlayCmd::SetCursor {
            point,
            label,
            style,
            color,
            glide,
        } => {
            let now = Instant::now();
            let from = state
                .cursor
                .as_ref()
                .map(|c| c.current_point(now))
                .unwrap_or(point);
            let dist = (((point.x - from.x).pow(2) + (point.y - from.y).pow(2)) as f32).sqrt();
            let glide_duration = if glide && dist > 6.0 {
                Duration::from_millis((120.0 + (dist / 12.0).min(100.0)) as u64)
            } else {
                Duration::ZERO
            };
            state.cursor = Some(ActiveCursor {
                from,
                to: point,
                label,
                style,
                color,
                started_at: now,
                glide_duration,
            });
        }
        OverlayCmd::ClearCursor => {
            state.cursor = None;
        }
        OverlayCmd::SetStatus { state: st, text } => {
            state.status = Some((st, text));
        }
        OverlayCmd::ClearStatus => {
            state.status = None;
        }
        OverlayCmd::ShowToast {
            text,
            level,
            expires_at,
        } => {
            state.toast = Some(ActiveToast {
                text,
                level,
                expires_at,
            });
        }
        OverlayCmd::SetWarning { rect, label } => {
            state.warning = Some((rect, label));
        }
        OverlayCmd::ClearWarning => {
            state.warning = None;
        }
        OverlayCmd::HideIfEmpty => {}
        OverlayCmd::SyncClearTransient { done } => {
            state.cursor = None;
            state.status = None;
            state.ripples.clear();
            sync_waiters.push(done);
        }
    }
    true
}

fn render_state(
    pixmap: &mut Pixmap,
    state: &OverlayState,
    text: &mut TextEngine,
    now: Instant,
) -> Rect {
    let w = pixmap.width() as f32;
    let h = pixmap.height() as f32;
    let screen = Rect {
        x: 0,
        y: 0,
        width: pixmap.width(),
        height: pixmap.height(),
    };
    let mut dirty = Rect::default();

    // 1. Spotlight (fullscreen dim with even-odd cutout)
    for prim in &state.guidance {
        if let OverlayPrimitive::Spotlight { cutout, dim_alpha } = prim {
            let mut pb = PathBuilder::new();
            if let Some(full) = SkiaRect::from_xywh(0.0, 0.0, w, h) {
                pb.push_rect(full);
            }
            if let Some(hole) = SkiaRect::from_xywh(
                cutout.x as f32,
                cutout.y as f32,
                cutout.width as f32,
                cutout.height as f32,
            ) {
                pb.push_rect(hole);
            }
            if let Some(path) = pb.finish() {
                let mut paint = Paint::default();
                paint.set_color(Color::from_rgba8(2, 6, 23, *dim_alpha));
                pixmap.fill_path(&path, &paint, FillRule::EvenOdd, Transform::identity(), None);
                dirty = screen;
            }
        }
    }

    // 2. Highlight boxes, arrows, step badges, callouts, and guidance AgentCursors
    for prim in &state.guidance {
        match prim {
            OverlayPrimitive::HighlightBox {
                rect,
                label,
                color,
                pulse,
            } => {
                let alpha = if *pulse {
                    let phase = (now
                        .saturating_duration_since(state.guidance_started_at)
                        .as_secs_f32()
                        * 4.0)
                        .sin()
                        * 0.5
                        + 0.5;
                    (145.0 + phase * 105.0) as u8
                } else {
                    color.a
                };
                draw_rounded_stroke_box(
                    pixmap,
                    *rect,
                    Color::from_rgba8(color.r, color.g, color.b, alpha),
                    3.0,
                );
                dirty = dirty.union(rect.expand(6));
                if let Some(lbl) = label {
                    let (tw, th) = text.measure(lbl, 360.0, 15.0, true);
                    let lx = rect.x.max(4) as f32;
                    let ly = if rect.y as f32 >= th + 12.0 {
                        rect.y as f32 - th - 10.0
                    } else {
                        (rect.y + rect.height as i32 + 4) as f32
                    };
                    let pw = tw + 18.0;
                    let ph = th + 8.0;
                    draw_rounded_pill(
                        pixmap,
                        lx,
                        ly,
                        pw,
                        ph,
                        7.0,
                        Color::from_rgba8(15, 23, 42, 235),
                        Some(Color::from_rgba8(color.r, color.g, color.b, 255)),
                    );
                    text.measure_and_draw(
                        pixmap,
                        lbl,
                        (lx + 9.0) as i32,
                        (ly + 4.0) as i32,
                        360.0,
                        15.0,
                        [248, 250, 252, 255],
                        true,
                    );
                    dirty = dirty.union(f32_rect(lx, ly, pw, ph).expand(4));
                }
            }
            OverlayPrimitive::Arrow { from, to, color } => {
                draw_arrow(
                    pixmap,
                    *from,
                    *to,
                    Color::from_rgba8(color.r, color.g, color.b, color.a),
                );
                let x0 = from.x.min(to.x) - 20;
                let y0 = from.y.min(to.y) - 20;
                let x1 = from.x.max(to.x) + 20;
                let y1 = from.y.max(to.y) + 20;
                dirty = dirty.union(Rect {
                    x: x0,
                    y: y0,
                    width: (x1 - x0).max(1) as u32,
                    height: (y1 - y0).max(1) as u32,
                });
            }
            OverlayPrimitive::Callout {
                anchor,
                title,
                body,
                color,
            } => {
                let full_text = if body.is_empty() {
                    title.clone()
                } else {
                    format!("{title}\n{body}")
                };
                let (tw, th) = text.measure(&full_text, 340.0, 15.0, false);
                let cw = (tw + 24.0).max(120.0);
                let ch = th + 18.0;
                let cx = (anchor.x as f32 - cw / 2.0).clamp(12.0, w - cw - 12.0);
                let cy = if anchor.y as f32 > ch + 20.0 {
                    anchor.y as f32 - ch - 14.0
                } else {
                    (anchor.y as f32 + 16.0).min(h - ch - 12.0)
                };
                draw_rounded_pill(
                    pixmap,
                    cx,
                    cy,
                    cw,
                    ch,
                    10.0,
                    Color::from_rgba8(15, 23, 42, 240),
                    Some(Color::from_rgba8(color.r, color.g, color.b, 255)),
                );
                text.measure_and_draw(
                    pixmap,
                    &full_text,
                    (cx + 12.0) as i32,
                    (cy + 9.0) as i32,
                    340.0,
                    15.0,
                    [248, 250, 252, 255],
                    false,
                );
                dirty = dirty.union(f32_rect(cx, cy, cw, ch).expand(4));
            }
            OverlayPrimitive::StepBadge {
                position,
                step,
                label,
                color,
            } => {
                let badge_text = match label {
                    Some(l) if !l.is_empty() => format!("{step}. {l}"),
                    _ => format!("{step}"),
                };
                let (tw, th) = text.measure(&badge_text, 260.0, 14.0, true);
                let bx = (position.x as f32).clamp(6.0, w - tw - 24.0);
                let by = (position.y as f32 - th - 10.0).max(6.0);
                let pw = tw + 18.0;
                let ph = th + 8.0;
                draw_rounded_pill(
                    pixmap,
                    bx,
                    by,
                    pw,
                    ph,
                    12.0,
                    Color::from_rgba8(color.r, color.g, color.b, 240),
                    None,
                );
                text.measure_and_draw(
                    pixmap,
                    &badge_text,
                    (bx + 9.0) as i32,
                    (by + 4.0) as i32,
                    260.0,
                    14.0,
                    [255, 255, 255, 255],
                    true,
                );
                dirty = dirty.union(f32_rect(bx, by, pw, ph).expand(4));
            }
            OverlayPrimitive::AgentCursor {
                point,
                label,
                style,
                color,
                ..
            } => {
                let r = draw_agent_cursor(pixmap, text, *point, label, *style, *color);
                dirty = dirty.union(r);
            }
            _ => {}
        }
    }

    // 3. Warning box (Pending approval)
    if let Some((rect, label)) = &state.warning {
        draw_rounded_stroke_box(pixmap, *rect, Color::from_rgba8(245, 158, 11, 245), 3.5);
        dirty = dirty.union(rect.expand(8));
        let (tw, th) = text.measure(label, 340.0, 15.0, true);
        let lx = rect.x.max(4) as f32;
        let ly = (rect.y as f32 - th - 12.0).max(6.0);
        let pw = tw + 18.0;
        let ph = th + 8.0;
        draw_rounded_pill(
            pixmap,
            lx,
            ly,
            pw,
            ph,
            8.0,
            Color::from_rgba8(120, 53, 15, 240),
            Some(Color::from_rgba8(245, 158, 11, 255)),
        );
        text.measure_and_draw(
            pixmap,
            label,
            (lx + 9.0) as i32,
            (ly + 4.0) as i32,
            340.0,
            15.0,
            [254, 243, 199, 255],
            true,
        );
        dirty = dirty.union(f32_rect(lx, ly, pw, ph).expand(4));
    }

    // 4. Click ripples
    for r in &state.ripples {
        let t = (now.saturating_duration_since(r.started_at).as_secs_f32()
            / r.duration.as_secs_f32())
        .clamp(0.0, 1.0);
        let radius = 8.0 + t * 24.0;
        let alpha = ((1.0 - t) * 215.0) as u8;
        let mut pb = PathBuilder::new();
        pb.push_circle(r.center.x as f32, r.center.y as f32, radius);
        if let Some(path) = pb.finish() {
            let mut paint = Paint::default();
            paint.set_color(Color::from_rgba8(r.color.r, r.color.g, r.color.b, alpha));
            paint.anti_alias = true;
            let stroke = Stroke {
                width: 2.5,
                ..Default::default()
            };
            pixmap.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
        }
        let rad = (radius + 6.0).ceil() as i32;
        dirty = dirty.union(Rect {
            x: r.center.x - rad,
            y: r.center.y - rad,
            width: (rad * 2) as u32,
            height: (rad * 2) as u32,
        });
    }

    // 5. Skyfall-style Gliding Labeled AgentCursor
    if let Some(cur) = &state.cursor {
        let pt = cur.current_point(now);
        let r = draw_agent_cursor(pixmap, text, pt, &cur.label, cur.style, cur.color);
        dirty = dirty.union(r);
    }

    // 6. Minimal corner status pill (top-right)
    if let Some((_st, label)) = &state.status {
        let (tw, th) = text.measure(label, 380.0, 14.0, true);
        let pw = tw + 24.0;
        let ph = th + 10.0;
        let px = (w - pw - 16.0).max(8.0);
        let py = 14.0;
        draw_rounded_pill(
            pixmap,
            px,
            py,
            pw,
            ph,
            ph / 2.0,
            Color::from_rgba8(15, 23, 42, 225),
            Some(Color::from_rgba8(14, 165, 233, 255)),
        );
        text.measure_and_draw(
            pixmap,
            label,
            (px + 12.0) as i32,
            (py + 5.0) as i32,
            380.0,
            14.0,
            [224, 242, 254, 255],
            true,
        );
        dirty = dirty.union(f32_rect(px, py, pw, ph).expand(4));
    }

    // 7. Toast (top-center)
    if let Some(toast) = &state.toast {
        let (bg, border) = match toast.level {
            ToastLevel::Info => (
                Color::from_rgba8(15, 23, 42, 240),
                Color::from_rgba8(14, 165, 233, 255),
            ),
            ToastLevel::Warning => (
                Color::from_rgba8(120, 53, 15, 240),
                Color::from_rgba8(245, 158, 11, 255),
            ),
            ToastLevel::Danger => (
                Color::from_rgba8(127, 29, 29, 245),
                Color::from_rgba8(239, 68, 68, 255),
            ),
        };
        let (tw, th) = text.measure(&toast.text, 480.0, 16.0, true);
        let pw = tw + 28.0;
        let ph = th + 14.0;
        let px = (w - pw) / 2.0;
        let py = 22.0;
        draw_rounded_pill(pixmap, px, py, pw, ph, ph / 2.0, bg, Some(border));
        text.measure_and_draw(
            pixmap,
            &toast.text,
            (px + 14.0) as i32,
            (py + 7.0) as i32,
            480.0,
            16.0,
            [255, 255, 255, 255],
            true,
        );
        dirty = dirty.union(f32_rect(px, py, pw, ph).expand(4));
    }

    dirty.clamp_to(screen)
}

/// Ported from Skyfall `Cursor.swift`: crisp arrow/ring/glow cursor + auto-flipping action capsule.
fn draw_agent_cursor(
    pixmap: &mut Pixmap,
    text: &mut TextEngine,
    pt: Point,
    label: &str,
    style: CursorStyle,
    color: RgbaColor,
) -> Rect {
    let px = pt.x as f32;
    let py = pt.y as f32;
    let sw = pixmap.width() as f32;
    let sh = pixmap.height() as f32;
    let mut dirty = Rect {
        x: pt.x - 42,
        y: pt.y - 42,
        width: 84,
        height: 84,
    };

    let fill_col = Color::from_rgba8(color.r, color.g, color.b, 245);
    let white = Color::from_rgba8(255, 255, 255, 255);
    let shadow = Color::from_rgba8(0, 0, 0, 95);

    match style {
        CursorStyle::Ring => {
            // Translucent fill + crisp 3px ring + center dot
            let mut pb = PathBuilder::new();
            pb.push_circle(px, py, 24.0);
            if let Some(path) = pb.finish() {
                let mut bg = Paint::default();
                bg.set_color(Color::from_rgba8(color.r, color.g, color.b, 35));
                bg.anti_alias = true;
                pixmap.fill_path(&path, &bg, FillRule::Winding, Transform::identity(), None);
                let mut st = Paint::default();
                st.set_color(fill_col);
                st.anti_alias = true;
                let stroke = Stroke {
                    width: 3.0,
                    ..Default::default()
                };
                pixmap.stroke_path(&path, &st, &stroke, Transform::identity(), None);
            }
            let mut dot = PathBuilder::new();
            dot.push_circle(px, py, 3.5);
            if let Some(dpath) = dot.finish() {
                let mut dp = Paint::default();
                dp.set_color(fill_col);
                dp.anti_alias = true;
                pixmap.fill_path(&dpath, &dp, FillRule::Winding, Transform::identity(), None);
            }
        }
        CursorStyle::Glow => {
            // Layered translucent halo + white arrow with colored stroke
            for (rad, alpha) in [(32.0f32, 30u8), (22.0, 55), (12.0, 95)] {
                let mut pb = PathBuilder::new();
                pb.push_circle(px, py, rad);
                if let Some(path) = pb.finish() {
                    let mut p = Paint::default();
                    p.set_color(Color::from_rgba8(color.r, color.g, color.b, alpha));
                    p.anti_alias = true;
                    pixmap.fill_path(&path, &p, FillRule::Winding, Transform::identity(), None);
                }
            }
            draw_cursor_arrow(pixmap, px + 1.5, py + 2.0, shadow, None);
            draw_cursor_arrow(pixmap, px, py, white, Some(fill_col));
        }
        CursorStyle::Tag => {
            // Drop shadow + colored arrow with crisp white outline (Skyfall Tag style)
            draw_cursor_arrow(pixmap, px + 1.5, py + 2.0, shadow, None);
            draw_cursor_arrow(pixmap, px, py, fill_col, Some(white));
        }
    }

    if !label.trim().is_empty() {
        let short = if label.chars().count() > 36 {
            let mut s: String = label.chars().take(35).collect();
            s.push('…');
            s
        } else {
            label.to_string()
        };
        let (tw, th) = text.measure(&short, 240.0, 13.0, true);
        let pill_w = tw + 18.0;
        let pill_h = th + 8.0;

        // Auto-flip left or up near screen edges (ported from Skyfall `AgentCursorView.flips`).
        let flip_x = px + pill_w + 26.0 > sw && px > sw / 2.0;
        let flip_y = py + pill_h + 36.0 > sh && py > sh / 2.0;

        let lx = if flip_x {
            (px - pill_w - 10.0).max(6.0)
        } else {
            (px + 18.0).min(sw - pill_w - 6.0)
        };
        let ly = if flip_y {
            (py - pill_h - 10.0).max(6.0)
        } else {
            (py + 22.0).min(sh - pill_h - 6.0)
        };

        // Soft pill shadow
        draw_rounded_pill(
            pixmap,
            lx + 1.0,
            ly + 2.0,
            pill_w,
            pill_h,
            pill_h / 2.0,
            Color::from_rgba8(0, 0, 0, 75),
            None,
        );
        // Pill capsule
        draw_rounded_pill(
            pixmap,
            lx,
            ly,
            pill_w,
            pill_h,
            pill_h / 2.0,
            fill_col,
            Some(Color::from_rgba8(255, 255, 255, 190)),
        );
        let ink = if prefers_black_ink(color) {
            [15, 23, 42, 255]
        } else {
            [255, 255, 255, 255]
        };
        text.measure_and_draw(
            pixmap,
            &short,
            (lx + 9.0) as i32,
            (ly + 4.0) as i32,
            240.0,
            13.0,
            ink,
            true,
        );
        dirty = dirty.union(f32_rect(lx, ly, pill_w, pill_h).expand(6));
    }

    dirty
}

/// Crisp Skyfall pointer arrow path (tip anchored at `(x, y)`).
fn draw_cursor_arrow(
    pixmap: &mut Pixmap,
    x: f32,
    y: f32,
    fill: Color,
    stroke_color: Option<Color>,
) {
    let mut pb = PathBuilder::new();
    pb.move_to(x, y);
    pb.line_to(x, y + 23.0);
    pb.line_to(x + 6.5, y + 17.5);
    pb.line_to(x + 17.0, y + 17.5);
    pb.close();

    if let Some(path) = pb.finish() {
        let mut p = Paint::default();
        p.set_color(fill);
        p.anti_alias = true;
        pixmap.fill_path(&path, &p, FillRule::Winding, Transform::identity(), None);

        if let Some(sc) = stroke_color {
            let mut sp = Paint::default();
            sp.set_color(sc);
            sp.anti_alias = true;
            let stroke = Stroke {
                width: 1.8,
                line_join: LineJoin::Round,
                ..Default::default()
            };
            pixmap.stroke_path(&path, &sp, &stroke, Transform::identity(), None);
        }
    }
}

fn prefers_black_ink(c: RgbaColor) -> bool {
    let lum = 0.2126 * (c.r as f32 / 255.0)
        + 0.7152 * (c.g as f32 / 255.0)
        + 0.0722 * (c.b as f32 / 255.0);
    lum > 0.62
}

fn f32_rect(x: f32, y: f32, w: f32, h: f32) -> Rect {
    Rect {
        x: x.floor() as i32,
        y: y.floor() as i32,
        width: w.ceil().max(1.0) as u32,
        height: h.ceil().max(1.0) as u32,
    }
}

fn rounded_rect_path(x: f32, y: f32, w: f32, h: f32, r: f32) -> Option<tiny_skia::Path> {
    let r = r.min(w / 2.0).min(h / 2.0).max(0.0);
    let mut pb = PathBuilder::new();
    pb.move_to(x + r, y);
    pb.line_to(x + w - r, y);
    pb.quad_to(x + w, y, x + w, y + r);
    pb.line_to(x + w, y + h - r);
    pb.quad_to(x + w, y + h, x + w - r, y + h);
    pb.line_to(x + r, y + h);
    pb.quad_to(x, y + h, x, y + h - r);
    pb.line_to(x, y + r);
    pb.quad_to(x, y, x + r, y);
    pb.close();
    pb.finish()
}

fn draw_rounded_stroke_box(pixmap: &mut Pixmap, rect: Rect, color: Color, width: f32) {
    if let Some(path) = rounded_rect_path(
        rect.x as f32,
        rect.y as f32,
        rect.width.max(4) as f32,
        rect.height.max(4) as f32,
        6.0,
    ) {
        let mut paint = Paint::default();
        paint.set_color(color);
        paint.anti_alias = true;
        let stroke = Stroke {
            width,
            ..Default::default()
        };
        pixmap.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
    }
}

fn draw_rounded_pill(
    pixmap: &mut Pixmap,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    radius: f32,
    fill: Color,
    border: Option<Color>,
) {
    let Some(path) = rounded_rect_path(x, y, w.max(6.0), h.max(6.0), radius) else {
        return;
    };
    let mut fill_paint = Paint::default();
    fill_paint.set_color(fill);
    fill_paint.anti_alias = true;
    pixmap.fill_path(&path, &fill_paint, FillRule::Winding, Transform::identity(), None);

    if let Some(bcol) = border {
        let mut bp = Paint::default();
        bp.set_color(bcol);
        bp.anti_alias = true;
        let stroke = Stroke {
            width: 1.5,
            ..Default::default()
        };
        pixmap.stroke_path(&path, &bp, &stroke, Transform::identity(), None);
    }
}

fn draw_arrow(pixmap: &mut Pixmap, from: Point, to: Point, color: Color) {
    let mut pb = PathBuilder::new();
    let fx = from.x as f32;
    let fy = from.y as f32;
    let tx = to.x as f32;
    let ty = to.y as f32;
    pb.move_to(fx, fy);
    pb.line_to(tx, ty);

    let dx = tx - fx;
    let dy = ty - fy;
    let len = (dx * dx + dy * dy).sqrt().max(1.0);
    let ux = dx / len;
    let uy = dy / len;
    let head_len = 14.0f32;
    let head_w = 7.0f32;
    let bx = tx - ux * head_len;
    let by = ty - uy * head_len;
    pb.move_to(tx, ty);
    pb.line_to(bx - uy * head_w, by + ux * head_w);
    pb.move_to(tx, ty);
    pb.line_to(bx + uy * head_w, by - ux * head_w);

    if let Some(path) = pb.finish() {
        let mut paint = Paint::default();
        paint.set_color(color);
        paint.anti_alias = true;
        let stroke = Stroke {
            width: 3.0,
            line_cap: LineCap::Round,
            ..Default::default()
        };
        pixmap.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
    }
}
