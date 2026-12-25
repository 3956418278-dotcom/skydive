use crate::a11y::{probe_atspi_status, AtSpiClient};
use crate::capture::ShmDamageCapture;
use crate::clipboard::X11ClipboardGuard;
use crate::killswitch::probe_physical_keyboards;
use crate::mini_wm::MiniWm;
use crate::overlay::X11OverlayRenderer;
use crate::uinput_driver::{cleanup_skydive_mpx, MpxInputDriver, XTestInputDriver};
use crate::x11_conn::X11Context;
use async_trait::async_trait;
use skydive_core::{
    DisplayBackend, DoctorCheck, PerceptionConfig, RawFrame, Rect, Result, SandboxConfig,
    SandboxFactory, ScreenGeometry, SessionBackend, SessionMode, SettleOptions, SkydiveError,
    WindowInfo, WindowStateOp,
};
use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

struct X11DisplayImpl {
    ctx: Arc<X11Context>,
    capture: Arc<ShmDamageCapture>,
    extra_env: Vec<(String, String)>,
    running: AtomicBool,
    sandbox_guard: Mutex<Option<SandboxResources>>,
}

struct SandboxResources {
    _wm: MiniWm,
    xephyr: Child,
    dbus: Option<Child>,
    pid_path: PathBuf,
    launched_children: Vec<Child>,
}

