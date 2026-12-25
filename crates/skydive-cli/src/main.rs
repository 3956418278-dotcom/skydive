use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use skydive_adapter_linux_x11::{probe_host_environment, startup_orphan_cleanup};
use skydive_core::{
    CursorStyle, DoTaskRequest, GuideRequest, GuideSpecItem, ObserveRegion, ObserveRequest,
    PathEnvSnapshot, Point, Rect, RgbaColor, RuntimePaths, TargetSelector,
};
use skydive_kernel::protocol::{
    read_rpc_frame, write_rpc_frame, DaemonPayload, DaemonRequest, DaemonResponse, PolicyCommand,
    SessionCommand, WindowCommand,
};
use std::fs;
use std::time::{Duration, Instant};
use tokio::net::UnixStream;

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().collect();
    let cmd = args.get(1).map(|s| s.as_str()).unwrap_or("help");
    let paths = RuntimePaths::resolve(&PathEnvSnapshot {
        xdg_runtime_dir: std::env::var_os("XDG_RUNTIME_DIR").map(std::path::PathBuf::from),
        home: std::env::var_os("HOME").map(std::path::PathBuf::from),
        xdg_config_home: std::env::var_os("XDG_CONFIG_HOME").map(std::path::PathBuf::from),
        xdg_data_home: std::env::var_os("XDG_DATA_HOME").map(std::path::PathBuf::from),
    });

    let exit_code = match cmd {
        "doctor" => cmd_doctor(&paths).await,
        "status" => cmd_simple(&paths, DaemonRequest::Session(SessionCommand::Status)).await,
        "stop" => cmd_simple(&paths, DaemonRequest::Session(SessionCommand::EmergencyStop)).await,
        "resume" => cmd_simple(&paths, DaemonRequest::Session(SessionCommand::Resume)).await,
        "cleanup" => cmd_cleanup(&paths).await,
        "look" => cmd_look(&paths, &args[2..]).await,
        "do" => cmd_do(&paths, &args[2..]).await,
        "observe" => cmd_observe(&paths, &args[2..]).await,
        "guide-demo" => cmd_guide_demo(&paths).await,
        "cursor-demo" => cmd_cursor_demo(&paths).await,
        "clear-guide" => {
            cmd_simple(
                &paths,
                DaemonRequest::Guide(GuideRequest {
                    target: TargetSelector::Main,
                    clear: true,
                    items: vec![],
                    ttl_ms: 0,
                }),
            )
            .await
        }
        "audit" => {
            let limit = args
                .get(2)
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(20);
            cmd_simple(&paths, DaemonRequest::Policy(PolicyCommand::AuditTail { limit })).await
        }
        "bench" => cmd_bench(&paths).await,
        "bench-idle" => {
            let secs = args.get(2).and_then(|s| s.parse::<u64>().ok()).unwrap_or(5);
            cmd_bench_idle(&paths, secs).await
        }
        _ => {
            print_usage();
            0
        }
    };
    std::process::exit(exit_code);
}

fn print_usage() {
    eprintln!(
        "skydive-cli <command>
Commands:
  doctor                        Check X11 extensions, uinput, evdev keyboards, Xephyr, fonts, and live daemon
  status                        Query daemon session status & cursor isolation
  look [app] [--find Q] [--menus] [--diff] [--fresh]
                                Skyfall-style compact top-to-bottom window reading (fast text-only)
  do \"<task>\" [--preview]       Execute instant-layer natural command (EN/ZH) with timing readout
  observe [main|sandbox|auto] [out.png]
                                Capture observation and optionally save screenshot
  guide-demo                    Render CJK+Latin click-through guidance overlay (4s)
  cursor-demo                   Animate Skyfall-style gliding AgentCursor (Tag / Ring / Glow)
  clear-guide                   Clear overlay guidance
  stop / resume / cleanup       Emergency stop, resume, or clean orphaned MPX/sandbox artifacts
  audit [limit]                 Show recent audit entries
  bench                         Run live end-to-end latency benchmark (X11, AT-SPI cold/warm, SHM, VisionCache, Instant)
  bench-idle [seconds]          Measure idle CPU% and RSS of running skydive-daemon"
    );
}

async fn rpc_call(paths: &RuntimePaths, req: &DaemonRequest) -> Result<DaemonResponse, String> {
    let mut stream = UnixStream::connect(&paths.socket_path)
        .await
        .map_err(|e| format!("cannot connect to {}: {e}", paths.socket_path.display()))?;
    write_rpc_frame(&mut stream, req)
        .await
        .map_err(|e| e.to_string())?;
    read_rpc_frame::<_, DaemonResponse>(&mut stream)
        .await
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "EOF from daemon".into())
}

