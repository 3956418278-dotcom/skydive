use crate::window_text;
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::{CompressionType, FilterType, PngEncoder};
use image::{ColorType, ImageEncoder, RgbaImage};
use skydive_core::{
    ObservationPayload, ObserveRegion, ObserveRequest, PerceptionConfig, RawFrame, Rect,
    ScreenGeometry, SessionMode, SkydiveError, UiNode, WindowInfo,
};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use tiny_skia::{Color, Paint, PathBuilder, Pixmap, Rect as SkiaRect, Transform};
use uuid::Uuid;

#[derive(Debug, Clone)]
pub struct FusionSnapshot {
    pub id: String,
    pub mode: SessionMode,
    pub screen: ScreenGeometry,
    pub windows: Vec<WindowInfo>,
    pub active_window_id: Option<u64>,
    /// Unfiltered full `window_text` baseline so `find="..."` never corrupts `diff_from_last`.
    pub baseline_window_text: Option<String>,
    pub elements: Vec<UiNode>,
    pub static_items: Vec<UiNode>,
    pub closed_menus: Vec<UiNode>,
    pub dialog_text: Option<String>,
    pub by_id: HashMap<String, UiNode>,
    pub captured_at_ms: u64,
}

#[derive(Debug, Clone)]
struct CachedEncodedFrame {
    cache_key: u128,
    encoded: EncodedFrame,
}

#[derive(Debug, Default)]
struct StableIdTable {
    next_num: u64,
    key_to_id: HashMap<String, String>,
}

impl StableIdTable {
    fn id_for(&mut self, prefix: &str, node: &UiNode) -> String {
        let key = stable_node_key(node);
        if let Some(existing) = self.key_to_id.get(&key) {
            return existing.clone();
        }
        self.next_num += 1;
        let id = format!("{prefix}{}", self.next_num);
        self.key_to_id.insert(key, id.clone());
        id
    }

    /// Prune stale entries above capacity while preserving all keys still live in active snapshots!
    fn prune_preserving(&mut self, active_keys: &HashSet<String>) {
        if self.key_to_id.len() >= 4000 {
            self.key_to_id.retain(|k, _| active_keys.contains(k));
            if self.key_to_id.len() >= 4000 {
                self.key_to_id.clear();
            }
        }
    }
}

fn stable_node_key(node: &UiNode) -> String {
    if !node.backend_ref.is_empty() && !node.backend_ref.starts_with("ocr|") {
        // Stable across layout shifts & value edits on live AT-SPI2 nodes (Skyfall `AgentMemory`).
        let role = node.role.short_tag();
        if node.role.is_text_input() {
            format!("ref|{}|{}", node.backend_ref, role)
        } else {
            format!("ref|{}|{}|{}", node.backend_ref, role, node.name)
        }
    } else {
        format!(
            "pos|{}|{}|{},{},{},{}",
            node.role.short_tag(),
            node.name,
            node.bounds.x,
            node.bounds.y,
            node.bounds.width,
            node.bounds.height
        )
    }
}

/// Self-contained off-lock frame encoding job suitable for `tokio::task::spawn_blocking`.
pub struct FrameEncodeJob {
    mode: SessionMode,
    frame: RawFrame,
    screen: ScreenGeometry,
    region: Rect,
    elements: Vec<UiNode>,
    secret_rects: Vec<Rect>,
    annotate: bool,
    cfg: PerceptionConfig,
    requested_format: String,
    is_local_crop: bool,
    preferred_jpeg_quality: Option<u8>,
    cached: Option<CachedEncodedFrame>,
}

pub struct FrameEncodeOutput {
    pub mode: SessionMode,
    pub cache_key: u128,
    pub encoded: EncodedFrame,
    pub encode_cached: bool,
}