impl Drop for SandboxResources {
    fn drop(&mut self) {
        for mut child in self.launched_children.drain(..) {
            if matches!(child.try_wait(), Ok(None)) {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
        let _ = self.xephyr.kill();
        let _ = self.xephyr.wait();
        if let Some(mut db) = self.dbus.take() {
            let _ = db.kill();
            let _ = db.wait();
        }
        let _ = fs::remove_file(&self.pid_path);
    }
}

#[async_trait]
impl DisplayBackend for X11DisplayImpl {
    fn mode(&self) -> SessionMode {
        self.ctx.mode
    }

    async fn screen_geometry(&self) -> Result<ScreenGeometry> {
        Ok(self.ctx.screen_geometry())
    }

    async fn capture_frame(&self, region: Option<Rect>) -> Result<RawFrame> {
        let cap = self.capture.clone();
        tokio::task::spawn_blocking(move || cap.capture_frame(region))
            .await
            .map_err(|e| SkydiveError::Io(e.to_string()))?
    }

    async fn wait_settled(
        &self,
        quiet_ms: u64,
        timeout_ms: u64,
        opts: SettleOptions,
        cancel: &AtomicBool,
    ) -> Result<bool> {
        let cap = self.capture.clone();
        let cancel_mirror = Arc::new(AtomicBool::new(cancel.load(Ordering::SeqCst)));
        let mirror_c = cancel_mirror.clone();
        let mut handle = tokio::task::spawn_blocking(move || {
            cap.wait_settled(quiet_ms, timeout_ms, opts, &mirror_c)
        });
        loop {
            tokio::select! {
                res = &mut handle => {
                    return res.map_err(|e| SkydiveError::Io(e.to_string()))?;
                }
                _ = tokio::time::sleep(Duration::from_millis(25)) => {
                    if cancel.load(Ordering::SeqCst) {
                        cancel_mirror.store(true, Ordering::SeqCst);
                        return handle.await.map_err(|e| SkydiveError::Io(e.to_string()))?;
                    }
                }
            }
        }
    }

    async fn list_windows(&self) -> Result<Vec<WindowInfo>> {
        let ctx = self.ctx.clone();
        tokio::task::spawn_blocking(move || ctx.list_windows())
            .await
            .map_err(|e| SkydiveError::Io(e.to_string()))?
    }

    async fn focus_window(&self, window_id: u64) -> Result<()> {
        let ctx = self.ctx.clone();
        tokio::task::spawn_blocking(move || ctx.focus_window(window_id))
            .await
            .map_err(|e| SkydiveError::Io(e.to_string()))?
    }

    async fn move_resize_window(&self, window_id: u64, rect: Rect) -> Result<()> {
        self.ctx.move_resize_window(window_id, rect)
    }

    async fn set_window_state(&self, window_id: u64, state: WindowStateOp) -> Result<()> {
        self.ctx.set_window_state(window_id, state)
    }

    async fn close_window(&self, window_id: u64) -> Result<()> {
        self.ctx.close_window(window_id)
    }

    async fn launch_app(&self, command: &str, args: &[String]) -> Result<Option<u32>> {
        if let Ok(mut guard) = self.sandbox_guard.lock() {
            if let Some(res) = guard.as_mut() {
                // Reap any already-exited sandbox children before appending.
                res.launched_children
                    .retain_mut(|c| matches!(c.try_wait(), Ok(None)));
                let child = self.ctx.spawn_app_child(command, args, &self.extra_env)?;
                let pid = child.id();
                res.launched_children.push(child);
                return Ok(Some(pid));
            }
        }
        self.ctx.launch_app(command, args, &self.extra_env)
    }

    async fn window_covering_point(
        &self,
        pt: skydive_core::Point,
        target_window_id: Option<u64>,
    ) -> Result<Option<WindowInfo>> {
        let ctx = self.ctx.clone();
        tokio::task::spawn_blocking(move || ctx.window_covering_point(pt, target_window_id))
            .await
            .map_err(|e| SkydiveError::Io(e.to_string()))?
    }

    fn is_running(&self) -> bool {
        if !self.running.load(Ordering::SeqCst) {
            return false;
        }
        if let Ok(mut guard) = self.sandbox_guard.lock() {
            if let Some(res) = guard.as_mut() {
                if let Ok(Some(_)) = res.xephyr.try_wait() {
                    self.running.store(false, Ordering::SeqCst);
                    return false;
                }
            }
        }
        true
    }

    async fn shutdown(&self) -> Result<()> {
        self.running.store(false, Ordering::SeqCst);
        if let Ok(mut guard) = self.sandbox_guard.lock() {
            drop(guard.take());
        }
        Ok(())
    }
}

pub fn create_main_desktop_backend(
    perception_cfg: &PerceptionConfig,
) -> Result<(Arc<SessionBackend>, Arc<X11Context>)> {
    let ctx = X11Context::connect(None, SessionMode::MainDesktop)?;
    let capture = Arc::new(ShmDamageCapture::new(ctx.clone()));
    let clipboard = X11ClipboardGuard::new(None)?;
    let input = MpxInputDriver::create(ctx.clone(), clipboard.clone())?;
    let a11y = Arc::new(AtSpiClient::new_with_ttls(
        None,
        perception_cfg.tree_cache_idle_ms,
        perception_cfg.tree_cache_active_ms,
    ));
    let overlay = X11OverlayRenderer::spawn(None)?;

    let display = Arc::new(X11DisplayImpl {
        ctx: ctx.clone(),
        capture,
        extra_env: Vec::new(),
        running: AtomicBool::new(true),
        sandbox_guard: Mutex::new(None),
    });

    let backend = Arc::new(SessionBackend {
        mode: SessionMode::MainDesktop,
        display,
        input,
        a11y,
        overlay,
        clipboard,
    });
    Ok((backend, ctx))
}

pub struct XephyrSandboxFactory {
    cfg: SandboxConfig,
    sandbox_pid_path: PathBuf,
}

impl XephyrSandboxFactory {
    pub fn new(cfg: SandboxConfig, sandbox_pid_path: PathBuf) -> Self {
        Self {
            cfg,
            sandbox_pid_path,
        }
    }
}

#[async_trait]
impl SandboxFactory for XephyrSandboxFactory {
    async fn create_sandbox(&self) -> Result<Arc<SessionBackend>> {
        let cfg = self.cfg.clone();
        let pid_path = self.sandbox_pid_path.clone();
        tokio::task::spawn_blocking(move || spawn_xephyr_sandbox(&cfg, &pid_path))
            .await
            .map_err(|e| SkydiveError::Io(e.to_string()))?
    }
}

struct SpawnCleanupGuard {
    xephyr: Option<Child>,
    dbus: Option<Child>,
    pid_path: PathBuf,
}

impl Drop for SpawnCleanupGuard {
    fn drop(&mut self) {
        if let Some(mut d) = self.dbus.take() {
            let _ = d.kill();
            let _ = d.wait();
        }
        if let Some(mut x) = self.xephyr.take() {
            let _ = x.kill();
            let _ = x.wait();
            let _ = fs::remove_file(&self.pid_path);
        }
    }
}

fn spawn_xephyr_sandbox(cfg: &SandboxConfig, pid_path: &Path) -> Result<Arc<SessionBackend>> {
    cleanup_stale_sandbox(pid_path);

    let (rfd, wfd) = create_inheritable_pipe()?;
    let screen_arg = format!("{}x{}", cfg.resolution[0], cfg.resolution[1]);
    let display_fd_str = wfd.as_raw_fd().to_string();

    let xephyr = Command::new("Xephyr")
        .args([
            "-displayfd",
            &display_fd_str,
            "-screen",
            &screen_arg,
            "-resizeable",
            "-no-host-grab",
            "-sw-cursor",
            "-title",
            "Skydive Sandbox",
            "-name",
            "skydive-sandbox",
            "-nolisten",
            "tcp",
            "-br",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| SkydiveError::BackendUnavailable(format!("failed to spawn Xephyr: {e}")))?;

    let mut guard = SpawnCleanupGuard {
        xephyr: Some(xephyr),
        dbus: None,
        pid_path: pid_path.to_path_buf(),
    };

    // Close write end in parent immediately via RAII drop so EOF happens if Xephyr fails.
    drop(wfd);

    let display_num = read_displayfd_line(rfd, Duration::from_secs(5))?;
    let display_name = format!(":{display_num}");

    if let Some(parent) = pid_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Some(ref x) = guard.xephyr {
        let _ = fs::write(pid_path, x.id().to_string());
    }

    // Spawn private session D-Bus for sandbox apps.
    let (dbus_child, dbus_addr) = spawn_private_dbus();
    guard.dbus = dbus_child;
    let mut extra_env = vec![("DISPLAY".to_string(), display_name.clone())];
    if let Some(ref addr) = dbus_addr {
        extra_env.push(("DBUS_SESSION_BUS_ADDRESS".to_string(), addr.clone()));
    }

    let wm = MiniWm::start(display_name.clone())?;
    let ctx = X11Context::connect(Some(&display_name), SessionMode::Sandbox)?;
    let capture = Arc::new(ShmDamageCapture::new(ctx.clone()));
    let clipboard = X11ClipboardGuard::new(Some(display_name.clone()))?;
    let input = XTestInputDriver::new(ctx.clone(), clipboard.clone());
    let a11y = Arc::new(AtSpiClient::new(dbus_addr));
    let overlay = X11OverlayRenderer::spawn(Some(display_name))?;

    let xephyr_ready = guard.xephyr.take().expect("xephyr child present");
    let dbus_ready = guard.dbus.take();

    let display = Arc::new(X11DisplayImpl {
        ctx,
        capture,
        extra_env,
        running: AtomicBool::new(true),
        sandbox_guard: Mutex::new(Some(SandboxResources {
            _wm: wm,
            xephyr: xephyr_ready,
            dbus: dbus_ready,
            pid_path: pid_path.to_path_buf(),
            launched_children: Vec::new(),
        })),
    });

    Ok(Arc::new(SessionBackend {
        mode: SessionMode::Sandbox,
        display,
        input,
        a11y,
        overlay,
        clipboard,
    }))
}

fn spawn_private_dbus() -> (Option<Child>, Option<String>) {
    let Ok(mut child) = Command::new("dbus-daemon")
        .args(["--session", "--nofork", "--nopidfile", "--print-address=1"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    else {
        return (None, None);
    };
    let addr = child.stdout.take().and_then(|out| {
        let mut reader = BufReader::new(out);
        let mut line = String::new();
        reader.read_line(&mut line).ok()?;
        let trimmed = line.trim().to_string();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed)
        }
    });
    (Some(child), addr)
}

fn create_inheritable_pipe() -> Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0i32; 2];
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err(SkydiveError::Io(format!(
            "pipe() failed: {}",
            std::io::Error::last_os_error()
        )));
    }
    // Keep read end close-on-exec, leave write end inheritable for Xephyr -displayfd.
    unsafe {
        libc::fcntl(fds[0], libc::F_SETFD, libc::FD_CLOEXEC);
        libc::fcntl(fds[1], libc::F_SETFD, 0);
        Ok((OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])))
    }
}

