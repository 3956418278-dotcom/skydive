use async_trait::async_trait;
use skydive_core::{ClipboardPort, Result, SkydiveError};
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ConnectionExt, CreateWindowAux, PropMode, SelectionNotifyEvent, Window,
    WindowClass,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperExt;

enum ClipCmd {
    Read {
        reply: tokio::sync::oneshot::Sender<Result<String>>,
    },
    Write {
        text: String,
        reply: tokio::sync::oneshot::Sender<Result<()>>,
    },
    ClearOwner {
        reply: tokio::sync::oneshot::Sender<Result<()>>,
    },
    Shutdown,
}

/// Pure Rust event-driven X11 ICCCM CLIPBOARD guard.
/// Runs on a dedicated X11 connection thread and blocks on poll() with 0% idle CPU.
pub struct X11ClipboardGuard {
    tx: mpsc::Sender<ClipCmd>,
    served_count: Arc<AtomicU64>,
}

impl X11ClipboardGuard {
    pub fn new(display_name: Option<String>) -> Result<Arc<Self>> {
        let (tx, rx) = mpsc::channel::<ClipCmd>();
        let (ready_tx, ready_rx) = mpsc::channel::<Result<()>>();
        let served_count = Arc::new(AtomicU64::new(0));
        let served_c = served_count.clone();

        thread::Builder::new()
            .name("skydive-clipboard".into())
            .spawn(move || {
                run_clipboard_loop(display_name.as_deref(), rx, ready_tx, served_c);
            })
            .map_err(|e| SkydiveError::Io(format!("clipboard thread spawn failed: {e}")))?;

        ready_rx
            .recv_timeout(Duration::from_secs(3))
            .map_err(|_| SkydiveError::Timeout("clipboard thread init timeout".into()))??;

        Ok(Arc::new(Self { tx, served_count }))
    }

    pub async fn read_async(&self) -> Result<String> {
        let (rtx, rrx) = tokio::sync::oneshot::channel();
        self.tx
            .send(ClipCmd::Read { reply: rtx })
            .map_err(|_| SkydiveError::Io("clipboard thread closed".into()))?;
        tokio::time::timeout(Duration::from_millis(800), rrx)
            .await
            .map_err(|_| SkydiveError::Timeout("clipboard read timeout".into()))?
            .map_err(|_| SkydiveError::Io("clipboard reply channel dropped".into()))?
    }

    pub async fn write_async(&self, text: &str) -> Result<()> {
        let (rtx, rrx) = tokio::sync::oneshot::channel();
        self.tx
            .send(ClipCmd::Write {
                text: text.to_string(),
                reply: rtx,
            })
            .map_err(|_| SkydiveError::Io("clipboard thread closed".into()))?;
        tokio::time::timeout(Duration::from_millis(800), rrx)
            .await
            .map_err(|_| SkydiveError::Timeout("clipboard write timeout".into()))?
            .map_err(|_| SkydiveError::Io("clipboard reply channel dropped".into()))?
    }

    pub async fn clear_async(&self) -> Result<()> {
        let (rtx, rrx) = tokio::sync::oneshot::channel();
        let _ = self.tx.send(ClipCmd::ClearOwner { reply: rtx });
        let _ = tokio::time::timeout(Duration::from_millis(400), rrx).await;
        Ok(())
    }