impl FrameEncodeJob {
    pub fn execute(self) -> Result<FrameEncodeOutput, SkydiveError> {
        let mut img =
            RgbaImage::from_raw(self.frame.width, self.frame.height, self.frame.rgba).ok_or_else(
                || {
                    SkydiveError::Io(
                        "frame buffer dimensions do not match RGBA byte length".to_string(),
                    )
                },
            )?;

        // Only crop when the capture backend returned a full-screen frame for a sub-region request.
        let is_fullscreen_frame =
            img.width() == self.screen.width && img.height() == self.screen.height;
        let region_is_subset = self.region.width != self.screen.width
            || self.region.height != self.screen.height
            || self.region.x != 0
            || self.region.y != 0;
        let mut working = if is_fullscreen_frame && region_is_subset {
            let safe = self.region.clamp_to(Rect {
                x: 0,
                y: 0,
                width: img.width(),
                height: img.height(),
            });
            if safe.is_non_empty() {
                image::imageops::crop(&mut img, safe.x as u32, safe.y as u32, safe.width, safe.height)
                    .to_image()
            } else {
                img
            }
        } else {
            img
        };

        // Redact visible password/secret manager windows intersecting the captured region BEFORE hashing/encoding!
        if !self.secret_rects.is_empty() {
            redact_secret_rects(&mut working, self.region, &self.secret_rects);
        }

        let cache_key = compute_fast_frame_cache_key(
            &working,
            self.region,
            &self.elements,
            self.annotate,
            &self.requested_format,
        );

        if let Some(hit) = self.cached.filter(|c| c.cache_key == cache_key) {
            return Ok(FrameEncodeOutput {
                mode: self.mode,
                cache_key,
                encoded: hit.encoded,
                encode_cached: true,
            });
        }

        let encoded = encode_working_image(
            working,
            self.region,
            &self.elements,
            self.annotate,
            &self.cfg,
            &self.requested_format,
            self.is_local_crop,
            self.preferred_jpeg_quality,
        )?;
        Ok(FrameEncodeOutput {
            mode: self.mode,
            cache_key,
            encoded,
            encode_cached: false,
        })
    }
}

/// Bounded ring-buffer perception store + Skyfall-style Stable Element IDs +
/// fast 128-bit `VisionCache` + adaptive JPEG quality + Set-of-Mark compositor + `WindowText` builder.
pub struct PerceptionEngine {
    history_limit: usize,
    snapshots: HashMap<SessionMode, VecDeque<Arc<FusionSnapshot>>>,
    stable_ids: HashMap<SessionMode, StableIdTable>,
    vision_cache: HashMap<SessionMode, CachedEncodedFrame>,
    last_jpeg_quality: HashMap<SessionMode, u8>,
}

impl PerceptionEngine {
    pub fn new(history_limit: usize) -> Self {
        Self {
            history_limit: history_limit.max(1),
            snapshots: HashMap::new(),
            stable_ids: HashMap::new(),
            vision_cache: HashMap::new(),
            last_jpeg_quality: HashMap::new(),
        }
    }

    pub fn latest(&self, mode: SessionMode) -> Option<&FusionSnapshot> {
        self.snapshots.get(&mode).and_then(|q| q.back()).map(|a| a.as_ref())
    }

    /// Cheap O(1) Arc clone so callers can drop the PerceptionEngine lock before executing I/O.
    pub fn latest_arc(&self, mode: SessionMode) -> Option<Arc<FusionSnapshot>> {
        self.snapshots.get(&mode).and_then(|q| q.back()).cloned()
    }

    /// All snapshots for a mode as cheap Arc clones (newest last) for lock-free element lookup.
    pub fn history_arcs(&self, mode: SessionMode) -> Vec<Arc<FusionSnapshot>> {
        self.snapshots
            .get(&mode)
            .map(|q| q.iter().cloned().collect())
            .unwrap_or_default()
    }

    pub fn find_element(&self, mode: SessionMode, element_id: &str) -> Option<&UiNode> {
        let q = self.snapshots.get(&mode)?;
        for snap in q.iter().rev() {
            if let Some(el) = snap.by_id.get(element_id) {
                return Some(el);
            }
        }
        None
    }

    pub fn find_element_any_mode(&self, element_id: &str) -> Option<(SessionMode, &UiNode)> {
        for mode in [SessionMode::MainDesktop, SessionMode::Sandbox] {
            if let Some(el) = self.find_element(mode, element_id) {
                return Some((mode, el));
            }
        }
        None
    }