fn read_displayfd_line(rfd: OwnedFd, timeout: Duration) -> Result<String> {
    let raw_fd = rfd.as_raw_fd();
    let mut file = fs::File::from(rfd);
    let deadline = Instant::now() + timeout;
    let mut buf = Vec::with_capacity(32);

    loop {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return Err(SkydiveError::Timeout(
                "timed out waiting for Xephyr -displayfd".into(),
            ));
        }
        let mut pfd = libc::pollfd {
            fd: raw_fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let rc = unsafe { libc::poll(&mut pfd, 1, rem.as_millis().min(200) as i32) };
        if rc > 0 {
            let mut tmp = [0u8; 32];
            let n = file.read(&mut tmp).map_err(|e| SkydiveError::Io(e.to_string()))?;
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
            if buf.contains(&b'\n') {
                break;
            }
        }
    }

    let s = String::from_utf8_lossy(&buf).trim().to_string();
    if s.is_empty() {
        return Err(SkydiveError::BackendUnavailable(
            "Xephyr exited before reporting display number".into(),
        ));
    }
    Ok(s)
}

/// Cleanup ONLY leftover `skydive-*` MPX devices and stale `skydive-sandbox` process from pidfile.
pub fn startup_orphan_cleanup(sandbox_pid_path: &Path) -> Result<(usize, bool)> {
    let mut mpx_removed = 0usize;
    if let Ok(ctx) = X11Context::connect(None, SessionMode::MainDesktop) {
        mpx_removed = cleanup_skydive_mpx(&ctx).unwrap_or(0);
    }
    let sb_killed = cleanup_stale_sandbox(sandbox_pid_path);
    Ok((mpx_removed, sb_killed))
}