async fn cmd_doctor(paths: &RuntimePaths) -> i32 {
    let mut all_ok = true;
    for chk in probe_host_environment() {
        if !chk.ok {
            all_ok = false;
        }
        println!(
            "[{}] {:<28} {}",
            if chk.ok { "OK" } else { "FAIL" },
            chk.name,
            chk.detail
        );
    }

    if let Ok(DaemonResponse::Ok {
        payload: DaemonPayload::Doctor { checks },
    }) = rpc_call(paths, &DaemonRequest::Doctor).await
    {
        for chk in checks {
            if chk.name == "main_desktop_backend"
                || chk.name == "cursor_isolation"
                || chk.name == "local_llm_planner"
            {
                if !chk.ok {
                    all_ok = false;
                }
                println!(
                    "[{}] {:<28} {}",
                    if chk.ok { "OK" } else { "FAIL" },
                    chk.name,
                    chk.detail
                );
            }
        }
    } else {
        println!(
            "[INFO] {:<28} daemon not currently running (offline check)",
            "live_daemon"
        );
    }

    if all_ok { 0 } else { 1 }
}

async fn cmd_simple(paths: &RuntimePaths, req: DaemonRequest) -> i32 {
    match rpc_call(paths, &req).await {
        Ok(resp) => {
            println!("{}", serde_json::to_string_pretty(&resp).unwrap_or_default());
            if matches!(resp, DaemonResponse::Ok { .. }) { 0 } else { 1 }
        }
        Err(e) => {
            eprintln!("error: {e}");
            1
        }
    }
}

async fn cmd_cleanup(paths: &RuntimePaths) -> i32 {
    if paths.socket_path.exists() {
        let _ = rpc_call(paths, &DaemonRequest::Session(SessionCommand::ShutdownSandbox)).await;
        let _ = rpc_call(paths, &DaemonRequest::Session(SessionCommand::CleanupOrphans)).await;
    }
    match startup_orphan_cleanup(&paths.sandbox_pid_path) {
        Ok((mpx, sb)) => {
            println!("cleaned skydive mpx={mpx}, stale_sandbox={sb}");
            0
        }
        Err(e) => {
            eprintln!("cleanup failed: {e}");
            1
        }
    }
}

async fn cmd_look(paths: &RuntimePaths, args: &[String]) -> i32 {
    let mut app: Option<String> = None;
    let mut find: Option<String> = None;
    let mut include_menus = false;
    let mut diff_from_last = false;
    let mut force_fresh = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--find" if i + 1 < args.len() => {
                find = Some(args[i + 1].clone());
                i += 2;
            }
            "--menus" => {
                include_menus = true;
                i += 1;
            }
            "--diff" => {
                diff_from_last = true;
                i += 1;
            }
            "--fresh" => {
                force_fresh = true;
                i += 1;
            }
            other if !other.starts_with("--") && app.is_none() => {
                app = Some(other.to_string());
                i += 1;
            }
            _ => i += 1,
        }
    }

    let t0 = Instant::now();
    let req = DaemonRequest::Observe(ObserveRequest {
        target: TargetSelector::Main,
        region: ObserveRegion::ActiveWindow,
        zoom_element: None,
        app,
        find,
        include_menus,
        compact: true,
        diff_from_last,
        force_fresh,
        annotate: false,
        include_a11y: true,
        include_screenshot: false,
        image_format: None,
    });
    match rpc_call(paths, &req).await {
        Ok(DaemonResponse::Ok {
            payload: DaemonPayload::Observation(obs),
        }) => {
            let total_ms = t0.elapsed().as_secs_f64() * 1000.0;
            if let Some(diff) = obs.window_text_diff {
                println!("{diff}");
            } else if let Some(txt) = obs.window_text {
                println!("{txt}");
            }
            eprintln!(
                "\n[skydive look: total={total_ms:.1}ms, walk={:.1}ms, cached={}, loading={}]",
                obs.a11y_walk_ms, obs.a11y_cached, obs.page_loading
            );
            0
        }
        Ok(other) => {
            println!("{}", serde_json::to_string_pretty(&other).unwrap_or_default());
            1
        }
        Err(e) => {
            eprintln!("error: {e}");
            1
        }
    }
}