    /// Phase 1 (fast, under lock): assign stable IDs, build `window_text` / `window_text_diff`,
    /// update snapshot ring buffer, and prepare an optional off-lock `FrameEncodeJob`.
    #[allow(clippy::too_many_arguments)]
    pub fn prepare_observation(
        &mut self,
        mode: SessionMode,
        routing_reason: String,
        screen: ScreenGeometry,
        captured_region: Rect,
        frame: Option<RawFrame>,
        windows: Vec<WindowInfo>,
        secret_rects: Vec<Rect>,
        raw_elements: Vec<UiNode>,
        raw_closed_menus: Vec<UiNode>,
        dialog_text: Option<String>,
        page_loading: bool,
        a11y_cached: bool,
        a11y_walk_ms: f64,
        capture_ms: Option<f64>,
        a11y_note: Option<String>,
        req: &ObserveRequest,
        cfg: &PerceptionConfig,
    ) -> Result<(ObservationPayload, Option<FrameEncodeJob>), SkydiveError> {
        let prefix = match mode {
            SessionMode::MainDesktop => "m",
            SessionMode::Sandbox => "s",
        };

        let mut interactive: Vec<UiNode> = Vec::new();
        let mut static_items: Vec<UiNode> = Vec::new();
        for n in raw_elements {
            if n.is_static_text || n.is_heading {
                if !n.name.is_empty() {
                    static_items.push(n);
                }
            } else if n.bounds.is_non_empty() && n.bounds.width >= 4 && n.bounds.height >= 4 {
                interactive.push(n);
            }
        }
        interactive.sort_by_key(|n| (n.bounds.y / 8, n.bounds.x, n.bounds.y));

        // Prune StableIdTable preserving all keys still live in active snapshot history (no cliff reset!).
        if self
            .stable_ids
            .get(&mode)
            .map(|t| t.key_to_id.len() >= 4000)
            .unwrap_or(false)
        {
            let mut active_keys = HashSet::new();
            if let Some(q) = self.snapshots.get(&mode) {
                for snap in q {
                    for el in &snap.elements {
                        active_keys.insert(stable_node_key(el));
                    }
                    for m in &snap.closed_menus {
                        active_keys.insert(stable_node_key(m));
                    }
                }
            }
            for el in &interactive {
                active_keys.insert(stable_node_key(el));
            }
            if let Some(t) = self.stable_ids.get_mut(&mode) {
                t.prune_preserving(&active_keys);
            }
        }

        let id_table = self.stable_ids.entry(mode).or_default();
        let mut elements = Vec::with_capacity(interactive.len());
        let mut by_id = HashMap::with_capacity(interactive.len() + raw_closed_menus.len());
        for mut node in interactive {
            let id = id_table.id_for(prefix, &node);
            node.id = id.clone();
            by_id.insert(id, node.clone());
            elements.push(node);
        }

        let mut closed_menus = Vec::with_capacity(raw_closed_menus.len());
        for mut menu in raw_closed_menus {
            let id = id_table.id_for(prefix, &menu);
            menu.id = id.clone();
            by_id.insert(id, menu.clone());
            closed_menus.push(menu);
        }

        let is_partial = elements.len() >= cfg.a11y_max_nodes;

        let active_window = if let Some(ref app_name) = req.app {
            let lower = app_name.to_ascii_lowercase();
            windows.iter().find(|w| {
                w.app_class.to_ascii_lowercase().contains(&lower)
                    || w.title.to_ascii_lowercase().contains(&lower)
            })
        } else {
            windows.iter().find(|w| w.focused && !w.minimized)
        };

        let mut notes = Vec::new();
        if let Some(ref note) = a11y_note {
            notes.push(note.clone());
        }
        let has_find = req.find.as_deref().map(|s| !s.trim().is_empty()).unwrap_or(false);
        let baseline_window_text = if req.include_a11y {
            Some(window_text::build_window_text(
                active_window,
                &elements,
                &static_items,
                &closed_menus,
                None,
                page_loading,
                is_partial,
                &notes,
            ))
        } else {
            None
        };
        let window_text = if req.include_a11y {
            if has_find {
                Some(window_text::build_window_text(
                    active_window,
                    &elements,
                    &static_items,
                    &closed_menus,
                    req.find.as_deref(),
                    page_loading,
                    is_partial,
                    &notes,
                ))
            } else {
                baseline_window_text.clone()
            }
        } else {
            None
        };

        let active_window_id = active_window.map(|w| w.id);
        let window_text_diff = if req.diff_from_last {
            if let Some(curr_wt) = baseline_window_text.as_deref() {
                self.snapshots
                    .get(&mode)
                    .and_then(|q| {
                        q.iter().rev().find_map(|prev| {
                            if prev.active_window_id == active_window_id {
                                prev.baseline_window_text.as_deref()
                            } else {
                                None
                            }
                        })
                    })
                    .map(|prev_wt| window_text::compute_window_text_diff(prev_wt, curr_wt))
            } else {
                None
            }
        } else {
            None
        };

        let snapshot_id = Uuid::new_v4().to_string();
        let captured_at_ms = frame.as_ref().map(|f| f.captured_at_ms).unwrap_or(0);
        let snap = FusionSnapshot {
            id: snapshot_id.clone(),
            mode,
            screen: screen.clone(),
            windows: windows.clone(),
            active_window_id,
            baseline_window_text,
            elements: elements.clone(),
            static_items,
            closed_menus,
            dialog_text,
            by_id,
            captured_at_ms,
        };

        let queue = self.snapshots.entry(mode).or_default();
        queue.push_back(Arc::new(snap));
        while queue.len() > self.history_limit {
            queue.pop_front();
        }

        let requested_format = req
            .image_format
            .as_deref()
            .unwrap_or(cfg.image_format.as_str())
            .to_string();
        let is_local_crop = req.zoom_element.is_some()
            || matches!(req.region, ObserveRegion::Rect(_))
            || (captured_region.width as u64 * captured_region.height as u64) * 2
                < (screen.width as u64 * screen.height as u64).max(1);

        let encode_job = frame.map(|f| FrameEncodeJob {
            mode,
            frame: f,
            screen: screen.clone(),
            region: captured_region,
            elements: elements.clone(),
            secret_rects,
            annotate: req.annotate,
            cfg: cfg.clone(),
            requested_format,
            is_local_crop,
            preferred_jpeg_quality: if is_local_crop {
                None
            } else {
                self.last_jpeg_quality.get(&mode).copied()
            },
            cached: self.vision_cache.get(&mode).cloned(),
        });

        let out_elements = if req.compact && (window_text.is_some() || window_text_diff.is_some()) {
            Vec::new()
        } else {
            elements
        };
        let out_window_text = if req.compact && window_text_diff.is_some() {
            None
        } else {
            window_text
        };

        let payload = ObservationPayload {
            snapshot_id,
            mode,
            routing_reason,
            screen,
            scale_to_image: 1.0,
            captured_region,
            image_width: None,
            image_height: None,
            screenshot_mime_type: None,
            screenshot_bytes: None,
            a11y_note,
            window_text: out_window_text,
            window_text_diff,
            page_loading,
            a11y_cached,
            a11y_walk_ms,
            capture_ms,
            encode_cached: false,
            windows,
            elements: out_elements,
            screenshot_png_base64: None,
        };
        Ok((payload, encode_job))
    }