fn cleanup_stale_sandbox(pid_path: &Path) -> bool {
    let Ok(raw) = fs::read_to_string(pid_path) else {
        return false;
    };
    let Ok(pid) = raw.trim().parse::<i32>() else {
        let _ = fs::remove_file(pid_path);
        return false;
    };
    let cmdline_path = format!("/proc/{pid}/cmdline");
    let is_our_xephyr = fs::read(&cmdline_path)
        .map(|bytes| {
            let text = String::from_utf8_lossy(&bytes);
            text.contains("Xephyr") && text.contains("skydive-sandbox")
        })
        .unwrap_or(false);
    if is_our_xephyr {
        unsafe {
            libc::kill(pid, libc::SIGTERM);
        }
        std::thread::sleep(Duration::from_millis(120));
        unsafe {
            libc::kill(pid, libc::SIGKILL);
        }
    }
    let _ = fs::remove_file(pid_path);
    is_our_xephyr
}

/// Static host capability checks (safe to run both inside daemon and offline in `skydive-cli doctor`).
pub fn probe_host_environment() -> Vec<DoctorCheck> {
    let mut checks = Vec::new();

    match X11Context::connect(None, SessionMode::MainDesktop) {
        Ok(ctx) => {
            let g = ctx.screen_geometry();
            checks.push(DoctorCheck {
                name: "x11_display".into(),
                ok: true,
                detail: format!("{} ({}x{})", ctx.display_name, g.width, g.height),
            });
            let cap = ShmDamageCapture::new(ctx.clone());
            checks.push(DoctorCheck {
                name: "x11_mit_shm".into(),
                ok: cap.supports_shm(),
                detail: if cap.supports_shm() {
                    "MIT-SHM available".into()
                } else {
                    "MIT-SHM missing (will fall back)".into()
                },
            });
            checks.push(DoctorCheck {
                name: "x11_damage".into(),
                ok: cap.supports_damage(),
                detail: if cap.supports_damage() {
                    "DAMAGE extension available".into()
                } else {
                    "DAMAGE missing".into()
                },
            });
            let xi2_ok = x11rb::protocol::xinput::xi_query_version(&*ctx.conn, 2, 2)
                .ok()
                .and_then(|c| c.reply().ok())
                .is_some();
            checks.push(DoctorCheck {
                name: "x11_xinput2_mpx".into(),
                ok: xi2_ok,
                detail: if xi2_ok {
                    "XInput2 >= 2.2 available".into()
                } else {
                    "XInput2 missing".into()
                },
            });
            let xfixes_ok = x11rb::protocol::xfixes::query_version(&*ctx.conn, 5, 0)
                .ok()
                .and_then(|c| c.reply().ok())
                .is_some();
            checks.push(DoctorCheck {
                name: "x11_xfixes_argb".into(),
                ok: xfixes_ok,
                detail: if xfixes_ok {
                    "XFixes available for click-through overlay".into()
                } else {
                    "XFixes missing".into()
                },
            });
        }
        Err(e) => {
            checks.push(DoctorCheck {
                name: "x11_display".into(),
                ok: false,
                detail: e.to_string(),
            });
        }
    }

    let uinput_ok = fs::OpenOptions::new()
        .write(true)
        .open("/dev/uinput")
        .is_ok();
    checks.push(DoctorCheck {
        name: "dev_uinput".into(),
        ok: uinput_ok,
        detail: if uinput_ok {
            "/dev/uinput writable".into()
        } else {
            "/dev/uinput not writable (need input group or udev rule)".into()
        },
    });

    let kbds = probe_physical_keyboards();
    checks.push(DoctorCheck {
        name: "evdev_physical_keyboards".into(),
        ok: !kbds.is_empty(),
        detail: if kbds.is_empty() {
            "No readable physical keyboards in /dev/input/event*".into()
        } else {
            format!("{} keyboard(s): {}", kbds.len(), kbds.join(", "))
        },
    });

    let xephyr_ok = Command::new("Xephyr")
        .arg("-help")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok();
    checks.push(DoctorCheck {
        name: "xephyr_sandbox".into(),
        ok: xephyr_ok,
        detail: if xephyr_ok {
            "Xephyr binary available".into()
        } else {
            "Xephyr not found in PATH".into()
        },
    });

    let cjk_font = Path::new("/usr/share/fonts/opentype/noto/NotoSansCJK-Medium.ttc").exists()
        || Path::new("/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc").exists();
    let latin_font = Path::new("/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf").exists();
    checks.push(DoctorCheck {
        name: "overlay_fonts".into(),
        ok: cjk_font && latin_font,
        detail: format!("CJK font={cjk_font}, Latin font={latin_font}"),
    });

    let (a11y_ok, a11y_detail) = probe_atspi_status();
    checks.push(DoctorCheck {
        name: "at_spi2_bus".into(),
        ok: a11y_ok,
        detail: a11y_detail,
    });

    checks
}