async fn cmd_do(paths: &RuntimePaths, args: &[String]) -> i32 {
    let mut preview_only = false;
    let mut task_parts = Vec::new();
    for a in args {
        if a == "--preview" {
            preview_only = true;
        } else {
            task_parts.push(a.as_str());
        }
    }
    let task = task_parts.join(" ");
    if task.trim().is_empty() {
        eprintln!("usage: skydive-cli do \"<task>\" [--preview]");
        return 1;
    }
    let req = DaemonRequest::DoTask(DoTaskRequest {
        task,
        target: TargetSelector::Auto,
        approval_token: None,
        preview_only,
        return_screenshot: false,
    });
    cmd_simple(paths, req).await
}

async fn cmd_observe(paths: &RuntimePaths, args: &[String]) -> i32 {
    let target = match args.first().map(|s| s.as_str()) {
        Some("sandbox") => TargetSelector::Sandbox,
        Some("main") => TargetSelector::Main,
        _ => TargetSelector::Auto,
    };
    let out_file = args.get(1);
    let image_format = out_file.and_then(|p| {
        if p.to_ascii_lowercase().ends_with(".png") {
            Some("png".to_string())
        } else {
            None
        }
    });
    let req = DaemonRequest::Observe(ObserveRequest {
        target,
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
        image_format,
    });
    match rpc_call(paths, &req).await {
        Ok(DaemonResponse::Ok {
            payload: DaemonPayload::Observation(mut obs),
        }) => {
            let b64 = obs.screenshot_png_base64.take();
            if let (Some(path), Some(data)) = (out_file, b64) {
                if let Ok(bytes) = BASE64.decode(data) {
                    let _ = fs::write(path, &bytes);
                    eprintln!(
                        "saved screenshot to {path} ({} bytes, mime={}, cached={})",
                        bytes.len(),
                        obs.screenshot_mime_type.as_deref().unwrap_or("image/jpeg"),
                        obs.encode_cached
                    );
                }
            }
            println!("{}", serde_json::to_string_pretty(&obs).unwrap_or_default());
            0
        }
        Ok(other) => {
            println!("{}", serde_json::to_string_pretty(&other).unwrap_or_default());
            1
        }
        Err(e) => {
            eprintln!("error: {e}");
            1
        }
    }
}

async fn cmd_guide_demo(paths: &RuntimePaths) -> i32 {
    let req = DaemonRequest::Guide(GuideRequest {
        target: TargetSelector::Main,
        clear: false,
        ttl_ms: 4000,
        items: vec![
            GuideSpecItem::Box {
                element_id: None,
                rect: Some(Rect {
                    x: 120,
                    y: 120,
                    width: 260,
                    height: 80,
                }),
                label: Some("Skydive 高亮区域".into()),
                color: None,
                pulse: false,
            },
            GuideSpecItem::Arrow {
                from: Point { x: 480, y: 240 },
                to: Some(Point { x: 385, y: 160 }),
                to_element_id: None,
                color: None,
            },
            GuideSpecItem::Callout {
                anchor: Some(Point { x: 540, y: 260 }),
                element_id: None,
                title: "点击这里 / Click here".into(),
                body: "MIT-SHM 局部刷新 + Skyfall 风格引导层".into(),
                color: None,
            },
            GuideSpecItem::Cursor {
                point: Some(Point { x: 250, y: 160 }),
                element_id: None,
                label: "Clicking Save".into(),
                style: CursorStyle::Tag,
                color: Some(RgbaColor::CYAN),
                glide: true,
            },
        ],
    });
    cmd_simple(paths, req).await
}

async fn cmd_cursor_demo(paths: &RuntimePaths) -> i32 {
    let stops = [
        (Point { x: 300, y: 220 }, "Looking at window", CursorStyle::Tag, RgbaColor::CYAN),
        (Point { x: 760, y: 360 }, "Clicking \"Save\"", CursorStyle::Tag, RgbaColor::EMERALD),
        (Point { x: 1120, y: 520 }, "Scrolling ↓", CursorStyle::Ring, RgbaColor::AMBER),
        (Point { x: 560, y: 420 }, "Typing…", CursorStyle::Glow, RgbaColor::CYAN),
    ];
    for (pt, label, style, color) in stops {
        let req = DaemonRequest::Guide(GuideRequest {
            target: TargetSelector::Main,
            clear: false,
            ttl_ms: 2500,
            items: vec![GuideSpecItem::Cursor {
                point: Some(pt),
                element_id: None,
                label: label.into(),
                style,
                color: Some(color),
                glide: true,
            }],
        });
        if let Err(e) = rpc_call(paths, &req).await {
            eprintln!("error: {e}");
            return 1;
        }
        tokio::time::sleep(Duration::from_millis(650)).await;
    }
    let _ = rpc_call(
        paths,
        &DaemonRequest::Guide(GuideRequest {
            target: TargetSelector::Main,
            clear: true,
            items: vec![],
            ttl_ms: 0,
        }),
    )
    .await;
    println!("cursor-demo complete");
    0
}

