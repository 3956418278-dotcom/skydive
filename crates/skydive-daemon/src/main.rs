mod local_planner;

use local_planner::OpenAiLocalPlanner;
use skydive_adapter_linux_x11::{
    cleanup_skydive_mpx, create_main_desktop_backend, probe_host_environment,
    startup_orphan_cleanup, EvdevKillSwitch, LinuxAppIndex, XephyrSandboxFactory,
};
use skydive_core::{
    KillSwitchPort, LocalPlannerEnvOverrides, LocalPlannerPort, PathEnvSnapshot, RuntimePaths,
    SkydiveConfig,
};
use skydive_kernel::protocol::{read_rpc_frame, write_rpc_frame};
use skydive_kernel::{DaemonRequest, DaemonResponse, SkydiveKernel};
use std::fs::{self, File, OpenOptions};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::{UnixListener, UnixStream};
use tokio::signal::unix::{signal, SignalKind};
use tracing::{error, info, warn};

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    if let Err(e) = run_daemon().await {
        error!("skydive-daemon fatal error: {e}");
        std::process::exit(1);
    }
}

async fn run_daemon() -> Result<(), String> {
    let paths = RuntimePaths::resolve(&PathEnvSnapshot {
        xdg_runtime_dir: std::env::var_os("XDG_RUNTIME_DIR").map(std::path::PathBuf::from),
        home: std::env::var_os("HOME").map(std::path::PathBuf::from),
        xdg_config_home: std::env::var_os("XDG_CONFIG_HOME").map(std::path::PathBuf::from),
        xdg_data_home: std::env::var_os("XDG_DATA_HOME").map(std::path::PathBuf::from),
    });
    ensure_private_runtime_dir(&paths.runtime_dir)?;

    let _lock_file = acquire_single_instance_lock(&paths.lock_path)?;
    if paths.socket_path.exists() {
        let _ = fs::remove_file(&paths.socket_path);
    }

    let env_ov = LocalPlannerEnvOverrides {
        url: std::env::var("SKYDIVE_LOCAL_LLM_URL").ok(),
        model: std::env::var("SKYDIVE_LOCAL_LLM_MODEL").ok(),
        enabled: std::env::var("SKYDIVE_LOCAL_LLM_ENABLED").ok(),
    };
    let cfg = SkydiveConfig::load_with_override_and_env(Some(&paths.config_file), &env_ov)
        .map_err(|e| format!("config load error: {e}"))?;

    // Reap only leftover skydive-* MPX devices and stale sandbox pidfile from prior crash.
    match startup_orphan_cleanup(&paths.sandbox_pid_path) {
        Ok((mpx, sb)) => {
            if mpx > 0 || sb {
                info!("cleaned up stale artifacts: mpx={mpx}, sandbox={sb}");
            }
        }
        Err(e) => warn!("startup orphan cleanup warning: {e}"),
    }

    let checks = probe_host_environment();
    let (main_backend, main_ctx) = create_main_desktop_backend(&cfg.perception)
        .map_err(|e| format!("failed to initialize MainDesktop backend: {e}"))?;

    let kill_switch = EvdevKillSwitch::spawn(cfg.emergency_stop.double_space_window_ms);
    info!(
        "evdev killswitch monitoring {} physical input device(s) (double-Space window={}ms)",
        kill_switch.monitored_device_count(),
        cfg.emergency_stop.double_space_window_ms
    );

    let sandbox_factory = Arc::new(XephyrSandboxFactory::new(
        cfg.sandbox.clone(),
        paths.sandbox_pid_path.clone(),
    ));

    let app_index = Arc::new(LinuxAppIndex::new());

    let local_planner = if cfg.local_planner.enabled {
        match OpenAiLocalPlanner::new(cfg.local_planner.clone()) {
            Ok(p) => {
                info!("L2 local LLM planner configured: {}", p.status_summary());
                Some(Arc::new(p) as Arc<dyn skydive_core::LocalPlannerPort>)
            }
            Err(e) => {
                warn!("disabling local_planner due to invalid config: {e}");
                None
            }
        }
    } else {
        None
    };

    let mut kernel_val = SkydiveKernel::new_with_app_resolver(
        cfg,
        main_backend,
        sandbox_factory,
        kill_switch.clone(),
        Some(app_index),
        paths.audit_log_path.clone(),
        checks,
    )
    .map_err(|e| format!("kernel init failed: {e}"))?;
    if let Some(lp) = local_planner {
        kernel_val = kernel_val.with_local_planner(lp);
    }
    let kernel = Arc::new(kernel_val);

    // Subscribe to physical double-Space emergency stop events so overlay/state update immediately.
    let kernel_ks = kernel.clone();
    let mut stop_rx = kill_switch.subscribe_emergency_stop();
    let ks_handle = tokio::spawn(async move {
        loop {
            match stop_rx.recv().await {
                Ok(()) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                    kernel_ks.trigger_emergency_stop("double_space_evdev").await;
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    });

    // Low-frequency sandbox idle reaper (30s interval, 0% CPU between ticks).
    let kernel_reap = kernel.clone();
    let reap_handle = tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(30));
        interval.tick().await;
        loop {
            interval.tick().await;
            if kernel_reap.reap_idle_sandbox_if_expired().await {
                info!("reaped idle sandbox session");
            }
        }
    });

    if paths.socket_path.exists() {
        let _ = fs::remove_file(&paths.socket_path);
    }
    let listener = UnixListener::bind(&paths.socket_path)
        .map_err(|e| format!("failed to bind {}: {e}", paths.socket_path.display()))?;
    fs::set_permissions(&paths.socket_path, fs::Permissions::from_mode(0o600))
        .map_err(|e| format!("failed to chmod socket {}: {e}", paths.socket_path.display()))?;
    info!("skydive-daemon listening on {}", paths.socket_path.display());

    let mut sigterm =
        signal(SignalKind::terminate()).map_err(|e| format!("signal handler error: {e}"))?;
    let mut sigint =
        signal(SignalKind::interrupt()).map_err(|e| format!("signal handler error: {e}"))?;

    loop {
        tokio::select! {
            accept_res = listener.accept() => {
                match accept_res {
                    Ok((stream, _)) => {
                        let k = kernel.clone();
                        tokio::spawn(async move {
                            handle_client(stream, k).await;
                        });
                    }
                    Err(e) => warn!("unix socket accept error: {e}"),
                }
            }
            _ = sigterm.recv() => {
                info!("received SIGTERM, shutting down cleanly...");
                break;
            }
            _ = sigint.recv() => {
                info!("received SIGINT, shutting down cleanly...");
                break;
            }
        }
    }

    ks_handle.abort();
    reap_handle.abort();
    kernel.shutdown().await;
    drop(kernel);
    let _ = cleanup_skydive_mpx(&main_ctx);
    let _ = fs::remove_file(&paths.socket_path);
    let _ = fs::remove_file(&paths.lock_path);
    info!("skydive-daemon stopped");
    Ok(())
}