    /// Phase 3 (tiny lock update): commit encoded frame into `VisionCache` and attach to payload.
    pub fn finish_encoded_frame(
        &mut self,
        payload: &mut ObservationPayload,
        out: FrameEncodeOutput,
    ) {
        payload.screenshot_png_base64 = Some(out.encoded.base64.clone());
        payload.scale_to_image = out.encoded.scale;
        payload.image_width = Some(out.encoded.width);
        payload.image_height = Some(out.encoded.height);
        payload.screenshot_mime_type = Some(out.encoded.mime_type.clone());
        payload.screenshot_bytes = Some(out.encoded.byte_len);
        payload.encode_cached = out.encode_cached;

        if !out.encode_cached {
            if let Some(q) = out.encoded.used_jpeg_quality {
                self.last_jpeg_quality.insert(out.mode, q);
            }
            self.vision_cache.insert(
                out.mode,
                CachedEncodedFrame {
                    cache_key: out.cache_key,
                    encoded: out.encoded,
                },
            );
        }
    }

    /// Synchronous convenience wrapper (used in unit tests & non-image paths).
    #[allow(clippy::too_many_arguments)]
    pub fn build_observation(
        &mut self,
        mode: SessionMode,
        routing_reason: String,
        screen: ScreenGeometry,
        captured_region: Rect,
        frame: Option<RawFrame>,
        windows: Vec<WindowInfo>,
        raw_elements: Vec<UiNode>,
        raw_closed_menus: Vec<UiNode>,
        dialog_text: Option<String>,
        page_loading: bool,
        a11y_cached: bool,
        a11y_walk_ms: f64,
        capture_ms: Option<f64>,
        a11y_note: Option<String>,
        req: &ObserveRequest,
        cfg: &PerceptionConfig,
    ) -> Result<ObservationPayload, SkydiveError> {
        let (mut payload, job) = self.prepare_observation(
            mode,
            routing_reason,
            screen,
            captured_region,
            frame,
            windows,
            Vec::new(),
            raw_elements,
            raw_closed_menus,
            dialog_text,
            page_loading,
            a11y_cached,
            a11y_walk_ms,
            capture_ms,
            a11y_note,
            req,
            cfg,
        )?;
        if let Some(job) = job {
            let out = job.execute()?;
            self.finish_encoded_frame(&mut payload, out);
        }
        Ok(payload)
    }
}