async fn cmd_bench(paths: &RuntimePaths) -> i32 {
    if rpc_call(paths, &DaemonRequest::Ping).await.is_err() {
        eprintln!("skydive-daemon is not running; start skydive-daemon first");
        return 1;
    }

    // 1. Pipelined X11 list_windows (10 runs)
    let mut win_ms = Vec::new();
    let mut win_count = 0usize;
    for _ in 0..10 {
        let t0 = Instant::now();
        if let Ok(DaemonResponse::Ok {
            payload: DaemonPayload::Windows { windows, .. },
        }) = rpc_call(
            paths,
            &DaemonRequest::Windows(WindowCommand::List {
                target: TargetSelector::Main,
            }),
        )
        .await
        {
            win_count = windows.len();
            win_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
        }
    }

    // 2. AT-SPI2 cold walk vs warm TreeFreshness cache
    let cold_t0 = Instant::now();
    let cold_obs = rpc_call(
        paths,
        &DaemonRequest::Observe(ObserveRequest {
            target: TargetSelector::Main,
            region: ObserveRegion::ActiveWindow,
            zoom_element: None,
            app: None,
            find: None,
            include_menus: false,
            compact: true,
            diff_from_last: false,
            force_fresh: true,
            annotate: false,
            include_a11y: true,
            include_screenshot: false,
            image_format: None,
        }),
    )
    .await;
    let a11y_cold_total_ms = cold_t0.elapsed().as_secs_f64() * 1000.0;
    let a11y_cold_walk_ms = match &cold_obs {
        Ok(DaemonResponse::Ok {
            payload: DaemonPayload::Observation(o),
        }) => o.a11y_walk_ms,
        _ => -1.0,
    };

    let mut a11y_warm_ms = Vec::new();
    let mut a11y_warm_hits = 0usize;
    for _ in 0..10 {
        let t0 = Instant::now();
        if let Ok(DaemonResponse::Ok {
            payload: DaemonPayload::Observation(o),
        }) = rpc_call(
            paths,
            &DaemonRequest::Observe(ObserveRequest {
                target: TargetSelector::Main,
                region: ObserveRegion::ActiveWindow,
                zoom_element: None,
                app: None,
                find: None,
                include_menus: false,
                compact: true,
                diff_from_last: false,
                force_fresh: false,
                annotate: false,
                include_a11y: true,
                include_screenshot: false,
                image_format: None,
            }),
        )
        .await
        {
            a11y_warm_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
            if o.a11y_cached {
                a11y_warm_hits += 1;
            }
        }
    }

    // 3. Full screenshot + SoM + JPEG encode (cold vs VisionCache warm)
    let cap_cold_t0 = Instant::now();
    let cap_cold = rpc_call(
        paths,
        &DaemonRequest::Observe(ObserveRequest {
            target: TargetSelector::Main,
            region: ObserveRegion::Full,
            zoom_element: None,
            app: None,
            find: None,
            include_menus: false,
            compact: true,
            diff_from_last: false,
            force_fresh: false,
            annotate: true,
            include_a11y: true,
            include_screenshot: true,
            image_format: None,
        }),
    )
    .await;
    let shot_cold_ms = cap_cold_t0.elapsed().as_secs_f64() * 1000.0;
    let (shot_bytes, raw_cap_ms) = match &cap_cold {
        Ok(DaemonResponse::Ok {
            payload: DaemonPayload::Observation(o),
        }) => (o.screenshot_bytes.unwrap_or(0), o.capture_ms.unwrap_or(0.0)),
        _ => (0, 0.0),
    };

    let cap_warm_t0 = Instant::now();
    let cap_warm = rpc_call(
        paths,
        &DaemonRequest::Observe(ObserveRequest {
            target: TargetSelector::Main,
            region: ObserveRegion::Full,
            zoom_element: None,
            app: None,
            find: None,
            include_menus: false,
            compact: true,
            diff_from_last: false,
            force_fresh: false,
            annotate: true,
            include_a11y: true,
            include_screenshot: true,
            image_format: None,
        }),
    )
    .await;
    let shot_warm_ms = cap_warm_t0.elapsed().as_secs_f64() * 1000.0;
    let vision_cache_hit = matches!(
        cap_warm,
        Ok(DaemonResponse::Ok {
            payload: DaemonPayload::Observation(o)
        }) if o.encode_cached
    );

    // 4. Instant layer preview latency (10 runs — measures both pure plan_ms and full end-to-end RPC total_ms!)
    let mut instant_plan_ms = Vec::new();
    let mut instant_total_ms = Vec::new();
    for _ in 0..10 {
        if let Ok(DaemonResponse::Ok {
            payload: DaemonPayload::DoTaskOutcome(o),
        }) = rpc_call(
            paths,
            &DaemonRequest::DoTask(DoTaskRequest {
                task: "scroll down".into(),
                target: TargetSelector::Main,
                approval_token: None,
                preview_only: true,
                return_screenshot: false,
            }),
        )
        .await
        {
            instant_plan_ms.push(o.plan_ms);
            instant_total_ms.push(o.total_ms);
        }
    }

    let summary = serde_json::json!({
        "windows_count": win_count,
        "x11_list_windows_p50_ms": round2(median(&mut win_ms)),
        "a11y_cold_walk_ms": round2(a11y_cold_walk_ms),
        "a11y_cold_rpc_ms": round2(a11y_cold_total_ms),
        "a11y_warm_rpc_p50_ms": round2(median(&mut a11y_warm_ms)),
        "a11y_warm_cache_hits": format!("{a11y_warm_hits}/10"),
        "screenshot_shm_capture_ms": round2(raw_cap_ms),
        "screenshot_cold_total_ms": round2(shot_cold_ms),
        "screenshot_warm_total_ms": round2(shot_warm_ms),
        "screenshot_vision_cache_hit": vision_cache_hit,
        "screenshot_bytes": shot_bytes,
        "instant_layer_plan_p50_ms": round2(median(&mut instant_plan_ms)),
        "instant_layer_total_p50_ms": round2(median(&mut instant_total_ms)),
    });
    println!("{}", serde_json::to_string_pretty(&summary).unwrap_or_default());
    0
}