async fn handle_client(mut stream: UnixStream, kernel: Arc<SkydiveKernel>) {
    let my_uid = unsafe { libc::geteuid() };
    match stream.peer_cred() {
        Ok(cred) if cred.uid() == my_uid => {}
        Ok(cred) => {
            warn!(
                "rejecting unix socket peer with uid={} (expected uid={})",
                cred.uid(),
                my_uid
            );
            return;
        }
        Err(e) => {
            warn!("rejecting unix socket peer without verifiable credentials: {e}");
            return;
        }
    }

    loop {
        match read_rpc_frame::<_, DaemonRequest>(&mut stream).await {
            Ok(Some(req)) => {
                let resp: DaemonResponse = kernel.handle_request(req).await;
                if let Err(e) = write_rpc_frame(&mut stream, &resp).await {
                    warn!("rpc write error: {e}");
                    break;
                }
            }
            Ok(None) => break,
            Err(e) => {
                warn!("rpc read error: {e}");
                break;
            }
        }
    }
}

fn ensure_private_runtime_dir(dir: &std::path::Path) -> Result<(), String> {
    if fs::symlink_metadata(dir).is_err() {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .map_err(|e| format!("failed to create runtime dir {}: {e}", dir.display()))?;
    }
    let meta = fs::symlink_metadata(dir)
        .map_err(|e| format!("failed to stat runtime dir {}: {e}", dir.display()))?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(format!(
            "refusing to use non-directory or symlink runtime path: {}",
            dir.display()
        ));
    }
    let my_uid = unsafe { libc::geteuid() };
    if meta.uid() != my_uid {
        return Err(format!(
            "refusing to use runtime dir {} owned by uid={} (expected uid={})",
            dir.display(),
            meta.uid(),
            my_uid
        ));
    }
    if (meta.mode() & 0o077) != 0 {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
            .map_err(|e| format!("failed to tighten permissions on {}: {e}", dir.display()))?;
    }
    Ok(())
}

fn acquire_single_instance_lock(lock_path: &std::path::Path) -> Result<File, String> {
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .open(lock_path)
        .map_err(|e| format!("failed to open lock file {}: {e}", lock_path.display()))?;
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc != 0 {
        return Err(format!(
            "another skydive-daemon instance is already running (lock {})",
            lock_path.display()
        ));
    }
    Ok(file)
}