/// Fast 128-bit non-cryptographic frame+metadata cache key (~1ms on 1080p RGBA vs ~20ms SHA-256).
fn compute_fast_frame_cache_key(
    img: &RgbaImage,
    region: Rect,
    elements: &[UiNode],
    annotate: bool,
    format: &str,
) -> u128 {
    let mut h1: u64 = 0xcbf29ce484222325;
    let mut h2: u64 = 0x100000001b3u64.wrapping_mul(0x9e3779b97f4a7c15);

    #[inline]
    fn mix(h1: &mut u64, h2: &mut u64, v: u64) {
        *h1 = (*h1 ^ v).wrapping_mul(0x9e3779b97f4a7c15);
        *h1 = h1.rotate_left(27);
        *h2 = (*h2 ^ v.rotate_right(13)).wrapping_mul(0xbf58476d1ce4e5b9);
        *h2 = h2.rotate_left(31);
    }

    mix(&mut h1, &mut h2, ((img.width() as u64) << 32) | img.height() as u64);
    mix(&mut h1, &mut h2, ((region.x as u32 as u64) << 32) | region.y as u32 as u64);
    mix(&mut h1, &mut h2, ((region.width as u64) << 32) | region.height as u64);
    mix(&mut h1, &mut h2, annotate as u64);
    for &b in format.as_bytes() {
        mix(&mut h1, &mut h2, b as u64);
    }

    let raw = img.as_raw();
    let mut chunks = raw.chunks_exact(8);
    for ch in &mut chunks {
        let word = u64::from_le_bytes(ch.try_into().unwrap());
        h1 = (h1 ^ word).wrapping_mul(0x9e3779b97f4a7c15);
        h2 = h2.wrapping_add(word).rotate_left(19);
    }
    for &b in chunks.remainder() {
        mix(&mut h1, &mut h2, b as u64);
    }

    if annotate {
        for el in elements.iter().take(120) {
            if el.is_actionable() {
                for &b in el.id.as_bytes() {
                    mix(&mut h1, &mut h2, b as u64);
                }
                mix(&mut h1, &mut h2, ((el.bounds.x as u32 as u64) << 32) | el.bounds.y as u32 as u64);
                mix(&mut h1, &mut h2, ((el.bounds.width as u64) << 32) | el.bounds.height as u64);
            }
        }
    }

    ((h1 as u128) << 64) | (h2 as u128)
}

fn redact_secret_rects(img: &mut RgbaImage, region: Rect, secret_rects: &[Rect]) {
    let w = img.width() as i32;
    let h = img.height() as i32;
    let raw = img.as_mut();
    for sr in secret_rects {
        let inter = sr.clamp_to(region);
        if !inter.is_non_empty() {
            continue;
        }
        let x0 = (inter.x - region.x).clamp(0, w);
        let y0 = (inter.y - region.y).clamp(0, h);
        let x1 = (x0 + inter.width as i32).clamp(0, w);
        let y1 = (y0 + inter.height as i32).clamp(0, h);
        for y in y0..y1 {
            let row_off = (y * w) as usize * 4;
            for x in x0..x1 {
                let off = row_off + (x as usize) * 4;
                raw[off] = 15;
                raw[off + 1] = 23;
                raw[off + 2] = 42;
                raw[off + 3] = 255;
            }
        }
    }
}