    /// Save current clipboard, write temporary UTF-8 payload, run paste action, wait until
    /// target app consumes the SelectionRequest (bounded), then restore original clipboard.
    pub async fn with_preserved_clipboard<F, Fut>(&self, temp_text: &str, paste_op: F) -> Result<()>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<()>>,
    {
        let prev = self.read_async().await.ok().filter(|s| !s.is_empty());
        self.write_async(temp_text).await?;
        let before_served = self.served_count.load(Ordering::SeqCst);
        let res = paste_op().await;

        // Wait up to 260ms for target X11 app to actually read CLIPBOARD via SelectionRequest.
        let deadline = Instant::now() + Duration::from_millis(260);
        let mut consumed = false;
        while Instant::now() < deadline {
            if self.served_count.load(Ordering::SeqCst) > before_served {
                consumed = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        // Small post-consumption grace window so multi-target readers finish before restore.
        tokio::time::sleep(Duration::from_millis(if consumed { 35 } else { 40 })).await;

        if let Some(old) = prev {
            let _ = self.write_async(&old).await;
        } else {
            let _ = self.clear_async().await;
        }
        res
    }
}

impl Drop for X11ClipboardGuard {
    fn drop(&mut self) {
        let _ = self.tx.send(ClipCmd::Shutdown);
    }
}

#[async_trait]
impl ClipboardPort for X11ClipboardGuard {
    async fn read_text(&self) -> Result<String> {
        self.read_async().await
    }

    async fn write_text(&self, text: &str) -> Result<()> {
        self.write_async(text).await
    }
}

fn intern(conn: &RustConnection, name: &[u8]) -> Result<Atom> {
    conn.intern_atom(false, name)
        .map_err(|e| SkydiveError::Io(e.to_string()))?
        .reply()
        .map(|r| r.atom)
        .map_err(|e| SkydiveError::Io(e.to_string()))
}

fn run_clipboard_loop(
    display_name: Option<&str>,
    rx: mpsc::Receiver<ClipCmd>,
    ready_tx: mpsc::Sender<Result<()>>,
    served_count: Arc<AtomicU64>,
) {
    let init = (|| -> Result<(RustConnection, Window, Atom, Atom, Atom, Atom, Atom, Atom, Atom)> {
        let (conn, screen_num) = RustConnection::connect(display_name)
            .map_err(|e| SkydiveError::BackendUnavailable(format!("clipboard X11: {e}")))?;
        let scr = &conn.setup().roots[screen_num];
        let win = conn
            .generate_id()
            .map_err(|e| SkydiveError::Io(e.to_string()))?;
        conn.create_window(
            0,
            win,
            scr.root,
            0,
            0,
            1,
            1,
            0,
            WindowClass::INPUT_OUTPUT,
            0,
            &CreateWindowAux::new().event_mask(x11rb::protocol::xproto::EventMask::PROPERTY_CHANGE),
        )
        .map_err(|e| SkydiveError::Io(e.to_string()))?;
        conn.flush().map_err(|e| SkydiveError::Io(e.to_string()))?;

        let clipboard = intern(&conn, b"CLIPBOARD")?;
        let utf8 = intern(&conn, b"UTF8_STRING")?;
        let targets = intern(&conn, b"TARGETS")?;
        let text = intern(&conn, b"TEXT")?;
        let prop = intern(&conn, b"SKYDIVE_CLIP_DATA")?;
        let incr = intern(&conn, b"INCR")?;
        let multiple = intern(&conn, b"MULTIPLE")?;
        Ok((conn, win, clipboard, utf8, targets, text, prop, incr, multiple))
    })();

    let (conn, win, clipboard, utf8, targets, text_atom, prop, incr, _multiple) = match init {
        Ok(v) => {
            let _ = ready_tx.send(Ok(()));
            v
        }
        Err(e) => {
            let _ = ready_tx.send(Err(e));
            return;
        }
    };

    let mut owned_text: Option<String> = None;
    let fd = conn.stream().as_raw_fd();

    loop {
        // Drain pending X11 events (e.g. SelectionRequest while we own CLIPBOARD).
        while let Ok(Some(ev)) = conn.poll_for_event() {
            if let Event::SelectionRequest(req) = ev {
                if serve_selection_request(
                    &conn,
                    &req,
                    owned_text.as_deref(),
                    utf8,
                    targets,
                    text_atom,
                ) {
                    served_count.fetch_add(1, Ordering::SeqCst);
                }
            } else if let Event::SelectionClear(_) = ev {
                owned_text = None;
            }
        }

        // Wait on command or X11 socket: 0% CPU blocking recv() when not owning CLIPBOARD.
        if owned_text.is_none() {
            match rx.recv() {
                Ok(cmd) => {
                    if !handle_clip_cmd(
                        cmd,
                        &conn,
                        win,
                        clipboard,
                        utf8,
                        targets,
                        text_atom,
                        prop,
                        incr,
                        &mut owned_text,
                    ) {
                        break;
                    }
                }
                Err(_) => break,
            }
        } else {
            match rx.try_recv() {
                Ok(cmd) => {
                    if !handle_clip_cmd(
                        cmd,
                        &conn,
                        win,
                        clipboard,
                        utf8,
                        targets,
                        text_atom,
                        prop,
                        incr,
                        &mut owned_text,
                    ) {
                        break;
                    }
                }
                Err(mpsc::TryRecvError::Disconnected) => break,
                Err(mpsc::TryRecvError::Empty) => {
                    let mut pfd = libc::pollfd {
                        fd,
                        events: libc::POLLIN,
                        revents: 0,
                    };
                    unsafe {
                        libc::poll(&mut pfd, 1, 40);
                    }
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_clip_cmd(
    cmd: ClipCmd,
    conn: &RustConnection,
    win: Window,
    clipboard: Atom,
    utf8: Atom,
    targets: Atom,
    text_atom: Atom,
    prop: Atom,
    incr: Atom,
    owned_text: &mut Option<String>,
) -> bool {
    match cmd {
        ClipCmd::Shutdown => return false,
        ClipCmd::Write { text, reply } => {
            *owned_text = Some(text);
            let res = conn
                .set_selection_owner(win, clipboard, x11rb::CURRENT_TIME)
                .map_err(|e| SkydiveError::Io(e.to_string()))
                .and_then(|_| conn.flush().map_err(|e| SkydiveError::Io(e.to_string())));
            let _ = reply.send(res);
        }
        ClipCmd::ClearOwner { reply } => {
            *owned_text = None;
            let _ = conn.set_selection_owner(0u32, clipboard, x11rb::CURRENT_TIME);
            let _ = conn.flush();
            let _ = reply.send(Ok(()));
        }
        ClipCmd::Read { reply } => {
            if let Some(local) = owned_text.as_ref() {
                let _ = reply.send(Ok(local.clone()));
                return true;
            }
            let res = read_selection_blocking(
                conn,
                win,
                clipboard,
                utf8,
                targets,
                text_atom,
                prop,
                incr,
                owned_text,
            );
            let _ = reply.send(res);
        }
    }
    true
}

#[allow(clippy::too_many_arguments)]
fn read_selection_blocking(
    conn: &RustConnection,
    win: Window,
    clipboard: Atom,
    utf8: Atom,
    targets: Atom,
    text_atom: Atom,
    prop: Atom,
    incr: Atom,
    owned_text: &mut Option<String>,
) -> Result<String> {
    let owner = conn
        .get_selection_owner(clipboard)
        .map_err(|e| SkydiveError::Io(e.to_string()))?
        .reply()
        .map_err(|e| SkydiveError::Io(e.to_string()))?
        .owner;
    if owner == 0 {
        return Ok(String::new());
    }

    let _ = conn.delete_property(win, prop);
    conn.convert_selection(win, clipboard, utf8, prop, x11rb::CURRENT_TIME)
        .map_err(|e| SkydiveError::Io(e.to_string()))?;
    conn.flush().map_err(|e| SkydiveError::Io(e.to_string()))?;

    let deadline = Instant::now() + Duration::from_millis(350);
    let fd = conn.stream().as_raw_fd();
    let mut incr_buf: Option<Vec<u8>> = None;

    while Instant::now() < deadline {
        while let Ok(Some(ev)) = conn.poll_for_event() {
            match ev {
                Event::SelectionRequest(req) => {
                    let _ = serve_selection_request(
                        conn,
                        &req,
                        owned_text.as_deref(),
                        utf8,
                        targets,
                        text_atom,
                    );
                }
                Event::SelectionClear(_) => {
                    *owned_text = None;
                }
                Event::SelectionNotify(sn) => {
                    if sn.property == 0 {
                        // Retry once with STRING if UTF8_STRING wasn't supported.
                        if sn.target == utf8 {
                            let _ = conn.convert_selection(
                                win,
                                clipboard,
                                AtomEnum::STRING.into(),
                                prop,
                                x11rb::CURRENT_TIME,
                            );
                            let _ = conn.flush();
                            continue;
                        }
                        return Ok(String::new());
                    }
                    let reply = conn
                        .get_property(true, win, prop, AtomEnum::ANY, 0, 1024 * 256)
                        .map_err(|e| SkydiveError::Io(e.to_string()))?
                        .reply()
                        .map_err(|e| SkydiveError::Io(e.to_string()))?;
                    if reply.type_ == incr {
                        incr_buf = Some(Vec::new());
                        continue;
                    }
                    return Ok(String::from_utf8_lossy(&reply.value).into_owned());
                }
                Event::PropertyNotify(pn) if incr_buf.is_some() && pn.atom == prop && pn.state == x11rb::protocol::xproto::Property::NEW_VALUE => {
                    let reply = conn
                        .get_property(true, win, prop, AtomEnum::ANY, 0, 1024 * 256)
                        .map_err(|e| SkydiveError::Io(e.to_string()))?
                        .reply()
                        .map_err(|e| SkydiveError::Io(e.to_string()))?;
                    if reply.value.is_empty() {
                        let data = incr_buf.take().unwrap_or_default();
                        return Ok(String::from_utf8_lossy(&data).into_owned());
                    }
                    if let Some(buf) = incr_buf.as_mut() {
                        buf.extend_from_slice(&reply.value);
                    }
                }
                _ => {}
            }
        }
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        unsafe {
            libc::poll(&mut pfd, 1, 15);
        }
    }
    Ok(String::new())
}

fn serve_selection_request(
    conn: &RustConnection,
    req: &x11rb::protocol::xproto::SelectionRequestEvent,
    owned_text: Option<&str>,
    utf8: Atom,
    targets: Atom,
    text_atom: Atom,
) -> bool {
    let prop = if req.property == 0 {
        req.target
    } else {
        req.property
    };
    let mut notify_prop = 0u32;
    let mut served_payload = false;

    if let Some(content) = owned_text {
        if req.target == targets {
            let list: [u32; 4] = [targets, utf8, text_atom, AtomEnum::STRING.into()];
            let _ = conn.change_property32(PropMode::REPLACE, req.requestor, prop, AtomEnum::ATOM, &list);
            notify_prop = prop;
        } else if req.target == utf8
            || req.target == text_atom
            || req.target == u32::from(AtomEnum::STRING)
        {
            let fmt = if req.target == u32::from(AtomEnum::STRING) {
                u32::from(AtomEnum::STRING)
            } else {
                utf8
            };
            let _ = conn.change_property8(PropMode::REPLACE, req.requestor, prop, fmt, content.as_bytes());
            notify_prop = prop;
            served_payload = true;
        }
    }

    let ev = SelectionNotifyEvent {
        response_type: x11rb::protocol::xproto::SELECTION_NOTIFY_EVENT,
        sequence: 0,
        time: req.time,
        requestor: req.requestor,
        selection: req.selection,
        target: req.target,
        property: notify_prop,
    };
    let _ = conn.send_event(false, req.requestor, x11rb::protocol::xproto::EventMask::NO_EVENT, ev);
    let _ = conn.flush();
    served_payload
}