fn median(vals: &mut [f64]) -> f64 {
    if vals.is_empty() {
        return 0.0;
    }
    vals.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    vals[vals.len() / 2]
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

async fn cmd_bench_idle(paths: &RuntimePaths, secs: u64) -> i32 {
    if rpc_call(paths, &DaemonRequest::Ping).await.is_err() {
        eprintln!("skydive-daemon is not running");
        return 1;
    }
    let Some(pid) = find_daemon_pid() else {
        eprintln!("could not locate skydive-daemon PID in /proc");
        return 1;
    };
    let (u0, s0) = read_proc_cpu_ticks(pid).unwrap_or((0, 0));
    let t0 = Instant::now();
    tokio::time::sleep(Duration::from_secs(secs)).await;
    let elapsed = t0.elapsed().as_secs_f64();
    let (u1, s1) = read_proc_cpu_ticks(pid).unwrap_or((0, 0));
    let rss_kb = read_proc_rss_kb(pid).unwrap_or(0);

    let clk_tck = unsafe { libc::sysconf(libc::_SC_CLK_TCK) } as f64;
    let cpu_secs = ((u1 + s1).saturating_sub(u0 + s0)) as f64 / clk_tck.max(1.0);
    let cpu_pct = (cpu_secs / elapsed.max(0.001)) * 100.0;
    println!(
        "{}",
        serde_json::to_string_pretty(&serde_json::json!({
            "pid": pid,
            "window_secs": elapsed,
            "cpu_percent": (cpu_pct * 1000.0).round() / 1000.0,
            "rss_mib": ((rss_kb as f64 / 1024.0) * 100.0).round() / 100.0,
        }))
        .unwrap_or_default()
    );
    0
}

fn find_daemon_pid() -> Option<u32> {
    let entries = fs::read_dir("/proc").ok()?;
    for e in entries.flatten() {
        let name = e.file_name();
        let Ok(pid) = name.to_string_lossy().parse::<u32>() else {
            continue;
        };
        if let Ok(comm) = fs::read_to_string(e.path().join("comm")) {
            if comm.trim() == "skydive-daemon" {
                return Some(pid);
            }
        }
    }
    None
}

fn read_proc_cpu_ticks(pid: u32) -> Option<(u64, u64)> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let rparen = stat.rfind(')')?;
    let after = stat[rparen + 2..].split_whitespace().collect::<Vec<_>>();
    let utime: u64 = after.get(11)?.parse().ok()?;
    let stime: u64 = after.get(12)?.parse().ok()?;
    Some((utime, stime))
}

fn read_proc_rss_kb(pid: u32) -> Option<u64> {
    let status = fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            let num = rest.split_whitespace().next()?;
            return num.parse().ok();
        }
    }
    None
}