pub fn resolve_region(
    req: &ObserveRequest,
    windows: &[WindowInfo],
    elements: &[UiNode],
    screen_rect: Rect,
) -> Result<Rect, SkydiveError> {
    if let Some(eid) = &req.zoom_element {
        let el = elements
            .iter()
            .find(|n| n.id == *eid)
            .ok_or_else(|| SkydiveError::ElementNotFound(eid.clone()))?;
        let pad = 64i32;
        let roi = Rect {
            x: el.bounds.x - pad,
            y: el.bounds.y - pad,
            width: el.bounds.width + (pad as u32) * 2,
            height: el.bounds.height + (pad as u32) * 2,
        }
        .clamp_to(screen_rect);
        return Ok(if roi.is_non_empty() { roi } else { screen_rect });
    }

    match req.region {
        ObserveRegion::Full => Ok(screen_rect),
        ObserveRegion::ActiveWindow => {
            if let Some(win) = windows.iter().find(|w| w.focused && !w.minimized) {
                let r = win.bounds.clamp_to(screen_rect);
                if r.is_non_empty() {
                    return Ok(r);
                }
            }
            Ok(screen_rect)
        }
        ObserveRegion::Rect(r) => {
            let clamped = r.clamp_to(screen_rect);
            if clamped.is_non_empty() {
                Ok(clamped)
            } else {
                Err(SkydiveError::InvalidInput(
                    "requested region is outside screen bounds or empty".to_string(),
                ))
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct EncodedFrame {
    pub base64: String,
    pub mime_type: String,
    pub byte_len: usize,
    pub width: u32,
    pub height: u32,
    pub scale: f32,
    pub used_jpeg_quality: Option<u8>,
}

/// Fast bilinear downscaler operating directly on RGBA slices (~3-4x faster than generic `imageops::resize`).
fn fast_resize_rgba(src: &RgbaImage, dst_w: u32, dst_h: u32) -> RgbaImage {
    let sw = src.width() as usize;
    let sh = src.height() as usize;
    let dw = dst_w as usize;
    let dh = dst_h as usize;
    let src_buf = src.as_raw();
    let mut dst_buf = vec![0u8; dw * dh * 4];

    // Precompute x mapping tables (fixed-point 16.16)
    let mut x0_tbl = Vec::with_capacity(dw);
    let mut x1_tbl = Vec::with_capacity(dw);
    let mut xf_tbl = Vec::with_capacity(dw);
    let scale_x = sw as f32 / dw as f32;
    let scale_y = sh as f32 / dh as f32;
    for x in 0..dw {
        let sx = ((x as f32 + 0.5) * scale_x - 0.5).clamp(0.0, (sw - 1) as f32);
        let x0 = sx.floor() as usize;
        let x1 = (x0 + 1).min(sw - 1);
        let xf = ((sx - x0 as f32) * 256.0) as u32;
        x0_tbl.push(x0 * 4);
        x1_tbl.push(x1 * 4);
        xf_tbl.push(xf);
    }

    for y in 0..dh {
        let sy = ((y as f32 + 0.5) * scale_y - 0.5).clamp(0.0, (sh - 1) as f32);
        let y0 = sy.floor() as usize;
        let y1 = (y0 + 1).min(sh - 1);
        let yf = ((sy - y0 as f32) * 256.0) as u32;
        let iyf = 256 - yf;
        let row0 = &src_buf[y0 * sw * 4..(y0 + 1) * sw * 4];
        let row1 = &src_buf[y1 * sw * 4..(y1 + 1) * sw * 4];
        let dst_row = &mut dst_buf[y * dw * 4..(y + 1) * dw * 4];

        for x in 0..dw {
            let x0 = x0_tbl[x];
            let x1 = x1_tbl[x];
            let xf = xf_tbl[x];
            let ixf = 256 - xf;
            let w00 = ixf * iyf;
            let w10 = xf * iyf;
            let w01 = ixf * yf;
            let w11 = xf * yf;
            let d = x * 4;
            dst_row[d] = ((row0[x0] as u32 * w00
                + row0[x1] as u32 * w10
                + row1[x0] as u32 * w01
                + row1[x1] as u32 * w11)
                >> 16) as u8;
            dst_row[d + 1] = ((row0[x0 + 1] as u32 * w00
                + row0[x1 + 1] as u32 * w10
                + row1[x0 + 1] as u32 * w01
                + row1[x1 + 1] as u32 * w11)
                >> 16) as u8;
            dst_row[d + 2] = ((row0[x0 + 2] as u32 * w00
                + row0[x1 + 2] as u32 * w10
                + row1[x0 + 2] as u32 * w01
                + row1[x1 + 2] as u32 * w11)
                >> 16) as u8;
            dst_row[d + 3] = 255;
        }
    }

    RgbaImage::from_raw(dst_w, dst_h, dst_buf).unwrap()
}

fn rgba_to_rgb(rgba: &[u8]) -> Vec<u8> {
    let pixels = rgba.len() / 4;
    let mut rgb = Vec::with_capacity(pixels * 3);
    for px in rgba.chunks_exact(4) {
        rgb.push(px[0]);
        rgb.push(px[1]);
        rgb.push(px[2]);
    }
    rgb
}

fn encode_jpeg_rgb(
    rgb: &[u8],
    width: u32,
    height: u32,
    quality: u8,
) -> Result<Vec<u8>, SkydiveError> {
    let mut buf = Vec::with_capacity(((width * height) / 6).max(8192) as usize);
    let mut enc = JpegEncoder::new_with_quality(&mut buf, quality.clamp(35, 95));
    enc.encode(rgb, width, height, ColorType::Rgb8.into())
        .map_err(|e| SkydiveError::Io(format!("jpeg encode failed: {e}")))?;
    Ok(buf)
}

#[allow(clippy::too_many_arguments)]
fn encode_working_image(
    working: RgbaImage,
    region: Rect,
    elements: &[UiNode],
    annotate: bool,
    cfg: &PerceptionConfig,
    requested_format: &str,
    is_local_crop: bool,
    preferred_jpeg_quality: Option<u8>,
) -> Result<EncodedFrame, SkydiveError> {
    let orig_w = working.width().max(1);
    let orig_h = working.height().max(1);
    let longest = orig_w.max(orig_h);
    let max_edge = cfg.max_image_edge;
    let mut scale = if max_edge > 0 && longest > max_edge {
        max_edge as f32 / longest as f32
    } else {
        1.0
    };

    let mut dst_w = ((orig_w as f32 * scale).round() as u32).max(1);
    let mut dst_h = ((orig_h as f32 * scale).round() as u32).max(1);

    let resized = if dst_w != orig_w || dst_h != orig_h {
        fast_resize_rgba(&working, dst_w, dst_h)
    } else {
        working.clone()
    };

    let mut final_rgba = if annotate && !elements.is_empty() {
        draw_som_badges(resized, region, scale, elements)
    } else {
        resized
    };

    if requested_format.eq_ignore_ascii_case("png") {
        let mut png_bytes = Vec::with_capacity((dst_w * dst_h / 4) as usize);
        let encoder = PngEncoder::new_with_quality(
            &mut png_bytes,
            CompressionType::Fast,
            FilterType::Sub,
        );
        encoder
            .write_image(final_rgba.as_raw(), dst_w, dst_h, ColorType::Rgba8.into())
            .map_err(|e| SkydiveError::Io(format!("png encode failed: {e}")))?;
        let byte_len = png_bytes.len();
        return Ok(EncodedFrame {
            base64: BASE64.encode(&png_bytes),
            mime_type: "image/png".to_string(),
            byte_len,
            width: dst_w,
            height: dst_h,
            scale,
            used_jpeg_quality: None,
        });
    }

    let base_q = if is_local_crop {
        cfg.jpeg_quality.max(84)
    } else {
        preferred_jpeg_quality
            .unwrap_or(cfg.jpeg_quality)
            .clamp(45, cfg.jpeg_quality.clamp(45, 92))
    };
    let budget = cfg.max_screenshot_bytes;

    let rgb = rgba_to_rgb(final_rgba.as_raw());
    let mut chosen_q = base_q;
    let mut jpg_bytes = encode_jpeg_rgb(&rgb, dst_w, dst_h, chosen_q)?;

    if budget > 0 && jpg_bytes.len() > budget {
        for q in [base_q.saturating_sub(12), base_q.saturating_sub(24), 48] {
            if q >= chosen_q {
                continue;
            }
            let candidate = encode_jpeg_rgb(&rgb, dst_w, dst_h, q)?;
            jpg_bytes = candidate;
            chosen_q = q;
            if jpg_bytes.len() <= budget {
                break;
            }
        }
    }

    if budget > 0 && jpg_bytes.len() > budget && dst_w.max(dst_h) > 960 {
        let fallback_scale = 960.0 / longest as f32;
        dst_w = ((orig_w as f32 * fallback_scale).round() as u32).max(1);
        dst_h = ((orig_h as f32 * fallback_scale).round() as u32).max(1);
        scale = fallback_scale;
        let shrunk = fast_resize_rgba(&working, dst_w, dst_h);
        final_rgba = if annotate && !elements.is_empty() {
            draw_som_badges(shrunk, region, scale, elements)
        } else {
            shrunk
        };
        let rgb2 = rgba_to_rgb(final_rgba.as_raw());
        chosen_q = 62;
        jpg_bytes = encode_jpeg_rgb(&rgb2, dst_w, dst_h, chosen_q)?;
    }

    let byte_len = jpg_bytes.len();
    Ok(EncodedFrame {
        base64: BASE64.encode(&jpg_bytes),
        mime_type: "image/jpeg".to_string(),
        byte_len,
        width: dst_w,
        height: dst_h,
        scale,
        used_jpeg_quality: Some(chosen_q),
    })
}

fn draw_som_badges(
    img: RgbaImage,
    region: Rect,
    scale: f32,
    elements: &[UiNode],
) -> RgbaImage {
    let w = img.width();
    let h = img.height();
    let mut pixmap = match Pixmap::new(w, h) {
        Some(p) => p,
        None => return img,
    };

    let src = img.as_raw();
    let dst = pixmap.data_mut();
    dst.copy_from_slice(src);

    let mut box_paint = Paint::default();
    box_paint.set_color(Color::from_rgba8(14, 165, 233, 210));
    box_paint.anti_alias = false;

    let mut pill_paint = Paint::default();
    pill_paint.set_color(Color::from_rgba8(15, 23, 42, 230));
    pill_paint.anti_alias = false;

    let mut accent_paint = Paint::default();
    accent_paint.set_color(Color::from_rgba8(56, 189, 248, 255));
    accent_paint.anti_alias = false;

    for el in elements.iter().take(120) {
        if !el.is_actionable() {
            continue;
        }
        let rel_x = el.bounds.x - region.x;
        let rel_y = el.bounds.y - region.y;
        if rel_x + el.bounds.width as i32 <= 0
            || rel_y + el.bounds.height as i32 <= 0
            || rel_x >= region.width as i32
            || rel_y >= region.height as i32
        {
            continue;
        }
        let bx = (rel_x.max(0) as f32 * scale).clamp(0.0, (w.saturating_sub(2)) as f32);
        let by = (rel_y.max(0) as f32 * scale).clamp(0.0, (h.saturating_sub(2)) as f32);
        let bw = ((el.bounds.width as f32 * scale).max(6.0)).min((w as f32) - bx);
        let bh = ((el.bounds.height as f32 * scale).max(6.0)).min((h as f32) - by);

        let mut pb = PathBuilder::new();
        if let Some(r) = SkiaRect::from_xywh(bx, by, bw, bh) {
            pb.push_rect(r);
            if let Some(path) = pb.finish() {
                let stroke = tiny_skia::Stroke {
                    width: 1.5,
                    ..Default::default()
                };
                pixmap.stroke_path(&path, &box_paint, &stroke, Transform::identity(), None);
            }
        }

        let label = el.id.as_str();
        let char_w = 6.0f32;
        let pill_w = (label.len() as f32 * char_w + 6.0).min(w as f32 - bx);
        let pill_h = 11.0f32;
        let py = if by >= pill_h { by - pill_h + 1.0 } else { by };
        if let Some(pr) = SkiaRect::from_xywh(bx, py, pill_w, pill_h) {
            pixmap.fill_rect(pr, &pill_paint, Transform::identity(), None);
            if let Some(bar) = SkiaRect::from_xywh(bx, py, 2.0, pill_h) {
                pixmap.fill_rect(bar, &accent_paint, Transform::identity(), None);
            }
            draw_bitmap_text(
                &mut pixmap,
                (bx + 3.0) as i32,
                (py + 2.0) as i32,
                label,
                [248, 250, 252, 255],
            );
        }
    }

    RgbaImage::from_raw(w, h, pixmap.take()).unwrap_or(img)
}

fn draw_bitmap_text(pixmap: &mut Pixmap, x: i32, y: i32, text: &str, rgba: [u8; 4]) {
    let w = pixmap.width() as i32;
    let h = pixmap.height() as i32;
    let data = pixmap.data_mut();
    for (ci, ch) in text.chars().enumerate() {
        let glyph = bitmap_glyph_5x7(ch);
        let gx = x + (ci as i32) * 6;
        for (row, bits) in glyph.iter().enumerate() {
            let py = y + row as i32;
            if py < 0 || py >= h {
                continue;
            }
            for col in 0..5 {
                if (bits >> (4 - col)) & 1 == 1 {
                    let px = gx + col;
                    if px >= 0 && px < w {
                        let off = ((py * w + px) * 4) as usize;
                        data[off..off + 4].copy_from_slice(&rgba);
                    }
                }
            }
        }
    }
}

fn bitmap_glyph_5x7(ch: char) -> [u8; 7] {
    match ch {
        '0' => [0b01110, 0b10001, 0b10011, 0b10101, 0b11001, 0b10001, 0b01110],
        '1' => [0b00100, 0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110],
        '2' => [0b01110, 0b10001, 0b00001, 0b00110, 0b01000, 0b10000, 0b11111],
        '3' => [0b11110, 0b00001, 0b00001, 0b01110, 0b00001, 0b00001, 0b11110],
        '4' => [0b00010, 0b00110, 0b01010, 0b10010, 0b11111, 0b00010, 0b00010],
        '5' => [0b11111, 0b10000, 0b11110, 0b00001, 0b00001, 0b10001, 0b01110],
        '6' => [0b01110, 0b10000, 0b10000, 0b11110, 0b10001, 0b10001, 0b01110],
        '7' => [0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b01000, 0b01000],
        '8' => [0b01110, 0b10001, 0b10001, 0b01110, 0b10001, 0b10001, 0b01110],
        '9' => [0b01110, 0b10001, 0b10001, 0b01111, 0b00001, 0b00001, 0b01110],
        'm' | 'M' => [0b00000, 0b00000, 0b11010, 0b10101, 0b10101, 0b10001, 0b10001],
        's' | 'S' => [0b00000, 0b00000, 0b01111, 0b10000, 0b01110, 0b00001, 0b11110],
        _ => [0b00000, 0b00000, 0b01110, 0b01010, 0b01110, 0b00000, 0b00000],
    }
}
